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
use std::hash::{Hash, Hasher};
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
/// `confirm_token` is the explicit confirmation for a dirty or unknown
/// inspection (issue #3546): only a token matching a fresh inspection of
/// the exact loss report authorizes removal; it is never a blanket bypass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteWorktreeRequest {
    pub path: PathBuf,
    pub identity: Option<CheckoutIdentity>,
    #[serde(default)]
    pub confirm_token: Option<String>,
}

impl DeleteWorktreeRequest {
    pub fn new(path: impl Into<PathBuf>, identity: Option<CheckoutIdentity>) -> Self {
        Self {
            path: path.into(),
            identity,
            confirm_token: None,
        }
    }

    /// Builds a guarded delete request from a listed row, echoing back
    /// the exact identity captured at listing time.
    pub fn from_listing(row: &WorktreeListing) -> Self {
        Self::new(row.path.clone(), row.identity.clone())
    }

    /// Builds an unguarded request (no identity; still subject to the
    /// destructive-cleanup guard).
    pub fn unguarded(path: impl Into<PathBuf>) -> Self {
        Self::new(path, None)
    }

    /// Attaches an explicit confirmation token from a prior inspection.
    pub fn with_confirm_token(mut self, token: impl Into<String>) -> Self {
        self.confirm_token = Some(token.into());
        self
    }

    /// Attaches an optional confirmation token (`None` stays unconfirmed).
    pub fn with_optional_confirm_token(mut self, token: Option<String>) -> Self {
        self.confirm_token = token;
        self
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

/// The nature of one change that removal of a worktree would destroy
/// (issue #3546). Never color alone: callers render the label alongside
/// the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeChangeKind {
    Modified,
    Staged,
    Added,
    Deleted,
    Renamed,
    Untracked,
    TypeChanged,
    Conflicted,
    SubmoduleChanges,
}

impl WorktreeChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::Staged => "staged",
            Self::Added => "added",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
            Self::Untracked => "untracked",
            Self::TypeChanged => "type_changed",
            Self::Conflicted => "conflicted",
            Self::SubmoduleChanges => "submodule_changes",
        }
    }

    /// Human-readable change nature shown next to the path.
    pub fn label(self) -> &'static str {
        match self {
            Self::Modified => "modified (unstaged)",
            Self::Staged => "staged change",
            Self::Added => "staged new file",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
            Self::Untracked => "untracked file",
            Self::TypeChanged => "type changed",
            Self::Conflicted => "merge conflict (unmerged)",
            Self::SubmoduleChanges => "submodule change (commit or contents)",
        }
    }
}

/// One affected path and the nature of its change. Paths inside a
/// submodule are relative to the inspected worktree root (submodule
/// prefix included) so the confirmation lists the exact file that would
/// be destroyed, not just the submodule's name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostChange {
    pub path: PathBuf,
    pub kind: WorktreeChangeKind,
    pub submodule: Option<PathBuf>,
}

impl LostChange {
    pub fn description(&self) -> String {
        let mut text = format!("{}: {}", self.path.display(), self.kind.label());
        if let Some(sub) = &self.submodule {
            text.push_str(&format!(" (inside submodule {})", sub.display()));
        }
        text
    }
}

/// Tri-state cleanliness result (issue #3546). `Unknown` is the default
/// so an uninitialized or partial report never defaults to clean.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectionState {
    Clean,
    Dirty,
    #[default]
    Unknown,
}

impl InspectionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Dirty => "dirty",
            Self::Unknown => "unknown",
        }
    }
}

/// Structured pre-removal inspection report (issue #3546): uncommitted,
/// staged and untracked edits in the parent and inside submodules, or an
/// explicit `Unknown` state with warnings when cleanliness could not be
/// established.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInspection {
    pub state: InspectionState,
    pub changes: Vec<LostChange>,
    /// Submodule paths (relative to the worktree root) explicitly
    /// traversed by the inspection.
    pub submodules: Vec<PathBuf>,
    /// Non-empty on `Unknown` (or partial reads that failed). Never
    /// interpreted as clean by callers.
    pub warnings: Vec<String>,
}

impl WorktreeInspection {
    pub fn is_clean(&self) -> bool {
        self.state == InspectionState::Clean
    }

    /// Deterministic token binding an explicit confirmation to this
    /// exact inspection of this exact worktree: if another edit lands
    /// before confirmation, the token changes and the confirmation is
    /// re-required.
    pub fn confirm_token(&self, worktree: &Path) -> String {
        let mut changes: Vec<_> = self
            .changes
            .iter()
            .map(|c| {
                (
                    c.path.display().to_string(),
                    c.kind.as_str(),
                    c.submodule.as_ref().map(|s| s.display().to_string()),
                )
            })
            .collect();
        changes.sort();
        changes.dedup();
        let mut warnings = self.warnings.clone();
        warnings.sort();

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        "spiral-worktree-confirmation-v1".hash(&mut hasher);
        worktree.display().to_string().hash(&mut hasher);
        self.state.as_str().hash(&mut hasher);
        changes.hash(&mut hasher);
        warnings.hash(&mut hasher);
        format!("wtc-{:016x}", hasher.finish())
    }
}

