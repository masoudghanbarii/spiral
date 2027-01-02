//! spiral_exec::attachment_run - materializing and auditing one run's
//! attachment set before and after the agent prompt runs (issue #1720).
//!
//! Kept separate from `runner.rs` so the orchestration can be tested
//! directly with a temp store and a temp worktree. Every path handed to
//! the prompt is resolved from the run's own verified manifest.

use std::path::{Path, PathBuf};

use serde_json::Value;

use spiral_core::attachment::{
    prompt_section, AttachmentError, AttachmentManifest, AttachmentPolicy, AttachmentScope,
    CrossRunGrant, PromptViolation,
};
use spiral_core::span::span_id;
use spiral_store::attachment_store::{AttachmentStore, WorktreeViolation};

fn record_ingest(
    latest: &mut Option<AttachmentManifest>,
    issues: &mut Vec<PromptViolation>,
    result: Result<AttachmentManifest, AttachmentError>,
    label: &str,
) {
    match result {
        Ok(m) => *latest = Some(m),
        Err(err) => issues.push(PromptViolation {
            reason: "attachment_ingest_rejected".to_string(),
            reference: label.to_string(),
            detail: err.to_string(),
        }),
    }
}

/// This run's message text sources (issue body and triggering comment).
pub struct AttachmentText<'a> {
    pub body: &'a str,
    pub comment: Option<&'a (String, String)>,
}

/// One run's prepared attachment plan: manifest, scope, grants and where
/// files were materialized.
pub struct RunAttachmentPlan {
    pub policy: AttachmentPolicy,
    pub scope: AttachmentScope,
    pub manifest: AttachmentManifest,
    pub grants: Vec<CrossRunGrant>,
    pub grant_manifests: Vec<(CrossRunGrant, AttachmentManifest)>,
    pub store: AttachmentStore,
    pub materialized_in_worktree: bool,
    pub ingest_issues: Vec<PromptViolation>,
}

impl RunAttachmentPlan {
    /// Materialize this run's attachments into its per-run root and (when
    /// the worktree directory exists) into the isolated worktree. Any
    /// ingest error - traversal message ids, symlink sources, cross-run
    /// source paths - is captured as an isolation violation, never
    /// skipped silently.
    pub fn prepare(
        home: &Path,
        scope: AttachmentScope,
        policy: AttachmentPolicy,
        text: AttachmentText<'_>,
        payload: Option<&Value>,
        worktree_dir: Option<PathBuf>,
        nonce: &str,
    ) -> Self {
        let store = AttachmentStore::new(home);
        let attempt = span_id(
            "runtime",
            &format!("attachment-attempt:{nonce}:{}:{}", scope.run, scope.item),
        );
        let mut ingest_issues: Vec<PromptViolation> = Vec::new();
        let mut latest: Option<AttachmentManifest> = None;

        // The issue body and triggering comment are this run's message
        // attachments, under fixed explicit per-message ids.
        record_ingest(
            &mut latest,
            &mut ingest_issues,
            store.ingest(
                &scope,
                &attempt,
                "issue-body",
                &format!("issue-body:{}", scope.item),
                text.body.as_bytes(),
            ),
            "issue-body",
        );
        if let Some((login, comment_text)) = text.comment {
            record_ingest(
                &mut latest,
                &mut ingest_issues,
                store.ingest(
                    &scope,
                    &attempt,
                    "triggering-comment",
                    &format!("comment:{login}:{}", scope.item),
                    comment_text.as_bytes(),
                ),
                "triggering-comment",
            );
        }

        // Explicit payload attachments: `message_id`, `source`, and
        // either inline `content` or a local `path`. Never a free-form
        // filename the model searches for.
        if let Some(list) = payload
            .and_then(|p| p.get("attachments"))
            .and_then(Value::as_array)
        {
            for (idx, item) in list.iter().enumerate() {
                let message_id = item
                    .get("message_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let label = if message_id.is_empty() {
                    format!("payload.attachments[{idx}]")
                } else {
                    message_id.clone()
                };
                let source = item
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("payload")
                    .to_string();
                if let Some(text) = item.get("content").and_then(Value::as_str) {
                    record_ingest(
                        &mut latest,
                        &mut ingest_issues,
                        store.ingest(&scope, &attempt, &message_id, &source, text.as_bytes()),
                        &label,
                    );
                } else if let Some(path) = item.get("path").and_then(Value::as_str) {
                    record_ingest(
                        &mut latest,
                        &mut ingest_issues,
                        store.ingest_file(&scope, &attempt, &message_id, &source, Path::new(path)),
                        &label,
                    );
                } else {
                    ingest_issues.push(PromptViolation {
                        reason: "attachment_ingest_rejected".to_string(),
                        reference: label,
                        detail: "attachment entry needs `content` or `path`".to_string(),
                    });
                }
            }
        }

        // Explicit cross-run grants (default none; only read when
        // `allow_shared` is true at resolve/audit time).
        let mut grants: Vec<CrossRunGrant> = Vec::new();
        if let Some(list) = payload
            .and_then(|p| p.get("attachment_grants"))
            .and_then(Value::as_array)
        {
            for value in list {
                match serde_json::from_value::<CrossRunGrant>(value.clone()) {
                    Ok(grant) => grants.push(grant),
                    Err(err) => ingest_issues.push(PromptViolation {
                        reason: "invalid_cross_run_grant".to_string(),
                        reference: "attachment_grants".to_string(),
                        detail: err.to_string(),
                    }),
                }
            }
        }
        let mut grant_manifests = Vec::new();
        for grant in &grants {
            if let Ok(gm) = store.load_manifest(&grant.item, grant.run, &grant.factory_version) {
                if gm
                    .verify(&grant.factory_version, &grant.item, grant.run)
                    .is_ok()
                {
                    grant_manifests.push((grant.clone(), gm));
                }
            }
        }

        let manifest = latest.unwrap_or_else(|| {
            AttachmentManifest::new(
                scope.factory_version.clone(),
                scope.item.clone(),
                scope.run,
                attempt,
            )
        });

        let mut materialized_in_worktree = false;
        if let Some(wt_dir) = worktree_dir.as_ref().filter(|d| d.is_dir()) {
            match store.materialize_into_worktree(&manifest, wt_dir) {
                Ok(_) => materialized_in_worktree = true,
                Err(err) => ingest_issues.push(PromptViolation {
                    reason: "worktree_materialize_failed".to_string(),
                    reference: wt_dir.display().to_string(),
                    detail: err.to_string(),
                }),
            }
        }

        // Pre-agent worktree containment: a pre-existing foreign attachment
        // directory or symlink in the worktree is already a violation before
        // the agent prompt is built.
        let pre = worktree_dir
            .as_deref()
            .map(|wt_dir| store.audit_worktree(wt_dir, &scope, &manifest))
            .unwrap_or_default();
        for v in pre {
            ingest_issues.push(PromptViolation {
                reason: v.reason,
                reference: v.path.to_string_lossy().into_owned(),
                detail: v.detail,
            });
        }

        Self {
            policy,
            scope,
            manifest,
            grants,
            grant_manifests,
            store,
            materialized_in_worktree,
            ingest_issues,
        }
    }

