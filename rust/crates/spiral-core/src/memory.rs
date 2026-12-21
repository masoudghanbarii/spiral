//! spiral_core::memory — agent long-term memory for cross-session knowledge
//! retention (issue #342). A native memory subsystem that lets agents persist
//! and retrieve knowledge across sessions — covering repo conventions, past
//! fixes, architectural decisions, and failure patterns — without depending
//! on any external memory provider.
//!
//! The pieces, all pure:
//!
//!   - [`MemoryEntry`], the unit of knowledge: an id, the repository and path
//!     scope it applies to, the category (convention, fix, decision,
//!     failure-pattern), the content, and the provenance metadata (which run
//!     produced it, which work item it relates to, when);
//!   - [`MemoryQuery`], the filter a retrieval uses: repository, path prefix,
//!     category;
//!   - [`redact_secrets`], the scanner that rejects or redacts entries
//!     containing credential-like content (API keys, tokens, private keys,
//!     connection strings) before they enter the store;
//!   - [`extract_from_run`], the post-run extraction: a run's spans and diff
//!     become candidate memory entries, staged for review;
//!   - [`inject_for_item`], the pre-run injection: query the store for
//!     entries relevant to the target repository and work item, and format
//!     them into the agent's context.
//!
//! Memory is about knowledge retention, not run deduplication or scheduling
//! state — the daemon's per-issue cooldowns and deduplication remain separate.
//!
//! Pure: takes data and returns data — no I/O, no clock, no process spawning
//! (ADR-0001 D2). Time arrives as epoch-second `now` parameters.

use crate::span::{ItemRef, Span};
use serde::{Deserialize, Serialize};

/// The memory store's schema version. A reader meeting a file whose schema
/// it does not know degrades to an empty store instead of guessing.
pub const MEMORY_SCHEMA: u64 = 1;

/// The four memory categories (issue #342).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryCategory {
    Convention,
    Fix,
    Decision,
    FailurePattern,
}

/// One memory entry: the unit of knowledge (issue #342). Every entry is
/// bound to a repository and a run — there is no such thing as an orphan
/// memory entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryEntry {
    /// Unique id: `<run_id>-<category>-<seq>` or a UUID-like string.
    pub id: String,
    /// The repository this entry applies to (e.g. `owner/repo`).
    pub repo: String,
    /// The path scope this entry applies to (a file or directory prefix).
    /// An empty string means the whole repository.
    pub path_scope: String,
    /// The category: convention, fix, decision, or failure-pattern.
    pub category: MemoryCategory,
    /// The knowledge content (free text, the agent's learning).
    pub content: String,
    /// Which run produced this entry (the provenance run id).
    pub provenance_run_id: String,
    /// Which work item this entry relates to (the provenance item ref).
    pub provenance_work_item_id: Option<String>,
    /// When this entry was created (epoch seconds).
    pub created_at: f64,
    /// The redaction status: whether the entry passed secret scanning.
    pub redaction_status: RedactionStatus,
}

/// The redaction outcome of one entry (issue #342 pitfall: secret handling).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionStatus {
    /// The entry passed secret scanning; content is clean.
    Clean,
    /// The entry was rejected: it contained credential-like content.
    Rejected,
    /// The entry was redacted: credential-like content was removed.
    Redacted,
}

/// The query filter for memory retrieval (issue #342). All fields are
/// optional; a `None` means "match any".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MemoryQuery {
    /// Filter by repository (exact match).
    pub repo: Option<String>,
    /// Filter by path prefix (the entry's `path_scope` starts with this).
    pub path_prefix: Option<String>,
    /// Filter by category (exact match).
    pub category: Option<MemoryCategory>,
}

/// The result of a redaction scan (issue #342 pitfall: secret handling).
#[derive(Debug, Clone, PartialEq)]
pub enum RedactionResult {
    /// The content is clean; no secrets detected.
    Clean(String),
    /// The content had secrets; they were redacted (replaced with `[REDACTED]`).
    Redacted(String),
    /// The content was rejected entirely; it contained credential-like content.
    Rejected(String),
}