/// The confirmation payload presented when removal is blocked (issue
/// #3546). Lists every affected path and its change nature, or the
/// warning that cleanliness could not be established.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeConfirmation {
    pub worktree: PathBuf,
    pub state: InspectionState,
    pub title: String,
    pub warning: String,
    pub changes: Vec<LostChange>,
    pub submodules: Vec<PathBuf>,
    pub confirm_token: String,
}

impl WorktreeConfirmation {
    pub fn from_inspection(worktree: &Path, inspection: &WorktreeInspection) -> Self {
        let mut changes = inspection.changes.clone();
        changes
            .sort_by(|a, b| (&a.path, a.kind, &a.submodule).cmp(&(&b.path, b.kind, &b.submodule)));
        changes.dedup();
        let mut submodules = inspection.submodules.clone();
        submodules.sort();
        submodules.dedup();

        let (title, warning) = match inspection.state {
            InspectionState::Clean => (
                format!("Worktree {} is clean", worktree.display()),
                format!("Worktree {} is verifiably clean.", worktree.display()),
            ),
            InspectionState::Dirty => {
                let mut warning = format!(
                    "Removing {} will permanently delete {} changed, staged or untracked path(s). \
                     Review each affected path and change kind below; removal cannot be undone.",
                    worktree.display(),
                    changes.len()
                );
                if !inspection.warnings.is_empty() {
                    warning.push_str(&format!(" Also note: {}", inspection.warnings.join("; ")));
                }
                (
                    format!("Uncommitted work in {} will be lost", worktree.display()),
                    warning,
                )
            }
            InspectionState::Unknown => {
                let mut warning = format!(
                    "WARNING: cleanliness could not be established for {} - changes could not be \
                     checked and uncommitted edits or untracked files may be silently lost.",
                    worktree.display()
                );
                if !inspection.warnings.is_empty() {
                    warning.push_str(&format!(" Details: {}", inspection.warnings.join("; ")));
                }
                (
                    format!("Cannot verify {} is clean", worktree.display()),
                    warning,
                )
            }
        };

        Self {
            worktree: worktree.to_path_buf(),
            state: inspection.state,
            title,
            warning,
            changes,
            submodules,
            confirm_token: inspection.confirm_token(worktree),
        }
    }

    pub fn is_unknown(&self) -> bool {
        self.state == InspectionState::Unknown
    }

    /// One rendered line per affected path and change nature, shared by
    /// the command surface and the desktop confirmation dialog.
    pub fn lines(&self) -> Vec<String> {
        self.changes.iter().map(LostChange::description).collect()
    }
}

/// The single pure guard rule every worktree removal passes through
/// (issue #3546). Returns `Ok(())` when removal is approved:
/// - `Clean` proceeds silently (removal itself is forced only now, after
///   the successful clean inspection, never unforced and never as a retry);
/// - `Dirty` or `Unknown` proceed ONLY when the supplied `confirm_token`
///   matches the token of this fresh inspection (explicit confirmation of
///   exactly what will be lost, or of the unknown warning).
///
/// On refusal returns the confirmation/warning payload to present to the
/// operator. Pure: no I/O, no clock, no spawning.
pub fn guard_worktree_removal(
    worktree: &Path,
    inspection: &WorktreeInspection,
    confirm_token: Option<&str>,
) -> Result<(), Box<WorktreeConfirmation>> {
    match inspection.state {
        InspectionState::Clean => Ok(()),
        InspectionState::Dirty | InspectionState::Unknown => {
            let expected = inspection.confirm_token(worktree);
            let confirmed = match confirm_token {
                Some(token) => !token.is_empty() && token == expected,
                None => false,
            };
            if confirmed {
                Ok(())
            } else {
                Err(Box::new(WorktreeConfirmation::from_inspection(
                    worktree, inspection,
                )))
            }
        }
    }
}

/// Desktop monitoring UI lifecycle for a guarded worktree removal
/// (issue #3546). Drives the modal confirmation overlay in
/// `spiral_core::app::update` and `spiral_app::ui::paint`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WorktreeRemovalDialog {
    /// No removal in flight or awaiting confirmation.
    #[default]
    Closed,
    /// Inspecting (or removing an already-approved) worktree off the
    /// serial worker queue.
    Inspecting { path: PathBuf },
    /// Removal blocked: awaiting explicit operator confirmation over the
    /// exact loss list (dirty) or the unknown-cleanliness warning.
    Confirm(Box<WorktreeConfirmation>),
    /// Removal failed with an I/O or git error after passing the guard.
    Failed { path: PathBuf, message: String },
}

/// Worker's answer to `Effect::RemoveWorktree`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeRemovalOutcome {
    Removed,
    /// Guard re-blocked on fresh inspection (e.g. new edits landed after
    /// the confirmation preview was built). Carries fresh losses/warning.
    Blocked(Box<WorktreeConfirmation>),
    Failed(String),
}

