//! spiral_core::worktree_guard — checkout identity and guarded worktree
//! removal types (issue #7001).
//!
//! Worktree deletion is addressed by path, but between listing and delete
//! the directory at that path can be removed and recreated as a different
//! checkout. These types carry a checkout identity captured at listing
//! time and the pure rules that decide whether a removal may proceed.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). Reading identities and removing directories happens in
//! `spiral-exec::worktree_guard`.

use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

/// Identity of one checkout instance at a path, captured when the
/// worktree is listed and echoed back on delete requests (issue #7001).
///
/// Derived only from git checkout metadata content — the canonical git
/// directory of the worktree, its `HEAD` and the resolved commit — never
/// from directory inode or creation/modification timestamps (which suffer
/// inode reuse, coarse timestamp resolution and metadata rewrites).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CheckoutIdentity {
    /// Canonical git directory of this worktree (the per-worktree admin
    /// directory under `<common>/.git/worktrees/<id>` for a linked
    /// worktree, or `<checkout>/.git` for a standalone checkout).
    pub git_dir: PathBuf,
    /// Raw `HEAD` content: `ref: refs/heads/<name>` or a commit id.
    pub head: String,
    /// Resolved commit object id, when it could be read from refs.
    pub commit: Option<String>,
}

impl CheckoutIdentity {
    /// The branch short name when `HEAD` is on a local branch.
    pub fn branch_name(&self) -> Option<&str> {
        self.head.strip_prefix("ref: refs/heads/")
    }

    /// Short, human-readable description for error messages.
    pub fn describe(&self) -> String {
        let head = self.branch_name().unwrap_or(&self.head);
        match &self.commit {
            Some(commit) => {
                let short: String = commit.chars().take(12).collect();
                format!("{head}@{short}")
            }
            None => head.to_string(),
        }
    }
}

/// Refusal raised when two identities were read and they differ: the
/// checkout at `path` is not the one the caller observed when listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleTargetError {
    pub path: PathBuf,
    pub expected: Box<CheckoutIdentity>,
    pub current: Box<CheckoutIdentity>,
}

impl fmt::Display for StaleTargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "refusing to remove worktree {}: stale checkout identity (listed as {}, now {}); \
             the checkout at this path was replaced since it was listed",
            self.path.display(),
            self.expected.describe(),
            self.current.describe()
        )
    }
}

impl std::error::Error for StaleTargetError {}

/// The comparison rule (issue #7001, handoff step 4): refuse ONLY when
/// both identities were read and differ. A caller with no supplied
/// identity (older client) or a checkout whose current identity could
/// not be read (dead share, non-git directory, timeout) proceeds.
pub fn check_checkout_identity(
    path: &Path,
    expected: Option<&CheckoutIdentity>,
    current: Option<CheckoutIdentity>,
) -> Result<(), StaleTargetError> {
    match (expected, current) {
        (Some(expected), Some(current)) if expected != &current => Err(StaleTargetError {
            path: path.to_path_buf(),
            expected: Box::new(expected.clone()),
            current: Box::new(current),
        }),
        _ => Ok(()),
    }
}

/// One worktree row captured by listing: path plus the checkout identity
/// read at listing time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeListing {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub identity: Option<CheckoutIdentity>,
}

/// A single delete request: path plus the identity the caller observed.
/// `identity: None` is an unguarded request from an older caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteWorktreeRequest {
    pub path: PathBuf,
    pub identity: Option<CheckoutIdentity>,
}

impl DeleteWorktreeRequest {
    pub fn new(path: impl Into<PathBuf>, identity: Option<CheckoutIdentity>) -> Self {
        Self {
            path: path.into(),
            identity,
        }
    }

    /// Builds a guarded delete request from a listed row, echoing back
    /// the exact identity captured at listing time.
    pub fn from_listing(row: &WorktreeListing) -> Self {
        Self::new(row.path.clone(), row.identity.clone())
    }

    /// Builds an unguarded request (no identity; still deletes).
    pub fn unguarded(path: impl Into<PathBuf>) -> Self {
        Self::new(path, None)
    }
}

