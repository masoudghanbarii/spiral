//! spiral_store::attachment_store - the filesystem per-run attachment
//! registry (issue #1720).
//!
//! Layout under the Spiral home:
//! `attachments/<work-item>/<run>/<message>/content` with a per-message
//! `manifest.json` and a hash-chained per-run `manifest.json` at
//! `attachments/<work-item>/<run>/manifest.json`.
//!
//! There is no recency index and no newest-first lookup: `resolve` only
//! ever looks inside the calling run's own directory (or inside an
//! explicitly granted, hash-pinned cross-run manifest when `allow_shared`
//! is set). Canonical paths and symlinks are checked on every resolution
//! and materialization so `../` or symlink escapes fail closed.

use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use spiral_core::attachment::{
    check_entry_rel_path, content_rel_path, message_rel_dir, parse_reference, run_rel_dir,
    sha256_hex, validate_segment, work_item_dir, AttachmentError, AttachmentManifest,
    AttachmentManifestEntry, AttachmentPolicy, AttachmentScope, CrossRunGrant, ResolvedAttachment,
    ATTACHMENT_SCHEMA,
};
use spiral_core::span::ItemRef;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The per-message `manifest.json` written beside `content`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageFileManifest {
    pub schema: u64,
    pub factory_version: String,
    pub item: ItemRef,
    pub run: u64,
    pub message_id: String,
    pub source: String,
    pub sha256: String,
    pub bytes: u64,
    pub rel_path: String,
}

/// A cross-run / escape violation found in a worktree's `attachments/`
/// tree after an agent ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeViolation {
    pub reason: String,
    pub path: PathBuf,
    pub detail: String,
}

/// The run-scoped attachment registry rooted at `<home>/attachments`.
#[derive(Debug, Clone)]
pub struct AttachmentStore {
    home: PathBuf,
}

impl AttachmentStore {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    /// `<home>/attachments`.
    pub fn root(&self) -> PathBuf {
        self.home.join("attachments")
    }

    /// `<home>/attachments/<work-item>/<run>`.
    pub fn run_dir(&self, item: &ItemRef, run: u64) -> PathBuf {
        self.home.join(run_rel_dir(item, run))
    }

    /// Recency lookup is never served: explicit error, never a newest file.
    pub fn resolve_latest(
        &self,
        _scope: &AttachmentScope,
    ) -> Result<ResolvedAttachment, AttachmentError> {
        Err(AttachmentError::RecencyLookupDisabled)
    }

