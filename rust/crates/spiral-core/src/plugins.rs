//! spiral_core::plugins — plugin and extension loading validation for
//! factory targets (issue #293).
//!
//! A `[[target]]` may name `plugins`, one reference per named entry:
//! the plugin's `name`, its `source` identifier (the `github:owner/repo`
//! shorthand or a `http(s)://` URL), an optional `revision` pin and an
//! optional `secret` reference for authentication. The validation layer
//! stands at two points so an unresolvable reference never reaches an
//! agent run:
//!
//!   - **definition load** ([`definition_errors`], pure, plus
//!     [`load_time_errors`] over the catalog snapshot the server edge
//!     supplies): the file's references are syntactically valid, their
//!     sources resolvable, their revision pins well-formed;
//!   - **run queue** ([`validate_at_queue`], pure, at job insertion and
//!     re-checked at the dispatch): every reference resolves against the
//!     current server-side state — the source is known, the revision is
//!     available, the transport is healthy, the authentication is open
//!     and the secret reference expands — and any failure denies the job
//!     with a specific, classified error, never a silent fallback.
//!
//! Every failure is one of the five [`ErrorClass`] codes the issue
//! asks for, carried on the span as its `error_class` attribute with
//! the failing reference named in full; the prose rides as `detail`
//! and is preserved whole through store, API and dashboard. Pure: the
//! module takes data and returns data — the catalog snapshot is a
//! plain struct the store edge builds off its document, and no fetch
//! ever happens here, so nothing deferred to execution can leak into
//! an agent run.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

use crate::factory::Factory;

// ---------------------------------------------------------------------------
// The schema type
// ---------------------------------------------------------------------------

/// One plugin or extension reference on a `[[target]]` (issue #293): the
/// `name` the span and gate reports carry, the `source` identifier the
/// resolution resolves, the optional `revision` pin (well-formed or the
/// load refuses the file) and the optional `secret` reference the
/// **server** expands at validation time — never the agent runner at
/// execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginRef {
    /// The reference's identifier. Spans, denials and gates name the
    /// plugin by it; it must be unique inside one target (`validate`).
    pub name: String,
    /// The source identifier: the `github:owner/repo` shorthand or a
    /// full `http(s)://` URL. Any other shape is a load error with a
    /// concrete example.
    pub source: String,
    /// The optional revision pin. Well-formed at load ([`validate`]);
    /// its availability is the queue-time check — a pin the source's
    /// resolved state does not carry is named, never replaced by a
    /// default branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The optional secret reference for authentication. The expansion
    /// is the server's, at validation time ([`validate_at_queue`]); the
    /// key material never appears in any message — a failed expansion
    /// names the reference alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

impl PluginRef {
    /// The grammar errors of one reference, `place` naming its full
    /// configuration path (the `[[target]]` line and, for the catalog
    /// side, the plugin name) — one message per defect, a concrete
    /// example on each, matching the file's one-report posture.
    pub fn grammar_errors(&self, place: &str) -> Vec<String> {
        let mut errors = Vec::new();
        if !valid_name(&self.name) {
            errors.push(format!(
                "factory.toml: {place} name {:?} is not a plugin name — 1..=120 \
                 characters of letters, digits, `.`, `-`, `_` (e.g. name = \"lint-pack\")",
                self.name
            ));
        }
        if !valid_source(&self.source) {
            errors.push(format!(
                "factory.toml: {place} source {:?} is not a source identifier — the \
                 github:owner/repo shorthand or a full URL (e.g. source = \
                 \"github:owner/lint-plugin\")",
                self.source
            ));
        }
        if self
            .revision
            .as_deref()
            .is_some_and(|revision| !valid_revision(revision))
        {
            errors.push(format!(
                "factory.toml: {place} revision {:?} is not a well-formed pin — \
                 1..=200 characters, no whitespace or control characters, nothing \
                 starting a git ref form (e.g. revision = \"v1.2.3\")",
                self.revision
            ));
        }
        if self
            .secret
            .as_deref()
            .is_some_and(|secret| !valid_secret_ref(secret))
        {
            errors.push(format!(
                "factory.toml: {place} secret {:?} is not a secret reference — 1..=200 \
                 characters of letters, digits, `.`, `-`, `_` (e.g. secret = \
                 \"LINT_API_TOKEN\")",
                self.secret
            ));
        }
        errors
    }
}

/// Whether `name` is a plugin name: 1..=120 characters, no whitespace,
/// no control characters.
pub fn valid_name(name: &str) -> bool {
    valid_token(name, 120)
}

