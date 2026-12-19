//! spiral_store::plugin_catalog — the server-side plugin state the
//! validation layer resolves against (issue #293), under the store
//! home:
//!
//! ```text
//! plugins/
//!   catalog.json      the catalog document (schema-stamped, serde_json,
//!                     0600, written by atomic replace)
//! ```
//!
//! One row per known source — the identifier exactly as the factory's
//! `[[target]]` references write it, the revisions its resolved state
//! carries, the cached identifier its cache holds, and its auth and
//! transport records — plus the secret-expansion table, keyed by
//! reference name: whether the server can expand each reference, never
//! the material itself. An operator (or the tooling around the
//! resolution) maintains the document; the validation layer only reads,
//! fails closed on anything unreadable, and records its verdicts on
//! the spans.
//!
//! Permissions follow ADR-0001 D12: directories `0700`, files `0600`.
//! A missing document reads as an empty catalog (the first-run state,
//! where every declared reference fails closed as `source not found`);
//! a document of another schema is fail-closed error, never
//! reinterpretation.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::trace::spiral_home;

/// The directory the store keeps under the spiral home.
const DIR: &str = "plugins";
/// The catalog document: schema-stamped, rewritten atomically.
const STATE_FILE: &str = "catalog.json";
/// The document's schema stamp (issue #293); a mismatch is fail-closed.
const SCHEMA: u64 = 1;

/// The catalog store's errors (issue #293): a document of another
/// schema is [`CatalogError::Schema`] — the file is never
/// reinterpreted; anything else is [`CatalogError::Io`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    /// The document carries a schema this build does not read:
    /// fail-closed.
    Schema(u64),
    /// The filesystem failed under the operation, or the document
    /// could not be parsed (a parse of an existing, stamped document).
    Io(String),
}

impl std::fmt::Display for CatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CatalogError::Schema(found) => {
                write!(
                    f,
                    "unknown plugin-catalog schema {found} — the document is not read"
                )
            }
            CatalogError::Io(message) => write!(f, "{message}"),
        }
    }
}

impl From<io::Error> for CatalogError {
    fn from(error: io::Error) -> Self {
        CatalogError::Io(error.to_string())
    }
}

/// One source's authentication record, as the document spells it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogAuth {
    /// The authentication's last state is open (the default).
    #[default]
    Open,
    /// The authentication failed.
    Failed,
}

/// One source's transport record, as the document spells it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogTransport {
    /// The transport's last state is healthy (the default).
    #[default]
    Reachable,
    /// The transport's last attempt failed below the protocol.
    Unreachable,
}

/// One secret-expansion entry's state, as the document spells it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSecretState {
    /// The server resolves the reference.
    #[default]
    Resolved,
    /// The server does not resolve the reference.
    Unresolved,
}

/// The catalog document (issue #293): the schema stamp, the known
/// sources and the secret-expansion table. Unknown keys are refused
/// (the same `deny_unknown_fields` posture the definition keeps), so
/// an operator's typo is a visible error, never a silent adoption.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogDocument {
    /// The document's schema; [`PluginCatalog::put`] stamps it, a read
    /// of another value is fail-closed [`CatalogError::Schema`].
    pub schema_version: u64,
    /// The known sources, one row per source identifier.
    #[serde(default)]
    pub sources: Vec<CatalogSource>,
    /// The secret-expansion table, keyed by reference name — the
    /// server's resolvability verdicts, never the material.
    #[serde(default)]
    pub secrets: BTreeMap<String, CatalogSecret>,
}

/// One known source: the identifier as the factory's references write
/// it, the revisions its resolved state carries, the cached identifier
/// (when a cache holds one), the auth and transport records and the
/// free detail the last failure carried.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogSource {
    /// The source identifier, spelled as the references name it.
    pub source: String,
    /// The revisions the source's resolved state carries; a pinned
    /// reference outside them is revision-not-available, never a
    /// fallback.
    #[serde(default)]
    pub revisions: Vec<String>,
    /// The cached identifier the source's cache holds, when one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_as: Option<String>,
    /// The source's authentication record.
    #[serde(default)]
    pub auth: CatalogAuth,
    /// The source's transport record.
    #[serde(default)]
    pub transport: CatalogTransport,
    /// The source's free detail (the last failure's message, when one
    /// was recorded) — carried whole onto the span.
    #[serde(default)]
    pub detail: String,
}