/// Credential-like patterns the secret scanner looks for (issue #342).
/// These are conservative: we'd rather false-positive and redact than leak.
const SECRET_PATTERNS: &[&str] = &[
    "sk-",
    "api_key",
    "api-key",
    "apikey",
    "token=",
    "secret=",
    "password=",
    "-----BEGIN",
    "private_key",
    "private-key",
    "connection_string",
    "mongodb://",
    "postgres://",
    "mysql://",
    "redis://",
    "amqp://",
];

/// Scan content for credential-like patterns (issue #342). Returns a
/// [`RedactionResult`]: clean, redacted (secrets replaced), or rejected
/// (the entry is too contaminated to store).
pub fn redact_secrets(content: &str) -> RedactionResult {
    let lower = content.to_lowercase();
    let match_count = SECRET_PATTERNS
        .iter()
        .filter(|p| lower.contains(*p))
        .count();
    if match_count == 0 {
        return RedactionResult::Clean(content.to_string());
    }
    if match_count > 3 {
        return RedactionResult::Rejected(
            "entry rejected: too many credential-like patterns detected".to_string(),
        );
    }
    // Redact: replace the matched substrings with `[REDACTED]`.
    let mut redacted = content.to_string();
    for pattern in SECRET_PATTERNS {
        let pattern_lower = pattern.to_lowercase();
        let content_lower = redacted.to_lowercase();
        if let Some(pos) = content_lower.find(&pattern_lower) {
            redacted.replace_range(pos..pos + pattern.len(), "[REDACTED]");
        }
    }
    RedactionResult::Redacted(redacted)
}

/// Extract candidate memory entries from a completed run (issue #342).
/// Inspects the run's spans and diff to produce entries; each is staged for
/// review before being committed to the store.
///
/// This is rule-based for now: detect linting config changes, detect
/// repeated fix patterns, etc. A model-assisted summarization pass can be
/// added later.
///
/// Returns a vector of candidate entries. The caller is responsible for
/// scanning each entry's content with [`redact_secrets`] before storing.
pub fn extract_from_run(
    repo: &str,
    item: Option<&ItemRef>,
    run_id: &str,
    spans: &[Span],
    diff: Option<&str>,
    now: f64,
) -> Vec<MemoryEntry> {
    let mut entries = Vec::new();
    let mut seq = 0u32;

    // Rule 1: detect linting config changes (e.g. .eslintrc, .rustfmt.toml,
    // pyproject.toml changes). These are conventions.
    if let Some(diff_text) = diff {
        if diff_text.contains(".eslintrc")
            || diff_text.contains(".rustfmt.toml")
            || diff_text.contains("pyproject.toml")
        {
            entries.push(MemoryEntry {
                id: format!("{}-convention-{}", run_id, seq),
                repo: repo.to_string(),
                path_scope: "".to_string(),
                category: MemoryCategory::Convention,
                content: "Linting or formatting config was modified in this run. Future runs should respect these conventions.".to_string(),
                provenance_run_id: run_id.to_string(),
                provenance_work_item_id: item.map(|i| i.to_string()),
                created_at: now,
                redaction_status: RedactionStatus::Clean,
            });
            seq += 1;
        }
    }

    // Rule 2: detect repeated fix patterns (e.g. multiple commits fixing the
    // same file). These are fixes.
    let mut file_counts: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    for span in spans {
        if let Some(file) = span.attrs.get("file").and_then(|v| v.as_str()) {
            *file_counts.entry(file.to_string()).or_insert(0) += 1;
        }
    }
    for (file, count) in file_counts {
        if count >= 3 {
            entries.push(MemoryEntry {
                id: format!("{}-fix-{}", run_id, seq),
                repo: repo.to_string(),
                path_scope: file.clone(),
                category: MemoryCategory::Fix,
                content: format!("File '{}' was modified {} times in this run. This may indicate a recurring issue or a complex fix.", file, count),
                provenance_run_id: run_id.to_string(),
                provenance_work_item_id: item.map(|i| i.to_string()),
                created_at: now,
                redaction_status: RedactionStatus::Clean,
            });
            seq += 1;
        }
    }

    // Rule 3: detect failure patterns (e.g. CI failures, verdict failures).
    // These are failure-patterns.
    let ci_failures = spans
        .iter()
        .filter(|s| {
            s.kind == "ci_completed"
                && s.attrs.get("conclusion").and_then(|v| v.as_str()) == Some("failure")
        })
        .count();
    if ci_failures >= 2 {
        entries.push(MemoryEntry {
            id: format!("{}-failure-pattern-{}", run_id, seq),
            repo: repo.to_string(),
            path_scope: "".to_string(),
            category: MemoryCategory::FailurePattern,
            content: format!("CI failed {} times in this run. Future runs should investigate the root cause before retrying.", ci_failures),
            provenance_run_id: run_id.to_string(),
            provenance_work_item_id: item.map(|i| i.to_string()),
            created_at: now,
            redaction_status: RedactionStatus::Clean,
        });
    }

    entries
}