/// Whether `source` is a source identifier: the `github:owner/repo`
/// shorthand (both halves on the repo-slug alphabet) or a full
/// `http(s)://` URL — never empty, never carrying whitespace or
/// control characters.
pub fn valid_source(source: &str) -> bool {
    if source.is_empty() || source.len() > 400 || source.chars().any(char::is_control) {
        return false;
    }
    if source.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some(rest) = source.strip_prefix("github:") {
        let (owner, repo) = match rest.split_once('/') {
            Some((owner, repo)) => (owner, repo),
            None => return false,
        };
        return !owner.is_empty()
            && !repo.is_empty()
            && [owner, repo].iter().all(|half| slug_half(half));
    }
    if let Some(rest) = source.strip_prefix("https://") {
        return !rest.is_empty() && source.len() <= 400;
    }
    if let Some(rest) = source.strip_prefix("http://") {
        return !rest.is_empty() && source.len() <= 400;
    }
    false
}

/// One `owner` (or repository) half of the `github:` shorthand: the
/// characters the repo-slug validator itself allows (no `/`, no
/// whitespace, no control characters).
fn slug_half(half: &str) -> bool {
    !half.is_empty()
        && half.len() <= 100
        && half
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "-._".contains(ch))
}

/// Whether `revision` is a well-formed pin: 1..=200 characters, no
/// whitespace or control characters, and never a ref-form start.
pub fn valid_revision(revision: &str) -> bool {
    (1..=200).contains(&revision.len())
        && !revision
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        && !revision.starts_with('-')
        && !revision.starts_with(':')
}

/// Whether `secret` is a well-formed reference: 1..=200 characters of
/// letters, digits, `.`, `-`, `_` — the shape an expansion entry is
/// keyed by.
pub fn valid_secret_ref(secret: &str) -> bool {
    (1..=200).contains(&secret.len())
        && secret
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' || ch == '_')
}

/// The shared token check a name rides: 1..=max characters, no
/// whitespace, no control characters.
fn valid_token(token: &str, max: usize) -> bool {
    (1..=max).contains(&token.len())
        && !token
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

// ---------------------------------------------------------------------------
// The error classification (issue #293 acceptance 5)
// ---------------------------------------------------------------------------

/// The five plugin-failure classes. Each spans one stable `code`, the
/// attribute the class rides (`error_class`) — never prose, so the same
/// refusal always reads the same way to the fold, the API and the
/// dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorClass {
    /// The source resolves to no catalog entry at all.
    SourceNotFound,
    /// The source is known but its resolved state does not carry the
    /// expected revision.
    RevisionNotAvailable,
    /// The source's authentication state is failed.
    AuthenticationFailed,
    /// A secret reference does not expand server-side.
    SecretExpansionFailed,
    /// The source's transport state recorded an unreachable failure.
    NetworkUnreachable,
}

impl ErrorClass {
    /// The stable code the span's `error_class` attribute carries.
    pub fn code(self) -> &'static str {
        match self {
            ErrorClass::SourceNotFound => "source_not_found",
            ErrorClass::RevisionNotAvailable => "revision_not_available",
            ErrorClass::AuthenticationFailed => "authentication_failed",
            ErrorClass::SecretExpansionFailed => "secret_expansion_failed",
            ErrorClass::NetworkUnreachable => "network_unreachable",
        }
    }

    /// The class a stable code stands for — the round trip the fold,
    /// API and any dashboard-side classification need.
    pub fn parse_code(code: &str) -> Option<ErrorClass> {
        match code {
            "source_not_found" => Some(ErrorClass::SourceNotFound),
            "revision_not_available" => Some(ErrorClass::RevisionNotAvailable),
            "authentication_failed" => Some(ErrorClass::AuthenticationFailed),
            "secret_expansion_failed" => Some(ErrorClass::SecretExpansionFailed),
            "network_unreachable" => Some(ErrorClass::NetworkUnreachable),
            _ => None,
        }
    }
}

impl fmt::Display for ErrorClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// One classified resolution failure: the failing reference named in
/// full — the plugin, the source it names, the revision pin (when one
/// rides), the cached identifier the catalog holds for it — and the
/// whole detail, preserved verbatim through every layer ([`Display`]
/// is the prose the span's `detail` attribute carries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginError {
    /// The source resolves to no catalog entry — or cannot resolve at
    /// all: the state the resolution needs read not, so fail-closed
    /// carries the store's own failure in its `detail`.
    SourceNotFound {
        plugin: String,
        source: String,
        detail: String,
    },
    /// The source is known but does not carry the expected revision:
    /// the cached identifier rides so the operator sees exactly what
    /// the cache holds against what the pin asked.
    RevisionNotAvailable {
        plugin: String,
        source: String,
        revision: String,
        cached_as: Option<String>,
        detail: String,
    },
    /// The source's authentication state is failed.
    AuthenticationFailed {
        plugin: String,
        source: String,
        detail: String,
    },
    /// A secret reference does not expand server-side: the error names
    /// the specific reference, never the material.
    SecretExpansionFailed {
        plugin: String,
        secret: String,
        detail: String,
    },
    /// The source's transport state is unreachable — the resolution
    /// layer's last attempt failed below the protocol.
    NetworkUnreachable {
        plugin: String,
        source: String,
        detail: String,
    },
}