    /// Load and chain-verify a run's manifest.
    pub fn load_manifest(
        &self,
        item: &ItemRef,
        run: u64,
        factory_version: &str,
    ) -> Result<AttachmentManifest, AttachmentError> {
        let path = self.run_dir(item, run).join("manifest.json");
        let raw = fs::read(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => AttachmentError::OutOfScope {
                reference: format!("{item}:{run}"),
                detail: "run has no attachment manifest".to_string(),
            },
            _ => AttachmentError::Io(format!("reading {}: {e}", path.display())),
        })?;
        let manifest: AttachmentManifest =
            serde_json::from_slice(&raw).map_err(|e| AttachmentError::ManifestInvalid {
                detail: format!("{}: {e}", path.display()),
            })?;
        manifest.verify(factory_version, item, run)?;
        Ok(manifest)
    }

    /// Resolve an explicit reference strictly inside `scope`'s run root.
    /// Cross-run reads are refused unless `policy.allow_shared` is true
    /// and a `CrossRunGrant` names the exact four-part key and hash.
    pub fn resolve(
        &self,
        scope: &AttachmentScope,
        reference: &str,
        policy: &AttachmentPolicy,
        grants: &[CrossRunGrant],
    ) -> Result<ResolvedAttachment, AttachmentError> {
        // Parse first: traversal / "latest" never touch the filesystem.
        let message_id = parse_reference(reference)?;
        let current = self.load_manifest(&scope.item, scope.run, &scope.factory_version)?;
        if let Some(entry) = current.entry(&message_id) {
            let root = self.canonical_run_root(&scope.item, scope.run)?;
            let path = self
                .run_dir(&scope.item, scope.run)
                .join(message_id.as_str())
                .join("content");
            self.read_verified_contained(&root, &path, entry)?;
            return Ok(ResolvedAttachment {
                scope: scope.clone(),
                entry: entry.clone(),
            });
        }

        if !policy.allow_shared {
            return Err(AttachmentError::OutOfScope {
                reference: reference.to_string(),
                detail: format!("message {message_id} is not attached to run {}", scope.run),
            });
        }
        for grant in grants {
            if grant.message_id != message_id {
                continue;
            }
            let gm = match self.load_manifest(&grant.item, grant.run, &grant.factory_version) {
                Ok(gm) => gm,
                Err(_) => continue,
            };
            if !grant.covers(&gm, &message_id) {
                continue;
            }
            if let Some(entry) = gm.entry(&message_id) {
                let root = self.canonical_run_root(&gm.item, gm.run)?;
                let path = self
                    .run_dir(&gm.item, gm.run)
                    .join(&entry.message_id)
                    .join("content");
                self.read_verified_contained(&root, &path, entry)?;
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
        Err(AttachmentError::OutOfScope {
            reference: reference.to_string(),
            detail: format!("no explicit grant for message {message_id}"),
        })
    }

    /// Read and return the content bytes of a resolved in-run attachment
    /// (re-verifies containment and hash).
    pub fn read_content(&self, resolved: &ResolvedAttachment) -> Result<Vec<u8>, AttachmentError> {
        let root = self.canonical_run_root(&resolved.scope.item, resolved.scope.run)?;
        let path = self
            .run_dir(&resolved.scope.item, resolved.scope.run)
            .join(&resolved.entry.message_id)
            .join("content");
        self.read_verified_contained(&root, &path, &resolved.entry)
    }

    /// Ingest bytes into `attachments/<wi>/<run>/<message>/content` plus
    /// manifests, returning the updated, hash-chained run manifest.
    ///
    /// If `<run>`'s directory already exists from a *different* attempt
    /// token or an invalid hash chain (a stale root after run-id reuse),
    /// the stale root is wiped inside its verified parent before a fresh
    /// manifest is written - a retry never inherits a prior attempt's
    /// files (pitfall 5).
    pub fn ingest(
        &self,
        scope: &AttachmentScope,
        attempt: &str,
        message_id: &str,
        source: &str,
        bytes: &[u8],
    ) -> Result<AttachmentManifest, AttachmentError> {
        validate_segment("message_id", message_id)?;
        validate_segment("attempt", attempt)?;
        if source.trim().is_empty() {
            return Err(AttachmentError::ManifestInvalid {
                detail: "attachment source must not be empty".to_string(),
            });
        }
        if scope.factory_version.trim().is_empty() {
            return Err(AttachmentError::ManifestInvalid {
                detail: "factory_version must not be empty".to_string(),
            });
        }
        let run_dir = self.prepare_run_root(scope, attempt)?;
        let msg_dir = run_dir.join(message_id);
        ensure_private_dir(&msg_dir, &run_dir)?;

        let content_path = msg_dir.join("content");
        reject_symlink(&content_path)?;
        write_atomic(&msg_dir, "content", bytes)?;

        let rel = content_rel_path(&scope.item, scope.run, message_id)?
            .to_string_lossy()
            .into_owned();
        let sha256 = sha256_hex(bytes);
        let byte_len = bytes.len() as u64;

        let msg_manifest = MessageFileManifest {
            schema: ATTACHMENT_SCHEMA,
            factory_version: scope.factory_version.clone(),
            item: scope.item.clone(),
            run: scope.run,
            message_id: message_id.to_string(),
            source: source.to_string(),
            sha256: sha256.clone(),
            bytes: byte_len,
            rel_path: rel.clone(),
        };
        let msg_json = serde_json::to_vec_pretty(&msg_manifest).map_err(|e| {
            AttachmentError::ManifestInvalid {
                detail: e.to_string(),
            }
        })?;
        write_atomic(&msg_dir, "manifest.json", &msg_json)?;

        // Merge into this attempt's existing run manifest (hash-chained
        // over every entry) so one run's manifest records the whole set,
        // never just the most recent ingest. Only a valid, same-attempt
        // manifest is merged into; anything else starts fresh.
        let mut manifest = match fs::read(run_dir.join("manifest.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice::<AttachmentManifest>(&raw).ok())
            .filter(|m| {
                m.attempt == attempt
                    && m.verify(&scope.factory_version, &scope.item, scope.run)
                        .is_ok()
            }) {
            Some(existing) => existing,
            None => AttachmentManifest::new(
                scope.factory_version.clone(),
                scope.item.clone(),
                scope.run,
                attempt.to_string(),
            ),
        };
        manifest.upsert(AttachmentManifestEntry {
            message_id: message_id.to_string(),
            source: source.to_string(),
            sha256,
            bytes: byte_len,
            rel_path: rel,
        })?;
        let manifest_json =
            serde_json::to_vec_pretty(&manifest).map_err(|e| AttachmentError::ManifestInvalid {
                detail: e.to_string(),
            })?;
        write_atomic(&run_dir, "manifest.json", &manifest_json)?;
        Ok(manifest)
    }

    /// Ingest from an explicit source file path. Refuses symlink sources,
    /// directories, and source paths inside another run's attachment
    /// root (a cross-run copy must go through an explicit grant, never
    /// silent file copying).
    pub fn ingest_file(
        &self,
        scope: &AttachmentScope,
        attempt: &str,
        message_id: &str,
        source: &str,
        source_path: &Path,
    ) -> Result<AttachmentManifest, AttachmentError> {
        if source_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(AttachmentError::Traversal {
                path: source_path.display().to_string(),
            });
        }
        let meta = fs::symlink_metadata(source_path)?;
        if meta.file_type().is_symlink() {
            return Err(AttachmentError::SymlinkEscape {
                path: source_path.display().to_string(),
            });
        }
        if !meta.is_file() {
            return Err(AttachmentError::ManifestInvalid {
                detail: format!("source {} is not a regular file", source_path.display()),
            });
        }
        if self.root().exists() {
            if let Ok(store_canon) = self.root().canonicalize() {
                let src_canon = source_path.canonicalize()?;
                if src_canon.starts_with(&store_canon) {
                    let own_root = self.run_dir(&scope.item, scope.run).canonicalize().ok();
                    if own_root
                        .as_ref()
                        .is_none_or(|own| !src_canon.starts_with(own))
                    {
                        return Err(AttachmentError::OutOfScope {
                            reference: source_path.display().to_string(),
                            detail: "source file lives in another run's attachment root"
                                .to_string(),
                        });
                    }
                }
            }
        }
        let bytes = fs::read(source_path)?;
        self.ingest(scope, attempt, message_id, source, &bytes)
    }

    /// Materialize `manifest` into an isolated worktree under the exact
    /// run-scoped relative layout (`attachments/<wi>/<run>/<message>/content`).
    /// Refuses symlink escapes and verifies every written file's hash.
    pub fn materialize_into_worktree(
        &self,
        manifest: &AttachmentManifest,
        worktree_root: &Path,
    ) -> Result<Vec<PathBuf>, AttachmentError> {
        manifest.verify(&manifest.factory_version, &manifest.item, manifest.run)?;
        let wt_canon = worktree_root.canonicalize()?;
        let store_run_canon = self.canonical_run_root(&manifest.item, manifest.run)?;
        let mut written = Vec::new();

        for entry in &manifest.entries {
            check_entry_rel_path(
                &manifest.item,
                manifest.run,
                &entry.message_id,
                &entry.rel_path,
            )?;
            let src = self
                .run_dir(&manifest.item, manifest.run)
                .join(&entry.message_id)
                .join("content");
            self.read_verified_contained(&store_run_canon, &src, entry)?;

            // Build each directory component step by step, refusing any
            // pre-existing symlink and checking canonical containment.
            let rel_dir = message_rel_dir(&manifest.item, manifest.run, &entry.message_id)?;
            let mut cur = worktree_root.to_path_buf();
            for comp in rel_dir.components() {
                let Component::Normal(seg) = comp else {
                    return Err(AttachmentError::Traversal {
                        path: entry.rel_path.clone(),
                    });
                };
                let parent_before = cur.clone();
                cur.push(seg);
                ensure_private_dir(&cur, &parent_before)?;
            }
            let dst = cur.join("content");
            reject_symlink(&dst)?;
            write_atomic(&cur, "content", &fs::read(&src)?)?;
            let dst_canon = dst.canonicalize()?;
            let wt_run_canon = cur.parent().unwrap_or(&cur).canonicalize()?;
            if !dst_canon.starts_with(&wt_canon) || !dst_canon.starts_with(&wt_run_canon) {
                return Err(AttachmentError::SymlinkEscape {
                    path: dst.display().to_string(),
                });
            }
            let bytes = fs::read(&dst)?;
            if sha256_hex(&bytes) != entry.sha256 || bytes.len() as u64 != entry.bytes {
                return Err(AttachmentError::HashMismatch {
                    message_id: entry.message_id.clone(),
                });
            }
            written.push(dst);
        }

        // Record the run manifest in the worktree's run root too, so the
        // agent and verifier can read exactly what was allowed.
        let mut wt_run_dir = worktree_root.to_path_buf();
        for comp in run_rel_dir(&manifest.item, manifest.run).components() {
            if let Component::Normal(seg) = comp {
                let parent_before = wt_run_dir.clone();
                wt_run_dir.push(seg);
                ensure_private_dir(&wt_run_dir, &parent_before)?;
            }
        }
        let manifest_json =
            serde_json::to_vec_pretty(manifest).map_err(|e| AttachmentError::ManifestInvalid {
                detail: e.to_string(),
            })?;
        reject_symlink(&wt_run_dir.join("manifest.json"))?;
        write_atomic(&wt_run_dir, "manifest.json", &manifest_json)?;
        Ok(written)
    }

    /// Scan `<worktree>/attachments/` (without following symlinks) for
    /// foreign run directories, symlinks escaping the run root, or
    /// tampered materialized content. Bounded and file-I/O only.
    pub fn audit_worktree(
        &self,
        worktree_root: &Path,
        scope: &AttachmentScope,
        manifest: &AttachmentManifest,
    ) -> Vec<WorktreeViolation> {
        let mut out: Vec<WorktreeViolation> = Vec::new();
        let attachments_dir = worktree_root.join("attachments");
        if !attachments_dir.exists() && !is_symlink(&attachments_dir) {
            return out;
        }
        let wt_canon = match worktree_root.canonicalize() {
            Ok(c) => c,
            Err(_) => return out,
        };
        let store_run_canon = self.run_dir(&scope.item, scope.run).canonicalize().ok();
        let own_rel_wi = work_item_dir(&scope.item);
        let own_run = scope.run.to_string();

        let mut budget = 4096;
        self.walk_attachments(
            &attachments_dir,
            worktree_root,
            &wt_canon,
            0,
            &mut budget,
            scope,
            manifest,
            &own_rel_wi,
            &own_run,
            &store_run_canon,
            &mut out,
        );
        out
    }

    /// Remove violating entries inside `<worktree>/attachments/` after an
    /// isolation failure, so no foreign attachment content remains in the
    /// worktree. Never removes the current run's own root directory.
    pub fn clean_worktree_violations(
        &self,
        worktree_root: &Path,
        scope: &AttachmentScope,
        violations: &[WorktreeViolation],
    ) -> usize {
        let Ok(wt_canon) = worktree_root.canonicalize() else {
            return 0;
        };
        let own_run_wt = worktree_root
            .join(run_rel_dir(&scope.item, scope.run))
            .canonicalize()
            .ok();
        let attachments_canon = worktree_root.join("attachments").canonicalize().ok();
        let mut removed = 0;
        let mut done: Vec<PathBuf> = Vec::new();
        for v in violations {
            let p = &v.path;
            if done.contains(p) || *p == worktree_root.join("attachments") {
                continue;
            }
            if own_run_wt.as_ref().is_some_and(|own| p == own) {
                continue;
            }
            // Only remove a path whose canonical parent sits under
            // `<wt>/attachments` (for symlinks, removes the link itself).
            let Some(parent) = p.parent().and_then(|d| d.canonicalize().ok()) else {
                continue;
            };
            if !parent.starts_with(&wt_canon)
                || attachments_canon
                    .as_ref()
                    .is_none_or(|a| !parent.starts_with(a))
            {
                continue;
            }
            let removed_ok = match fs::symlink_metadata(p) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                    fs::remove_dir_all(p).is_ok()
                }
                Ok(_) => fs::remove_file(p).is_ok(),
                Err(_) => false,
            };
            if removed_ok {
                removed += 1;
                done.push(p.clone());
            }
        }
        removed
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_attachments(
        &self,
        dir: &Path,
        lexical_wt: &Path,
        wt_canon: &Path,
        depth: usize,
        budget: &mut usize,
        scope: &AttachmentScope,
        manifest: &AttachmentManifest,
        own_wi: &str,
        own_run: &str,
        store_run_canon: &Option<PathBuf>,
        out: &mut Vec<WorktreeViolation>,
    ) {
        if *budget == 0 || depth > 6 {
            return;
        }
        *budget -= 1;
        let Ok(read) = fs::read_dir(dir) else { return };
        for entry in read.filter_map(|e| e.ok()).take(2048) {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            let rel: Vec<String> = path
                .strip_prefix(lexical_wt)
                .unwrap_or(&path)
                .components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect();
            // rel: attachments [wi] [run] [message] [file...]
            if rel.len() >= 2 && rel[1] != own_wi {
                if !out.iter().any(|v| v.path == path) {
                    out.push(WorktreeViolation {
                        reason: "cross_run_worktree_write".to_string(),
                        detail: format!(
                            "foreign attachment item directory in worktree: {}",
                            path.display()
                        ),
                        path: path.clone(),
                    });
                }
                continue;
            }
            if rel.len() >= 3 && rel[2] != own_run {
                if !out.iter().any(|v| v.path == path) {
                    out.push(WorktreeViolation {
                        reason: "cross_run_worktree_write".to_string(),
                        detail: format!(
                            "foreign run attachment directory in worktree: {}",
                            path.display()
                        ),
                        path: path.clone(),
                    });
                }
                continue;
            }
            if ft.is_symlink() {
                let target = fs::canonicalize(&path).ok();
                let wt_run = wt_canon
                    .join("attachments")
                    .join(own_wi)
                    .join(own_run)
                    .canonicalize()
                    .ok();
                let inside = target.as_ref().is_some_and(|t| {
                    wt_run.as_ref().is_some_and(|w| t.starts_with(w))
                        || store_run_canon.as_ref().is_some_and(|s| t.starts_with(s))
                });
                if !inside {
                    out.push(WorktreeViolation {
                        reason: "attachment_symlink_escape".to_string(),
                        detail: format!(
                            "attachment symlink points outside run root: {}",
                            path.display()
                        ),
                        path: path.clone(),
                    });
                }
                continue;
            }
            if ft.is_dir() {
                self.walk_attachments(
                    &path,
                    lexical_wt,
                    wt_canon,
                    depth + 1,
                    budget,
                    scope,
                    manifest,
                    own_wi,
                    own_run,
                    store_run_canon,
                    out,
                );
            } else if ft.is_file() && entry.file_name() == "content" && rel.len() >= 4 {
                let message_id = &rel[3];
                if let Some(expected) = manifest.entry(message_id) {
                    let bad = fs::read(&path)
                        .map(|b| {
                            sha256_hex(&b) != expected.sha256 || b.len() as u64 != expected.bytes
                        })
                        .unwrap_or(true);
                    if bad {
                        out.push(WorktreeViolation {
                            reason: "attachment_content_tampered".to_string(),
                            detail: format!(
                                "materialized attachment hash mismatch: {}",
                                path.display()
                            ),
                            path: path.clone(),
                        });
                    }
                }
            }
        }
    }

    fn canonical_run_root(&self, item: &ItemRef, run: u64) -> Result<PathBuf, AttachmentError> {
        let run_dir = self.run_dir(item, run);
        if is_symlink(&run_dir) {
            return Err(AttachmentError::SymlinkEscape {
                path: run_dir.display().to_string(),
            });
        }
        let root_canon = self.root().canonicalize()?;
        let wi_dir = self.root().join(work_item_dir(item));
        if is_symlink(&self.root()) || is_symlink(&wi_dir) {
            return Err(AttachmentError::SymlinkEscape {
                path: run_dir.display().to_string(),
            });
        }
        let wi_canon = wi_dir.canonicalize()?;
        if wi_canon.parent() != Some(root_canon.as_path()) {
            return Err(AttachmentError::Traversal {
                path: run_dir.display().to_string(),
            });
        }
        let run_canon = run_dir.canonicalize()?;
        if run_canon.parent() != Some(wi_canon.as_path())
            || run_canon
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                != Some(run.to_string())
        {
            return Err(AttachmentError::Traversal {
                path: run_dir.display().to_string(),
            });
        }
        Ok(run_canon)
    }

    fn prepare_run_root(
        &self,
        scope: &AttachmentScope,
        attempt: &str,
    ) -> Result<PathBuf, AttachmentError> {
        ensure_private_dir(&self.root(), &self.home)?;
        let wi_dir = self.root().join(work_item_dir(&scope.item));
        ensure_private_dir(&wi_dir, &self.root())?;
        let run_dir = self.run_dir(&scope.item, scope.run);
        reject_symlink(&run_dir)?;

        if run_dir.exists() {
            let stale = match fs::read(run_dir.join("manifest.json")) {
                Ok(raw) => match serde_json::from_slice::<AttachmentManifest>(&raw) {
                    Ok(existing) => {
                        existing.attempt != attempt
                            || existing
                                .verify(&scope.factory_version, &scope.item, scope.run)
                                .is_err()
                    }
                    Err(_) => true,
                },
                // A run root with no readable manifest and existing content is
                // unverified: never merge into it, wipe it fresh.
                Err(_) => true,
            };
            if stale {
                // Verify canonical containment before removing anything.
                let wi_canon = wi_dir.canonicalize()?;
                let run_canon = run_dir.canonicalize()?;
                if run_canon.parent() != Some(wi_canon.as_path())
                    || run_canon
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        != Some(scope.run.to_string())
                {
                    return Err(AttachmentError::Traversal {
                        path: run_dir.display().to_string(),
                    });
                }
                fs::remove_dir_all(&run_dir)?;
            }
        }
        ensure_private_dir(&run_dir, &wi_dir)?;
        self.canonical_run_root(&scope.item, scope.run)
    }

    fn read_verified_contained(
        &self,
        run_canon: &Path,
        path: &Path,
        entry: &AttachmentManifestEntry,
    ) -> Result<Vec<u8>, AttachmentError> {
        let msg_dir = path.parent().ok_or_else(|| AttachmentError::Traversal {
            path: path.display().to_string(),
        })?;
        if is_symlink(msg_dir) || is_symlink(path) {
            return Err(AttachmentError::SymlinkEscape {
                path: path.display().to_string(),
            });
        }
        let msg_canon = msg_dir.canonicalize()?;
        if msg_canon.parent() != Some(run_canon)
            || msg_canon
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                != Some(entry.message_id.clone())
        {
            return Err(AttachmentError::Traversal {
                path: path.display().to_string(),
            });
        }
        let canon = path.canonicalize()?;
        if !canon.starts_with(run_canon) || canon.parent() != Some(msg_canon.as_path()) {
            return Err(AttachmentError::SymlinkEscape {
                path: path.display().to_string(),
            });
        }
        let bytes = fs::read(&canon)?;
        if sha256_hex(&bytes) != entry.sha256 || bytes.len() as u64 != entry.bytes {
            return Err(AttachmentError::HashMismatch {
                message_id: entry.message_id.clone(),
            });
        }
        Ok(bytes)
    }
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn reject_symlink(path: &Path) -> Result<(), AttachmentError> {
    if is_symlink(path) {
        Err(AttachmentError::SymlinkEscape {
            path: path.display().to_string(),
        })
    } else {
        Ok(())
    }
}

fn ensure_private_dir(path: &Path, expected_parent_canon: &Path) -> Result<(), AttachmentError> {
    reject_symlink(path)?;
    if path.exists() {
        if !path.is_dir() {
            return Err(AttachmentError::ManifestInvalid {
                detail: format!("{} exists and is not a directory", path.display()),
            });
        }
    } else {
        fs::create_dir(path).or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                // Parent not created yet (e.g. home itself): create parents,
                // but caller creates parents one level at a time so the
                // fallback is only for the top-level home directory.
                fs::create_dir_all(path)
            } else {
                Err(e)
            }
        })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    if !expected_parent_canon.as_os_str().is_empty() {
        let parent_canon = path.parent().and_then(|p| p.canonicalize().ok());
        if let Some(pc) = parent_canon {
            let expected = expected_parent_canon
                .canonicalize()
                .unwrap_or_else(|_| expected_parent_canon.to_path_buf());
            if pc != expected {
                return Err(AttachmentError::SymlinkEscape {
                    path: path.display().to_string(),
                });
            }
        }
    }
    Ok(())
}

fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), AttachmentError> {
    let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{}-{counter}.tmp", std::process::id()));
    let result = (|| -> Result<(), AttachmentError> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        drop(file);
        fs::rename(&tmp, dir.join(name))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