impl From<&WorktreeListing> for DeleteWorktreeRequest {
    fn from(row: &WorktreeListing) -> Self {
        Self::from_listing(row)
    }
}

/// One entry in a multi-worktree cleanup plan. Every worktree carries its
/// own identity (or `None` for unguarded callers), rechecked immediately
/// before that entry's own removal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreePlanEntry {
    pub path: PathBuf,
    pub identity: Option<CheckoutIdentity>,
    /// Optional explicit parent entry path. Directory containment by
    /// path prefix is also recognized even when this is `None`.
    pub parent: Option<PathBuf>,
}

impl WorktreePlanEntry {
    pub fn new(path: impl Into<PathBuf>, identity: Option<CheckoutIdentity>) -> Self {
        Self {
            path: path.into(),
            identity,
            parent: None,
        }
    }

    pub fn from_listing(row: &WorktreeListing) -> Self {
        Self::new(row.path.clone(), row.identity.clone())
    }

    pub fn with_parent(mut self, parent: impl Into<PathBuf>) -> Self {
        self.parent = Some(parent.into());
        self
    }
}

/// Error returned by a single guarded worktree delete.
#[derive(Debug)]
pub enum DeleteWorktreeError {
    Stale(StaleTargetError),
    Io { path: PathBuf, message: String },
}

impl fmt::Display for DeleteWorktreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stale(stale) => write!(f, "{stale}"),
            Self::Io { path, message } => {
                write!(f, "failed to remove worktree {}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for DeleteWorktreeError {}

impl From<StaleTargetError> for DeleteWorktreeError {
    fn from(value: StaleTargetError) -> Self {
        Self::Stale(value)
    }
}

/// Outcome of one plan entry. A cleanup view renders these and relies on
/// the executor never removing an entry whose status is not `Removed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorktreeRemovalStatus {
    Removed,
    /// Refused because the identity read right before removal differed
    /// from the one supplied in the plan.
    RefusedStale(StaleTargetError),
    /// A parent directory in the plan, kept because at least one child in
    /// the plan was refused (or otherwise not removed): removing the
    /// parent directory would destroy the child anyway.
    BlockedByChild {
        unremoved_children: Vec<PathBuf>,
    },
    /// Not attempted because an earlier entry in the plan was refused
    /// with a stale checkout identity (stop at the first mismatch).
    SkippedAfterMismatch,
    /// Removal was attempted and failed with an I/O error.
    Failed(String),
}

impl WorktreeRemovalStatus {
    pub fn is_removed(&self) -> bool {
        matches!(self, Self::Removed)
    }
}

/// One entry's path and final disposition in a plan run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreePlanEntryReport {
    pub path: PathBuf,
    pub status: WorktreeRemovalStatus,
}

/// Full result of executing a cleanup plan, one report per plan entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreePlanReport {
    pub entries: Vec<WorktreePlanEntryReport>,
}

impl WorktreePlanReport {
    pub fn status_for(&self, path: &Path) -> Option<&WorktreeRemovalStatus> {
        self.entries
            .iter()
            .find(|entry| entry.path == path)
            .map(|entry| &entry.status)
    }

    pub fn all_removed(&self) -> bool {
        self.entries.iter().all(|e| e.status.is_removed())
    }
}

/// A multi-worktree removal plan (e.g. from the cleanup view).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeCleanupPlan {
    pub entries: Vec<WorktreePlanEntry>,
}

impl WorktreeCleanupPlan {
    pub fn new(entries: Vec<WorktreePlanEntry>) -> Self {
        Self { entries }
    }

    /// Whether `parent` entry contains `child` in this plan: explicit
    /// `parent` link or strict path-component ancestry.
    pub fn is_container_of(parent: &WorktreePlanEntry, child: &WorktreePlanEntry) -> bool {
        if parent.path == child.path {
            return false;
        }
        if child.parent.as_ref() == Some(&parent.path) {
            return true;
        }
        child.path.starts_with(&parent.path)
    }

    pub fn has_children(&self, index: usize) -> bool {
        let Some(parent) = self.entries.get(index) else {
            return false;
        };
        self.entries
            .iter()
            .any(|other| Self::is_container_of(parent, other))
    }