impl PluginError {
    /// The failing reference's plugin name.
    pub fn plugin(&self) -> &str {
        match self {
            PluginError::SourceNotFound { plugin, .. }
            | PluginError::RevisionNotAvailable { plugin, .. }
            | PluginError::AuthenticationFailed { plugin, .. }
            | PluginError::SecretExpansionFailed { plugin, .. }
            | PluginError::NetworkUnreachable { plugin, .. } => plugin,
        }
    }

    /// The failing reference's source identifier, when the failure
    /// named one (an unexpanded secret fails before any source).
    pub fn source(&self) -> Option<&str> {
        match self {
            PluginError::SourceNotFound { source, .. }
            | PluginError::RevisionNotAvailable { source, .. }
            | PluginError::AuthenticationFailed { source, .. }
            | PluginError::NetworkUnreachable { source, .. } => Some(source),
            PluginError::SecretExpansionFailed { .. } => None,
        }
    }

    /// The revision pin the failure was about, when one rides.
    pub fn revision(&self) -> Option<&str> {
        match self {
            PluginError::RevisionNotAvailable { revision, .. } => Some(revision),
            _ => None,
        }
    }

    /// The cached identifier the catalog held for the failing source.
    pub fn cached_as(&self) -> Option<&str> {
        match self {
            PluginError::RevisionNotAvailable { cached_as, .. } => cached_as.as_deref(),
            _ => None,
        }
    }

    /// The secret reference of an unexpanded secret.
    pub fn secret(&self) -> Option<&str> {
        match self {
            PluginError::SecretExpansionFailed { secret, .. } => Some(secret),
            _ => None,
        }
    }

    /// The failure's class — the `error_class` span attribute.
    pub fn class(&self) -> ErrorClass {
        match self {
            PluginError::SourceNotFound { .. } => ErrorClass::SourceNotFound,
            PluginError::RevisionNotAvailable { .. } => ErrorClass::RevisionNotAvailable,
            PluginError::AuthenticationFailed { .. } => ErrorClass::AuthenticationFailed,
            PluginError::SecretExpansionFailed { .. } => ErrorClass::SecretExpansionFailed,
            PluginError::NetworkUnreachable { .. } => ErrorClass::NetworkUnreachable,
        }
    }
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let joined = |detail: &str| {
            let detail = detail.trim();
            if detail.is_empty() {
                String::new()
            } else {
                format!(" — {detail}")
            }
        };
        match self {
            PluginError::SourceNotFound {
                plugin,
                source,
                detail,
            } => write!(
                f,
                "plugin {:?} source {source:?} resolves to no entry in the plugin \
                 catalog — source not found{}",
                plugin,
                joined(detail)
            ),
            PluginError::RevisionNotAvailable {
                plugin,
                source,
                revision,
                cached_as,
                detail,
            } => match cached_as {
                Some(cached) => write!(
                    f,
                    "plugin {:?} source {source:?} does not carry revision \
                     {revision:?} (the cache holds {cached:?}) — revision not \
                     available{}",
                    plugin,
                    joined(detail)
                ),
                None => write!(
                    f,
                    "plugin {:?} source {source:?} does not carry revision \
                     {revision:?} — revision not available{}",
                    plugin,
                    joined(detail)
                ),
            },
            PluginError::AuthenticationFailed {
                plugin,
                source,
                detail,
            } => write!(
                f,
                "plugin {:?} source {source:?} failed its source authentication \
                 — authentication failed{}",
                plugin,
                joined(detail)
            ),
            PluginError::SecretExpansionFailed {
                plugin,
                secret,
                detail,
            } => write!(
                f,
                "plugin {:?} secret reference {secret:?} does not expand — secret \
                 expansion failed; the reference is named so the specific one fails \
                 here, never at the runner{}",
                plugin,
                joined(detail)
            ),
            PluginError::NetworkUnreachable {
                plugin,
                source,
                detail,
            } => write!(
                f,
                "plugin {:?} source {source:?} is unreachable — the resolution's \
                 transport record is a failure (network unreachable){}",
                plugin,
                joined(detail)
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// The catalog snapshot (the pure half of the server-side state)
// ---------------------------------------------------------------------------

/// The server-side resolution state, as the store edge read it: the
/// known sources with their revisions, cached identifiers, auth and
/// transport records, and the secret-expansion table. A plain struct —
/// the validation below is pure over it, and no fetch ever happens in
/// the validation layer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogSnapshot {
    /// The known sources, keyed by the identifier exactly as the
    /// factory's references write it.
    pub sources: BTreeMap<String, SourceRecord>,
    /// The secret-expansion table, keyed by the reference name.
    pub secrets: BTreeMap<String, SecretRecord>,
}

impl CatalogSnapshot {
    /// Whether the snapshot carries nothing at all: a catalog whose
    /// document is absent or empty — the first-run state, where every
    /// declared reference fails closed as `source_not_found`.
    pub fn is_absent(&self) -> bool {
        self.sources.is_empty() && self.secrets.is_empty()
    }

    /// The all-references-unresolvable verdict of a snapshot that could
    /// not be read: one [`PluginError::SourceNotFound`] per reference,
    /// the store's own failure carried whole in each `detail` — the
    /// gate fails closed, never quiet.
    pub fn unresolved(plugins: &[PluginRef], reason: &str) -> Vec<PluginError> {
        plugins
            .iter()
            .map(|plugin| PluginError::SourceNotFound {
                plugin: plugin.name.clone(),
                source: plugin.source.clone(),
                detail: format!(
                    "the plugin snapshot reads not ({reason}) — the source cannot be \
                     resolved, and the check fails closed"
                ),
            })
            .collect()
    }
}

/// One source's resolved state: the revisions the resolution carries
/// (a pin outside them is [`ErrorClass::RevisionNotAvailable`] — never
/// a fallback to a default), the cached identifier the source's cache
/// holds, the auth and transport records.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceRecord {
    /// The revisions the source's resolved state carries.
    pub revisions: Vec<String>,
    /// The cached identifier the source is checked out as, when a
    /// cache holds one — the identifier a cache-failure span names.
    pub cached_as: Option<String>,
    /// The source's authentication record.
    pub auth: SourceAuth,
    /// The source's transport record.
    pub transport: SourceTransport,
    /// The source's free detail (the last failure's message, when one
    /// was recorded) — carried whole onto the span.
    pub detail: String,
}

/// A source's authentication record.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SourceAuth {
    /// The authentication's last state is open (the default).
    #[default]
    Open,
    /// The authentication failed.
    Failed,
}

