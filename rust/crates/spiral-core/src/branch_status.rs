//! The live branch state of an agent's worktree (issue #4687): what a
//! query found at HEAD when it looked. `spiral_exec::branch_status` does the
//! looking; this module only says what can be found. A branch recorded
//! earlier is never one of these answers.

use serde_json::{json, Value};

/// One live read of a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchStatus {
    /// HEAD points at a branch.
    OnBranch(String),
    /// HEAD points at a branch that has no commit yet.
    Unborn(String),
    Detached,
    /// A rebase is under way; the branch it returns to stays reserved.
    /// `None` when Git's record of the rebase names no branch.
    RebaseInProgress(Option<String>),
    /// A bisect is under way, as [`Self::RebaseInProgress`].
    BisectInProgress(Option<String>),
    MergeInProgress,
    /// The folder is there, and it is not the top of a Git worktree.
    NotRepository,
    MissingPath,
}

impl BranchStatus {
    /// The stable code the JSON API names the state with.
    pub fn state(&self) -> &'static str {
        match self {
            Self::OnBranch(_) => "on_branch",
            Self::Unborn(_) => "unborn",
            Self::Detached => "detached",
            Self::RebaseInProgress(_) => "rebase_in_progress",
            Self::BisectInProgress(_) => "bisect_in_progress",
            Self::MergeInProgress => "merge_in_progress",
            Self::NotRepository => "not_a_repository",
            Self::MissingPath => "missing_path",
        }
    }

    /// The branch the worktree holds, on HEAD or reserved by a rebase or
    /// bisect; `None` whenever that is not certain.
    pub fn branch(&self) -> Option<&str> {
        match self {
            Self::OnBranch(name) | Self::Unborn(name) => Some(name),
            Self::RebaseInProgress(name) | Self::BisectInProgress(name) => name.as_deref(),
            _ => None,
        }
    }

    /// The ownership badge a view paints beside the branch.
    pub fn ownership(&self) -> &'static str {
        match (self, self.branch()) {
            (_, None) => "unknown",
            (Self::OnBranch(_) | Self::Unborn(_), _) => "owned",
            _ => "reserved",
        }
    }

    /// Why HEAD is on no branch; `None` when it is on one.
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::OnBranch(_) | Self::Unborn(_) => None,
            Self::Detached => Some("detached HEAD"),
            Self::RebaseInProgress(_) => Some("rebase in progress"),
            Self::BisectInProgress(_) => Some("bisect in progress"),
            Self::MergeInProgress => Some("merge in progress"),
            Self::NotRepository => Some("not a Git worktree"),
            Self::MissingPath => Some("worktree missing"),
        }
    }

    /// The words a view paints.
    pub fn label(&self) -> String {
        let reason = self.reason().unwrap_or_default();
        match (self, self.branch()) {
            (Self::Unborn(name), _) => format!("{name} (no commits yet)"),
            (Self::OnBranch(name), _) => name.clone(),
            (_, Some(name)) => format!("{name} ({reason})"),
            (_, None) => format!("unknown ({reason})"),
        }
    }

    /// `state`, `branch` and `reason`; each of the last two `null` when absent.
    pub fn to_json(&self) -> Value {
        json!({
            "state": self.state(),
            "branch": self.branch(),
            "reason": self.reason(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::BranchStatus;

    #[test]
    fn a_state_without_a_certain_branch_names_none_and_says_why() {
        for status in [
            BranchStatus::Detached,
            BranchStatus::RebaseInProgress(None),
            BranchStatus::BisectInProgress(None),
            BranchStatus::MergeInProgress,
            BranchStatus::NotRepository,
            BranchStatus::MissingPath,
        ] {
            assert_eq!(status.branch(), None);
            assert!(status.to_json()["branch"].is_null(), "{status:?}");
            assert!(status.label().starts_with("unknown ("), "{status:?}");
            assert_eq!(status.ownership(), "unknown", "{status:?}");
        }
        let held = BranchStatus::BisectInProgress(Some("fix".into()));
        assert_eq!(held.label(), "fix (bisect in progress)");
        assert_eq!(held.ownership(), "reserved");
        assert_eq!(BranchStatus::OnBranch("fix".into()).ownership(), "owned");
        assert_eq!(BranchStatus::OnBranch("fix".into()).label(), "fix");
        assert_eq!(BranchStatus::Unborn("fix".into()).branch(), Some("fix"));
    }
}