/// One secret-expansion entry: whether the server resolves the
/// reference, plus its free detail for the failure spans.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogSecret {
    /// Whether the server can expand the named reference.
    #[serde(default)]
    pub state: CatalogSecretState,
    /// The entry's free detail, carried whole on a failure span.
    #[serde(default)]
    pub detail: String,
}

impl CatalogDocument {
    /// The pure snapshot of this document: same facts, the shape the
    /// core's validation reads.
    fn snapshot(&self) -> spiral_core::plugins::CatalogSnapshot {
        use spiral_core::plugins::{
            CatalogSnapshot, SecretRecord, SourceAuth, SourceRecord, SourceTransport,
        };
        CatalogSnapshot {
            sources: self
                .sources
                .iter()
                .map(|source| {
                    (
                        source.source.clone(),
                        SourceRecord {
                            revisions: source.revisions.clone(),
                            cached_as: source.cached_as.clone(),
                            auth: match source.auth {
                                CatalogAuth::Open => SourceAuth::Open,
                                CatalogAuth::Failed => SourceAuth::Failed,
                            },
                            transport: match source.transport {
                                CatalogTransport::Reachable => SourceTransport::Reachable,
                                CatalogTransport::Unreachable => SourceTransport::Unreachable,
                            },
                            detail: source.detail.clone(),
                        },
                    )
                })
                .collect(),
            secrets: self
                .secrets
                .iter()
                .map(|(name, secret)| {
                    (
                        name.clone(),
                        SecretRecord {
                            resolved: secret.state == CatalogSecretState::Resolved,
                            detail: secret.detail.clone(),
                        },
                    )
                })
                .collect(),
        }
    }
}

/// The catalog store: `home/plugins/catalog.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCatalog {
    dir: PathBuf,
    path: PathBuf,
}

impl PluginCatalog {
    /// The store under the spiral home (`$SPIRAL_HOME`, the standard
    /// discovery): `home/plugins/`.
    pub fn default_store() -> io::Result<Self> {
        Self::open(&spiral_home())
    }

    /// The store under `home` — `home/plugins/`, the directory made
    /// owner-only (ADR-0001 D12).
    pub fn open(home: &Path) -> io::Result<Self> {
        Self::open_dir(&home.join(DIR))
    }

    /// The store at an explicit directory (tests bring their own).
    pub fn open_dir(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir).and_then(|()| set_dir_mode_0700(dir))?;
        let store = Self {
            dir: dir.to_path_buf(),
            path: dir.join(STATE_FILE),
        };
        Ok(store)
    }

    /// The directory the store keeps its document under.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The catalog document: a missing file reads as the empty
    /// first-run document; a schema mismatch or an unreadable document
    /// is a fail-closed error, never a reinterpretation.
    pub fn document(&self) -> Result<CatalogDocument, CatalogError> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(CatalogDocument {
                    schema_version: SCHEMA,
                    ..CatalogDocument::default()
                });
            }
            Err(e) => return Err(e.into()),
        };
        let document: CatalogDocument =
            serde_json::from_str(&text).map_err(|e| CatalogError::Io(e.to_string()))?;
        if document.schema_version != SCHEMA {
            return Err(CatalogError::Schema(document.schema_version));
        }
        Ok(document)
    }

    /// The document's pure snapshot — the shape the core's validation
    /// reads ([`spiral_core::plugins`]).
    pub fn snapshot(&self) -> Result<spiral_core::plugins::CatalogSnapshot, CatalogError> {
        self.document().map(|document| document.snapshot())
    }

    /// Replace the document atomically (the same write the owner
    /// directory keeps): the body staged to a `0600` temp file in the
    /// same directory, renamed over the path, through no world-readable
    /// instant. The caller's document is stamped [`SCHEMA`] on the way
    /// out; a call with no schema stamp does not fail — it stamps.
    pub fn put(&self, mut document: CatalogDocument) -> Result<(), CatalogError> {
        document.schema_version = SCHEMA;
        let body =
            serde_json::to_string_pretty(&document).map_err(|e| CatalogError::Io(e.to_string()))?;
        write_atomic(&self.path, &body)?;
        Ok(())
    }

    /// Whether nothing is recorded: the document is absent (or an
    /// empty one), so every declared reference fails closed as
    /// source-not-found — the first-run posture the validation layer
    /// never escapes silently.
    pub fn record_nothing(&self) -> Result<bool, CatalogError> {
        Ok(self.snapshot()?.is_absent())
    }
}