    /// Children of `index` in the plan (explicit link or strict ancestor).
    pub fn children_of(&self, index: usize) -> Vec<usize> {
        let Some(parent) = self.entries.get(index) else {
            return Vec::new();
        };
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, other)| Self::is_container_of(parent, other))
            .map(|(i, _)| i)
            .collect()
    }

    /// Execution order: every child entry precedes any container parent
    /// entry so children are removed (or refused) before a parent could
    /// ever be attempted, independent of the caller's entry order.
    pub fn execution_order(&self) -> Vec<usize> {
        let n = self.entries.len();
        // A parent entry depends on all of its children running first.
        let mut remaining_children = vec![0usize; n];
        let mut unlocks: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (parent, deps) in remaining_children.iter_mut().enumerate() {
            for child in self.children_of(parent) {
                *deps += 1;
                unlocks[child].push(parent);
            }
        }
        let mut ready: BinaryHeap<Reverse<usize>> = (0..n)
            .filter(|i| remaining_children[*i] == 0)
            .map(Reverse)
            .collect();
        let mut order = Vec::with_capacity(n);
        let mut done = vec![false; n];
        while let Some(Reverse(next)) = ready.pop() {
            if done[next] {
                continue;
            }
            done[next] = true;
            order.push(next);
            for &parent in &unlocks[next] {
                remaining_children[parent] -= 1;
                if remaining_children[parent] == 0 {
                    ready.push(Reverse(parent));
                }
            }
        }
        for (i, is_done) in done.into_iter().enumerate() {
            if !is_done {
                order.push(i);
            }
        }
        order
    }
}

/// Pure helper: set of entry indices that have children in the plan.
pub fn container_indices(plan: &WorktreeCleanupPlan) -> HashSet<usize> {
    (0..plan.entries.len())
        .filter(|i| plan.has_children(*i))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(branch: &str, commit: &str) -> CheckoutIdentity {
        CheckoutIdentity {
            git_dir: PathBuf::from(format!("/repo/.git/worktrees/{branch}")),
            head: format!("ref: refs/heads/{branch}"),
            commit: Some(commit.into()),
        }
    }

    #[test]
    fn comparison_rule_only_refuses_when_both_read_and_differ() {
        let a = id("a", "111");
        let b = id("b", "222");
        let p = Path::new("/wt/a");
        assert!(check_checkout_identity(p, Some(&a), Some(a.clone())).is_ok());
        assert!(check_checkout_identity(p, None, Some(b.clone())).is_ok());
        assert!(check_checkout_identity(p, Some(&a), None).is_ok());
        assert!(check_checkout_identity(p, None, None).is_ok());
        let err = check_checkout_identity(p, Some(&a), Some(b)).expect_err("must refuse mismatch");
        assert!(err.to_string().contains("stale checkout identity"));
        assert!(err.to_string().contains("/wt/a"));
    }

    #[test]
    fn path_component_ancestry_respects_sibling_prefixes() {
        let parent = WorktreePlanEntry::new("/wt/foo", None);
        let sibling = WorktreePlanEntry::new("/wt/foobar", None);
        let child = WorktreePlanEntry::new("/wt/foo/nested", None);
        assert!(!WorktreeCleanupPlan::is_container_of(&parent, &sibling));
        assert!(WorktreeCleanupPlan::is_container_of(&parent, &child));
    }

    #[test]
    fn execution_order_puts_children_before_parents_for_any_input_order() {
        let plan = WorktreeCleanupPlan::new(vec![
            WorktreePlanEntry::new("/wt", None),
            WorktreePlanEntry::new("/wt/a", None),
            WorktreePlanEntry::new("/wt/a/deep", None),
            WorktreePlanEntry::new("/wt/b", None),
        ]);
        let order = plan.execution_order();
        let pos = |target: &str| {
            order
                .iter()
                .position(|i| plan.entries[*i].path == Path::new(target))
                .unwrap()
        };
        assert!(pos("/wt/a/deep") < pos("/wt/a"));
        assert!(pos("/wt/a") < pos("/wt"));
        assert!(pos("/wt/b") < pos("/wt"));
        assert_eq!(order.len(), 4);
    }
}