/// A source's transport record.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SourceTransport {
    /// The transport's last state is healthy (the default).
    #[default]
    Reachable,
    /// The transport failed — the resolution's layer below the
    /// protocol could not be reached.
    Unreachable,
}

/// One secret-expansion entry: whether the server can expand the
/// named reference (the material itself is never carried — the
/// expansion record is the resolvability, never the value).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretRecord {
    /// Whether the server resolves the reference.
    pub resolved: bool,
    /// The entry's free detail, carried whole on the failure span.
    pub detail: String,
}

// ---------------------------------------------------------------------------
// The two validation points
// ---------------------------------------------------------------------------

/// The queue-time validation (issue #293): every reference of one
/// target resolves against the snapshot and any failure is collected —
/// the caller denies the job with one span per failure and queues
/// nothing. The classes are decided per reference in a deterministic
/// precedence (secret, source, transport, authentication, revision), so
/// the same state always classifies the same way; the failing
/// reference's every field rides the error. No fetch happens here —
/// the snapshot is the resolution, and nothing is deferred to the run.
pub fn validate_at_queue(
    plugins: &[PluginRef],
    snapshot: &CatalogSnapshot,
) -> Result<(), Vec<PluginError>> {
    let mut errors = Vec::new();
    for plugin in plugins {
        let error = queue_error(plugin, snapshot);
        if let Some(error) = error {
            errors.push(error);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// One reference's queue-time verdict, `None` when it resolves: the
/// deterministic class precedence — secret expansion (the server's
/// check, first because a secret that does not expand decides the
/// failure whatever the source's state), source presence, transport,
/// authentication, revision availability.
fn queue_error(plugin: &PluginRef, snapshot: &CatalogSnapshot) -> Option<PluginError> {
    if let Some(secret) = plugin.secret.as_deref() {
        match snapshot.secrets.get(secret) {
            None => {
                return Some(PluginError::SecretExpansionFailed {
                    plugin: plugin.name.clone(),
                    secret: secret.to_string(),
                    detail: format!(
                        "the server's secret-expansion table carries no entry for \
                         {secret:?}"
                    ),
                })
            }
            Some(entry) if !entry.resolved => {
                return Some(PluginError::SecretExpansionFailed {
                    plugin: plugin.name.clone(),
                    secret: secret.to_string(),
                    detail: if entry.detail.trim().is_empty() {
                        format!("the server's expansion of {secret:?} is unresolved")
                    } else {
                        entry.detail.clone()
                    },
                })
            }
            Some(_) => {}
        }
    }
    let record = match snapshot.sources.get(&plugin.source) {
        Some(record) => record,
        None => {
            return Some(PluginError::SourceNotFound {
                plugin: plugin.name.clone(),
                source: plugin.source.clone(),
                detail: String::new(),
            })
        }
    };
    if record.transport == SourceTransport::Unreachable {
        return Some(PluginError::NetworkUnreachable {
            plugin: plugin.name.clone(),
            source: plugin.source.clone(),
            detail: record.detail.trim().to_string(),
        });
    }
    if record.auth == SourceAuth::Failed {
        return Some(PluginError::AuthenticationFailed {
            plugin: plugin.name.clone(),
            source: plugin.source.clone(),
            detail: record.detail.trim().to_string(),
        });
    }
    if let Some(revision) = plugin.revision.as_deref() {
        if !record.revisions.iter().any(|known| known == revision) {
            return Some(PluginError::RevisionNotAvailable {
                plugin: plugin.name.clone(),
                source: plugin.source.clone(),
                revision: revision.to_string(),
                cached_as: record.cached_as.clone(),
                detail: record.detail.trim().to_string(),
            });
        }
    }
    None
}

/// The definition-load errors of one factory (issue #293): the schema
/// gate (the `plugins` key is a schema-2 feature — a schema-1 file
/// that carries it is told to bump, the same judgement the `[switch]`
/// table passes), each reference's grammar, and the duplicate-name
/// check inside one target. Collect-all, `factory.toml:` prefixed,
/// one message per defect with a concrete example. References are the
/// only new surface: a file with no `plugins` keys validates exactly
/// as before.
pub fn definition_errors(factory: &Factory) -> Vec<String> {
    let mut errors = Vec::new();
    let declares_plugins = factory
        .target
        .iter()
        .any(|target| !target.plugins.is_empty());
    if declares_plugins && factory.schema < 2 {
        errors.push(format!(
            "factory.toml: the target plugins require schema = 2; the file declares \
             schema {0}",
            factory.schema
        ));
    }
    for target in &factory.target {
        let mut names = std::collections::BTreeSet::new();
        for plugin in &target.plugins {
            let place = format!("[[target]] repo = {}. plugins", toml_quote(&target.repo));
            errors.extend(plugin.grammar_errors(&format!("{place}. name")));
            if !names.insert(plugin.name.clone()) {
                errors.push(format!(
                    "factory.toml: {place} name {:?} is a duplicate in this target — one \
                     name, one reference",
                    plugin.name
                ));
            }
        }
    }
    errors
}

/// The load-time resolvability check (issue #293): every declared
/// reference's source must resolve against the catalog snapshot —
/// the grammar and schema half is [`definition_errors`], this is the
/// source half. One message per defect, prefixed `plugin catalog:` and
/// naming the target, the plugin, the class and the whole detail.
pub fn load_time_errors(factory: &Factory, snapshot: &CatalogSnapshot) -> Vec<String> {
    let mut errors = definition_errors(factory);
    for target in &factory.target {
        if target.plugins.is_empty() {
            continue;
        }
        for plugin in &target.plugins {
            let record = snapshot.sources.get(&plugin.source);
            let record = match record {
                Some(record) => record,
                None => {
                    errors.push(format!(
                        "plugin catalog: target {:?} plugin {:?}: source {:?} resolves to \
                         no entry in the plugin catalog — source not found",
                        target.repo, plugin.name, plugin.source
                    ));
                    continue;
                }
            };
            if record.transport == SourceTransport::Unreachable {
                errors.push(format!(
                    "plugin catalog: target {:?} plugin {:?}: source {:?} is unreachable \
                     — network unreachable{}",
                    target.repo,
                    plugin.name,
                    plugin.source,
                    join_detail(&record.detail)
                ));
            }
        }
    }
    errors
}

/// The `; detail` tail a message carries when the record has one.
fn join_detail(detail: &str) -> String {
    let detail = detail.trim();
    if detail.is_empty() {
        String::new()
    } else {
        format!(" — {detail}")
    }
}

/// A string in the TOML basic-string spelling the file's own error
/// paths use.
fn toml_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------
// The unit tests: the pure layer's own checks
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    /// A definition that both parses and validates clean: the full
    /// valid table shape the file's own tests parse, one watched
    /// trusted target, and the `[[target.plugins]]` fragment the test
    /// names. A fragment that carries references rides `schema = 2`
    /// (the schema the references demand); an empty fragment rides
    /// `schema = 1` — the un-bumped file, exact pre-#293 shape.
    fn factory_with(plugins_fragment: &str) -> crate::factory::Factory {
        let schema = if plugins_fragment.is_empty() { 1 } else { 2 };
        crate::factory::Factory::parse(&format!(
            "schema = {schema}\n\
             trusted_authors = [\"masoudghanbarii\"]\n\
             [modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\n\
             improve = \"shadow\"\nintake = \"on\"\nscript = \"off\"\noptimize = \"off\"\n\
             delivery = \"off\"\n\
             [promotion]\nafter = 5\n\
             [budgets]\nretries_per_item = 3\nscript_seconds = 30\nscript_operations = 200\n\
             run_minutes = 60\nruns_per_hour = 10\ncooldown_seconds = 420\nmax_pending = 12\n\
             [models]\nchain = [\"m1\"]\n\
             [release]\nquiet_minutes = 60\n\
             [watch]\nminutes = 10\n\
             [improve]\nmax_open = 3\ntrial_items = 10\n\
             [frozen]\npaths = []\n\
             [[target]]\nrepo = \"masoudghanbarii/spiral\"\ndefault_branch = \"master\"\n\
             release = \"tag\"\ncd = false\n{plugins_fragment}",
            plugins_fragment = plugins_fragment
        ))
        .expect("the definition parses")
    }

    fn plugin(name: &str, source: &str) -> PluginRef {
        PluginRef {
            name: name.to_string(),
            source: source.to_string(),
            revision: None,
            secret: None,
        }
    }

    fn snapshot() -> CatalogSnapshot {
        CatalogSnapshot {
            sources: BTreeMap::from([
                (
                    "github:octo/lint-plugin".to_string(),
                    SourceRecord {
                        revisions: vec!["v1.2.3".to_string(), "v1.2.4".to_string()],
                        cached_as: Some("lint-plugin@v1.2.3".to_string()),
                        auth: SourceAuth::Open,
                        transport: SourceTransport::Reachable,
                        detail: String::new(),
                    },
                ),
                (
                    "https://git.corp/auth-fail/lint.git".to_string(),
                    SourceRecord {
                        revisions: vec!["v0.1.0".to_string()],
                        cached_as: None,
                        auth: SourceAuth::Failed,
                        transport: SourceTransport::Reachable,
                        detail: "the source's token was refused".to_string(),
                    },
                ),
                (
                    "https://git.corp/dark/repo.git".to_string(),
                    SourceRecord {
                        revisions: vec![],
                        cached_as: Some("dark@v1".to_string()),
                        auth: SourceAuth::Open,
                        transport: SourceTransport::Unreachable,
                        detail: "the relay's last attempt timed out".to_string(),
                    },
                ),
            ]),
            secrets: BTreeMap::from([
                (
                    "LINT_API_TOKEN".to_string(),
                    SecretRecord {
                        resolved: true,
                        detail: String::new(),
                    },
                ),
                (
                    "BROKEN_TOKEN".to_string(),
                    SecretRecord {
                        resolved: false,
                        detail: "the server's broker has no lease for it".to_string(),
                    },
                ),
            ]),
        }
    }

    #[test]
    fn grammar_accepts_the_shorthand_and_urls() {
        assert!(valid_source("github:octo/lint-plugin"));
        assert!(valid_source("https://git.corp/octo/lint.git"));
        assert!(valid_source("http://git.corp/octo/lint.git"));
        assert!(!valid_source(""));
        assert!(!valid_source("octo/lint-plugin"));
        assert!(!valid_source("git@github.com:octo/lint-plugin.git"));
        assert!(!valid_source("https://git.corp/octo/a b.git"));
        assert!(!valid_source("github:octo"));
        assert!(!valid_source("github:octo/"));
    }

    #[test]
    fn grammar_refuses_bad_revisions_and_secrets() {
        assert!(valid_revision("v1.2.3"));
        assert!(valid_revision("main@2026-12-17"));
        assert!(!valid_revision(""));
        assert!(!valid_revision("-main"));
        assert!(!valid_revision(":refs"));
        assert!(!valid_revision("main branch"));
        assert!(valid_secret_ref("LINT_API_TOKEN"));
        assert!(valid_secret_ref("corp.build-token"));
        assert!(!valid_secret_ref(""));
        assert!(!valid_secret_ref("with space"));
        assert!(!valid_secret_ref("${env}"));
    }

    #[test]
    fn every_reference_defect_is_named_with_its_example() {
        let bad = PluginRef {
            name: String::new(),
            source: "git@host:repo".to_string(),
            revision: Some("-bad".to_string()),
            secret: Some("a b".to_string()),
        };
        let errors = bad.grammar_errors("[[target]] repo = \"o/r\" plugins");
        assert_eq!(errors.len(), 4);
        assert!(errors[0].contains("factory.toml:"));
        assert!(
            errors[0].contains("e.g. name = \"lint-pack\""),
            "{errors:?}"
        );
        assert!(
            errors[3].contains("e.g. secret = \"LINT_API_TOKEN\""),
            "{errors:?}"
        );
    }

    #[test]
    fn the_queue_resolves_a_healthy_reference() {
        let healthy = PluginRef {
            secret: Some("LINT_API_TOKEN".to_string()),
            ..plugin("lint", "github:octo/lint-plugin")
        };
        assert_eq!(validate_at_queue(&[healthy], &snapshot()), Ok(()));
    }

    #[test]
    fn an_unresolvable_source_is_source_not_found() {
        let refs = [plugin("missing", "github:octo/nowhere")];
        let Err(errors) = validate_at_queue(&refs, &snapshot()) else {
            panic!("expected a failure");
        };
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].class(), ErrorClass::SourceNotFound);
        assert_eq!(errors[0].class().code(), "source_not_found");
        assert_eq!(errors[0].plugin(), "missing");
        assert_eq!(errors[0].source(), Some("github:octo/nowhere"));
    }

    #[test]
    fn a_revision_off_the_resolved_state_is_never_fallback_replaced() {
        let pinned = PluginRef {
            revision: Some("v9.9.9".to_string()),
            ..plugin("lint", "github:octo/lint-plugin")
        };
        let Err(errors) = validate_at_queue(&[pinned], &snapshot()) else {
            panic!("expected a failure");
        };
        match &errors[0] {
            PluginError::RevisionNotAvailable {
                plugin,
                source,
                revision,
                cached_as,
                ..
            } => {
                assert_eq!(plugin, "lint");
                assert_eq!(source, "github:octo/lint-plugin");
                assert_eq!(revision, "v9.9.9");
                assert_eq!(cached_as.as_deref(), Some("lint-plugin@v1.2.3"));
            }
            other => panic!("wrong class: {other}"),
        }
    }

    #[test]
    fn an_auth_failed_source_is_classified() {
        let refs = [plugin("lint", "https://git.corp/auth-fail/lint.git")];
        let Err(errors) = validate_at_queue(&refs, &snapshot()) else {
            panic!("expected a failure");
        };
        assert_eq!(errors[0].class().code(), "authentication_failed");
        assert!(
            errors[0]
                .to_string()
                .contains("the source's token was refused"),
            "{errors:?}"
        );
    }

    #[test]
    fn an_unexpanded_secret_names_the_reference() {
        let refs = [PluginRef {
            secret: Some("WHICH_TOKEN".to_string()),
            ..plugin("lint", "github:octo/lint-plugin")
        }];
        let Err(errors) = validate_at_queue(&refs, &snapshot()) else {
            panic!("expected a failure");
        };
        assert_eq!(errors[0].class().code(), "secret_expansion_failed");
        assert_eq!(errors[0].secret(), Some("WHICH_TOKEN"));
        assert!(errors[0].source().is_none());
    }

    #[test]
    fn an_unreachable_source_is_classified() {
        let refs = [plugin("dark", "https://git.corp/dark/repo.git")];
        let Err(errors) = validate_at_queue(&refs, &snapshot()) else {
            panic!("expected a failure");
        };
        assert_eq!(errors[0].class().code(), "network_unreachable");
        assert!(
            errors[0]
                .to_string()
                .contains("the relay's last attempt timed out"),
            "{errors:?}"
        );
    }

    #[test]
    fn every_reference_is_checked_none_short_circuits() {
        let refs = [
            plugin("a", "github:octo/nowhere"),
            plugin("b", "github:octo/also-nowhere"),
        ];
        let Err(errors) = validate_at_queue(&refs, &snapshot()) else {
            panic!("expected failures");
        };
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].plugin(), "a");
        assert_eq!(errors[1].plugin(), "b");
    }

    #[test]
    fn an_unreadable_snapshot_fails_every_reference_closed() {
        let refs = [plugin("a", "github:octo/lint-plugin")];
        let errors = CatalogSnapshot::unresolved(&refs, "the store read not");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].class().code(), "source_not_found");
        assert!(errors[0].to_string().contains("the store read not"));
    }

    #[test]
    fn the_display_prose_is_the_whole_story() {
        let pinned = PluginRef {
            revision: Some("v9.9.9".to_string()),
            ..plugin("lint", "github:octo/lint-plugin")
        };
        let Err(errors) = validate_at_queue(&[pinned], &snapshot()) else {
            panic!("expected failures");
        };
        let prose = errors[0].to_string();
        assert_eq!(
            prose,
            "plugin \"lint\" source \"github:octo/lint-plugin\" does not carry revision \
             \"v9.9.9\" (the cache holds \"lint-plugin@v1.2.3\") — revision not available"
        );
    }

    #[test]
    fn the_classes_round_trip_through_their_codes() {
        for class in [
            ErrorClass::SourceNotFound,
            ErrorClass::RevisionNotAvailable,
            ErrorClass::AuthenticationFailed,
            ErrorClass::SecretExpansionFailed,
            ErrorClass::NetworkUnreachable,
        ] {
            assert_eq!(ErrorClass::parse_code(class.code()), Some(class));
        }
        assert_eq!(ErrorClass::parse_code("generic_failure"), None);
    }

    #[test]
    fn a_definition_without_plugins_needs_nothing_new() {
        let factory = factory_with("");
        assert!(definition_errors(&factory).is_empty());
    }

    #[test]
    fn a_schema_1_file_carrying_plugins_is_told_to_bump() {
        let factory = crate::factory::Factory::parse(
            "schema = 1\n\
             trusted_authors = [\"masoudghanbarii\"]\n\
             [modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\n\
             improve = \"shadow\"\nintake = \"on\"\nscript = \"off\"\noptimize = \"off\"\n\
             delivery = \"off\"\n\
             [promotion]\nafter = 5\n\
             [budgets]\nretries_per_item = 3\nscript_seconds = 30\nscript_operations = 200\n\
             run_minutes = 60\nruns_per_hour = 10\ncooldown_seconds = 420\nmax_pending = 12\n\
             [models]\nchain = [\"m1\"]\n\
             [release]\nquiet_minutes = 60\n\
             [watch]\nminutes = 10\n\
             [improve]\nmax_open = 3\ntrial_items = 10\n\
             [frozen]\npaths = []\n\
             [[target]]\nrepo = \"masoudghanbarii/spiral\"\ndefault_branch = \"master\"\n\
             release = \"tag\"\ncd = false\n\
             [[target.plugins]]\nname = \"lint\"\nsource = \"github:octo/lint-plugin\"\n",
        )
        .expect("the reference parses");
        assert!(
            !factory.target[0].plugins.is_empty(),
            "the field rides the parse"
        );
        let errors = definition_errors(&factory);
        assert!(
            errors
                .iter()
                .any(|e| e.contains("require schema = 2") && e.contains("declares schema 1")),
            "{errors:?}"
        );
    }

    #[test]
    fn a_schema_2_file_carrying_plugins_carries_no_schema_error() {
        let factory = factory_with(
            "[[target.plugins]]\nname = \"lint\"\nsource = \"github:octo/lint-plugin\"\n",
        );
        assert!(!factory.target[0].plugins.is_empty());
        let errors = definition_errors(&factory);
        assert!(
            !errors.iter().any(|e| e.contains("schema = 2")),
            "{errors:?}"
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn grammar_and_duplicate_names_are_the_files_load_errors() {
        let factory = factory_with(
            "[[target.plugins]]\nname = \"lint\"\nsource = \"git@host:repo.git\"\n\n\
             [[target.plugins]]\nname = \"lint\"\nsource = \"github:octo/x\"\n",
        );
        assert!(factory.schema >= 2);
        let errors = definition_errors(&factory);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors[0].contains("is not a source identifier"),
            "{errors:?}"
        );
        assert!(
            errors[1].contains("is a duplicate in this target"),
            "{errors:?}"
        );
    }

    #[test]
    fn load_time_errors_name_target_plugin_and_source() {
        let factory =
            factory_with("[[target.plugins]]\nname = \"lint\"\nsource = \"github:octo/nowhere\"\n");
        let errors = load_time_errors(&factory, &snapshot());
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("plugin catalog:"), "{errors:?}");
        assert!(
            errors[0].contains("\"masoudghanbarii/spiral\""),
            "{errors:?}"
        );
        assert!(errors[0].contains("\"lint\""), "{errors:?}");
        assert!(errors[0].contains("source not found"), "{errors:?}");
    }

    #[test]
    fn the_definition_toml_round_trips_the_reference() {
        let factory = factory_with(
            "[[target.plugins]]\nname = \"lint\"\nsource = \"github:octo/lint-plugin\"\n\
             revision = \"v1.2.3\"\nsecret = \"LINT_API_TOKEN\"\n",
        );
        let reference = &factory.target[0].plugins[0];
        assert_eq!(reference.name, "lint");
        assert_eq!(reference.source, "github:octo/lint-plugin");
        assert_eq!(reference.revision.as_deref(), Some("v1.2.3"));
        assert_eq!(reference.secret.as_deref(), Some("LINT_API_TOKEN"));
        // The export keeps the reference whole (deny_unknown_fields, plus
        // a skip of the absent optionals): the writer's shape is the
        // reader's shape.
        let exported = serde_json::to_value(reference).expect("serializes");
        assert_eq!(
            exported,
            json!({
                "name": "lint",
                "source": "github:octo/lint-plugin",
                "revision": "v1.2.3",
                "secret": "LINT_API_TOKEN",
            })
        );
        // And an unknown key is refused, never silently adopted.
        let raw: Value = json!({"name": "lint", "source": "github:octo/x", "wat": 1});
        let result: Result<PluginRef, _> = serde_json::from_value(raw);
        assert!(result.is_err());
    }
}