/// Error returned by a single guarded worktree delete.
#[derive(Debug)]
pub enum DeleteWorktreeError {
    Stale(StaleTargetError),
    /// Blocked by the destructive-cleanup guard (dirty or unknown
    /// cleanliness, without a matching confirmation token). Carries the
    /// exact paths/change kinds or the unknown warning to show.
    Blocked(Box<WorktreeConfirmation>),
    Io {
        path: PathBuf,
        message: String,
    },
}

impl DeleteWorktreeError {
    /// The confirmation/warning payload when blocked by the cleanup guard.
    pub fn confirmation(&self) -> Option<&WorktreeConfirmation> {
        match self {
            Self::Blocked(conf) => Some(conf.as_ref()),
            _ => None,
        }
    }
}

impl fmt::Display for DeleteWorktreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stale(stale) => write!(f, "{stale}"),
            Self::Blocked(conf) => {
                write!(
                    f,
                    "refusing to remove worktree {}: {}",
                    conf.worktree.display(),
                    conf.warning
                )?;
                for line in conf.lines() {
                    write!(f, "; {line}")?;
                }
                Ok(())
            }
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
    /// Refused by the destructive-cleanup guard: uncommitted, staged,
    /// untracked or submodule edits exist and no matching confirmation
    /// token was supplied (issue #3546). Carries what would be lost.
    RefusedDirty(Box<WorktreeConfirmation>),
    /// Refused by the destructive-cleanup guard because cleanliness could
    /// not be established and no matching confirmation token was supplied
    /// (issue #3546). Carries the warning; never treated as clean.
    RefusedUnknown(Box<WorktreeConfirmation>),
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

    fn dirty_report() -> WorktreeInspection {
        WorktreeInspection {
            state: InspectionState::Dirty,
            changes: vec![
                LostChange {
                    path: PathBuf::from("src/main.rs"),
                    kind: WorktreeChangeKind::Modified,
                    submodule: None,
                },
                LostChange {
                    path: PathBuf::from("vendor/sub/notes.txt"),
                    kind: WorktreeChangeKind::Untracked,
                    submodule: Some(PathBuf::from("vendor/sub")),
                },
            ],
            submodules: vec![PathBuf::from("vendor/sub")],
            warnings: Vec::new(),
        }
    }

    #[test]
    fn clean_inspection_proceeds_without_a_token() {
        let inspection = WorktreeInspection {
            state: InspectionState::Clean,
            ..WorktreeInspection::default()
        };
        assert!(guard_worktree_removal(Path::new("/wt"), &inspection, None).is_ok());
        assert!(inspection.is_clean());
    }

    #[test]
    fn dirty_inspection_blocks_until_matching_token_confirms_loss() {
        let wt = Path::new("/wt");
        let inspection = dirty_report();
        let payload = guard_worktree_removal(wt, &inspection, None)
            .expect_err("dirty worktree must block without confirmation");
        assert!(!payload.is_unknown());
        assert_eq!(payload.changes.len(), 2);
        assert_eq!(payload.lines().len(), 2);
        let rendered = payload.lines().join("\n");
        assert!(rendered.contains("src/main.rs"), "{rendered}");
        assert!(rendered.contains("modified (unstaged)"), "{rendered}");
        assert!(rendered.contains("vendor/sub/notes.txt"), "{rendered}");
        assert!(
            rendered.contains("inside submodule vendor/sub"),
            "{rendered}"
        );

        assert!(guard_worktree_removal(wt, &inspection, Some("wrong-token")).is_err());
        assert!(guard_worktree_removal(wt, &inspection, Some("")).is_err());
        assert!(guard_worktree_removal(wt, &inspection, Some(&payload.confirm_token)).is_ok());
    }

    #[test]
    fn confirmation_token_changes_when_loss_set_changes() {
        let mut later = dirty_report();
        later.changes.push(LostChange {
            path: PathBuf::from("extra.txt"),
            kind: WorktreeChangeKind::Untracked,
            submodule: None,
        });
        assert_ne!(
            dirty_report().confirm_token(Path::new("/wt")),
            later.confirm_token(Path::new("/wt"))
        );
        let stale_token = dirty_report().confirm_token(Path::new("/wt"));
        assert!(guard_worktree_removal(Path::new("/wt"), &later, Some(&stale_token)).is_err());
    }

    #[test]
    fn unknown_inspection_blocks_with_warning_never_clean() {
        let wt = Path::new("/wt");
        let inspection = WorktreeInspection {
            state: InspectionState::Unknown,
            warnings: vec!["git status failed: corrupt index".into()],
            ..WorktreeInspection::default()
        };
        assert!(!inspection.is_clean());
        let payload = guard_worktree_removal(wt, &inspection, None)
            .expect_err("unknown inspection must never silently proceed");
        assert!(payload.is_unknown());
        assert!(payload
            .warning
            .contains("cleanliness could not be established"));
        assert!(payload.warning.contains("git status failed: corrupt index"));
        assert!(guard_worktree_removal(wt, &inspection, Some("nope")).is_err());
        assert!(guard_worktree_removal(wt, &inspection, Some(&payload.confirm_token)).is_ok());
    }
}