/// One document write, atomically (the owner directory's own shape):
/// staged to a uniquely named `0600` temp file in the target
/// directory, renamed over the path without ever passing through a
/// world-readable instant.
fn write_atomic(path: &Path, body: &str) -> io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("write path has no parent"))?;
    set_dir_mode_0700(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("spiral"),
        std::process::id()
    ));
    {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(body.as_bytes())?;
        file.flush()?;
    }
    fs::rename(&tmp, path)
}

/// A directory to `0700` (ADR-0001 D12).
fn set_dir_mode_0700(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = fs::metadata(dir)?.permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(dir, permissions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "spiral-plugin-catalog-{}-{label}",
            std::process::id()
        ))
    }

    fn sample() -> CatalogDocument {
        CatalogDocument {
            schema_version: SCHEMA,
            sources: vec![CatalogSource {
                source: "github:octo/lint-plugin".into(),
                revisions: vec!["v1.2.3".into()],
                cached_as: Some("octo/lint-plugin@v1.2.3".into()),
                auth: CatalogAuth::Open,
                transport: CatalogTransport::Reachable,
                detail: String::new(),
            }],
            secrets: BTreeMap::from([(
                "LINT_API_TOKEN".into(),
                CatalogSecret {
                    state: CatalogSecretState::Resolved,
                    detail: String::new(),
                },
            )]),
        }
    }

    #[test]
    fn a_missing_document_is_the_empty_first_run() {
        let store = PluginCatalog::open_dir(&temp_dir("missing")).expect("dir opens");
        let document = store.document().expect("absent reads empty");
        assert_eq!(
            document,
            CatalogDocument {
                schema_version: SCHEMA,
                ..CatalogDocument::default()
            }
        );
        assert!(store.record_nothing().expect("reads"));
    }

    #[test]
    fn a_document_round_trips_and_maps_to_the_snapshot() {
        let store = PluginCatalog::open_dir(&temp_dir("round-trip")).expect("dir opens");
        store.put(sample()).expect("writes");
        let document = store.document().expect("reads");
        assert_eq!(document, sample());
        assert!(!store.record_nothing().expect("reads"));

        let snapshot = store.snapshot().expect("maps");
        assert_eq!(snapshot.sources.len(), 1);
        let record = &snapshot.sources["github:octo/lint-plugin"];
        assert_eq!(record.revisions, vec!["v1.2.3"]);
        assert_eq!(record.cached_as.as_deref(), Some("octo/lint-plugin@v1.2.3"));
        assert!(snapshot.secrets["LINT_API_TOKEN"].resolved);
    }

    #[test]
    fn a_foreign_schema_is_fail_closed() {
        let store = PluginCatalog::open_dir(&temp_dir("schema")).expect("dir opens");
        // A `put` stamps the schema on the way out, so the foreign
        // stamp only exists when the bytes land outside the store's
        // writer — the operator's hand-edit or a newer build's write.
        std::fs::write(&store.path, r#"{"schema_version":99,"sources":[]}"#).expect("writes");
        match store.document() {
            Err(CatalogError::Schema(99)) => {}
            other => panic!("wrong error: {other:?}"),
        }
    }

    #[test]
    fn an_unknown_key_is_a_refused_parse() {
        let store = PluginCatalog::open_dir(&temp_dir("unknown")).expect("dir opens");
        std::fs::write(&store.path, r#"{"schema_version":1,"wat":1}"#).expect("writes");
        assert!(matches!(store.document(), Err(CatalogError::Io(_))));
    }

    #[test]
    fn unreachable_and_failed_states_map_through() {
        let store = PluginCatalog::open_dir(&temp_dir("states")).expect("dir opens");
        store
            .put(CatalogDocument {
                schema_version: SCHEMA,
                sources: vec![
                    CatalogSource {
                        source: "https://git.corp/dark.git".into(),
                        transport: CatalogTransport::Unreachable,
                        ..CatalogSource::default()
                    },
                    CatalogSource {
                        source: "https://git.corp/locked.git".into(),
                        auth: CatalogAuth::Failed,
                        ..CatalogSource::default()
                    },
                ],
                secrets: BTreeMap::new(),
            })
            .expect("writes");
        let snapshot = store.snapshot().expect("maps");
        assert!(snapshot.secrets.is_empty());
        assert_eq!(
            snapshot.sources["https://git.corp/dark.git"].transport,
            spiral_core::plugins::SourceTransport::Unreachable
        );
        assert_eq!(
            snapshot.sources["https://git.corp/locked.git"].auth,
            spiral_core::plugins::SourceAuth::Failed
        );
    }
}