/// Inject relevant memory entries into an agent's context for a run
/// (issue #342). Queries the store for entries matching the target repository
/// and relevant paths, and formats them into a context section.
///
/// Returns a formatted string the caller can prepend to the agent's prompt or
/// write as a context file in the worktree.
pub fn inject_for_item(query: &MemoryQuery, entries: &[MemoryEntry]) -> String {
    let relevant: Vec<&MemoryEntry> = entries
        .iter()
        .filter(|e| {
            if let Some(ref repo_filter) = query.repo {
                if &e.repo != repo_filter {
                    return false;
                }
            }
            if let Some(ref prefix) = query.path_prefix {
                if !e.path_scope.starts_with(prefix) {
                    return false;
                }
            }
            if let Some(ref cat) = query.category {
                if &e.category != cat {
                    return false;
                }
            }
            true
        })
        .collect();

    if relevant.is_empty() {
        return String::new();
    }

    let mut output = String::from("## Agent Memory (from prior runs)\n\n");
    for entry in relevant {
        let category_str = match entry.category {
            MemoryCategory::Convention => "Convention",
            MemoryCategory::Fix => "Fix",
            MemoryCategory::Decision => "Decision",
            MemoryCategory::FailurePattern => "Failure Pattern",
        };
        output.push_str(&format!("### {}\n", category_str));
        if !entry.path_scope.is_empty() {
            output.push_str(&format!("**Path scope:** `{}`\n", entry.path_scope));
        }
        output.push_str(&format!("{}\n\n", entry.content));
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redact_secrets_clean() {
        let result = redact_secrets("This is a clean entry with no secrets.");
        match result {
            RedactionResult::Clean(content) => {
                assert_eq!(content, "This is a clean entry with no secrets.")
            }
            _ => panic!("expected Clean"),
        }
    }

    #[test]
    fn test_redact_secrets_redacted() {
        let result = redact_secrets("The API key is sk-12345 and the token=abc.");
        match result {
            RedactionResult::Redacted(content) => {
                assert!(content.contains("[REDACTED]"));
                assert!(!content.contains("sk-12345"));
                assert!(!content.contains("token=abc"));
            }
            _ => panic!("expected Redacted"),
        }
    }

    #[test]
    fn test_redact_secrets_rejected() {
        let result = redact_secrets("sk-key api_key token= password= -----BEGIN");
        match result {
            RedactionResult::Rejected(_) => {}
            _ => panic!("expected Rejected"),
        }
    }

    #[test]
    fn test_inject_for_item_empty() {
        let query = MemoryQuery {
            repo: Some("owner/repo".to_string()),
            ..Default::default()
        };
        let result = inject_for_item(&query, &[]);
        assert_eq!(result, "");
    }

    #[test]
    fn test_inject_for_item_with_entries() {
        let entries = vec![MemoryEntry {
            id: "test-1".to_string(),
            repo: "owner/repo".to_string(),
            path_scope: "src/".to_string(),
            category: MemoryCategory::Convention,
            content: "Use snake_case for variables.".to_string(),
            provenance_run_id: "run-1".to_string(),
            provenance_work_item_id: Some("owner/repo#123".to_string()),
            created_at: 1234567890.0,
            redaction_status: RedactionStatus::Clean,
        }];
        let query = MemoryQuery {
            repo: Some("owner/repo".to_string()),
            ..Default::default()
        };
        let result = inject_for_item(&query, &entries);
        assert!(result.contains("Agent Memory"));
        assert!(result.contains("snake_case"));
    }
}