    /// The explicit per-message attachment block injected into the prompt.
    pub fn section(&self) -> String {
        let section = prompt_section(&self.manifest, |entry| {
            if self.materialized_in_worktree {
                entry.rel_path.clone()
            } else {
                self.store
                    .run_dir(&self.manifest.item, self.manifest.run)
                    .join(&entry.message_id)
                    .join("content")
                    .to_string_lossy()
                    .into_owned()
            }
        });
        let mut out = section;
        if self.policy.allow_shared && !self.grant_manifests.is_empty() {
            let mut header = false;
            for (grant, gm) in &self.grant_manifests {
                if let Some(entry) = gm.entry(&grant.message_id) {
                    if !header {
                        out.push_str("\nExplicit cross-run grant attachments (exact grant-pinned files only):\n");
                        header = true;
                    }
                    let path = self
                        .store
                        .run_dir(&gm.item, gm.run)
                        .join(&entry.message_id)
                        .join("content");
                    out.push_str(&format!(
                        "\n- `attachment://{id}` -> `{path}` (sha256 `{sha}`, {bytes} bytes; source: {src}; explicit grant from run {grun})",
                        id = entry.message_id,
                        path = path.display(),
                        sha = entry.sha256,
                        bytes = entry.bytes,
                        src = entry.source,
                        grun = gm.run,
                    ));
                }
            }
        }
        if self.manifest.entries.is_empty() && self.grant_manifests.is_empty() {
            return String::new();
        }
        out
    }

    /// Audit a fully assembled prompt: ingest issues plus prompt scope audit.
    pub fn prompt_violations(&self, prompt: &str) -> Vec<PromptViolation> {
        let mut out = self.ingest_issues.clone();
        for v in spiral_core::attachment::audit_prompt(
            prompt,
            &self.scope,
            &self.manifest,
            &self.policy,
            &self.grant_manifests,
        ) {
            if !out
                .iter()
                .any(|o| o.reason == v.reason && o.reference == v.reference)
            {
                out.push(v);
            }
        }
        out
    }

    /// Post-agent worktree attachment audit.
    pub fn audit_worktree(&self, worktree_root: &Path) -> Vec<WorktreeViolation> {
        self.store
            .audit_worktree(worktree_root, &self.scope, &self.manifest)
    }

    /// Remove violating entries from the worktree after a failure.
    pub fn clean_worktree(&self, worktree_root: &Path, violations: &[WorktreeViolation]) -> usize {
        self.store
            .clean_worktree_violations(worktree_root, &self.scope, violations)
    }
}
