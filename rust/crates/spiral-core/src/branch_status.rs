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
    RebaseInProgress,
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
            Self::RebaseInProgress => "rebase_in_progress",
            Self::MergeInProgress => "merge_in_progress",
            Self::NotRepository => "not_a_repository",
            Self::MissingPath => "missing_path",
        }
    }

    /// The branch HEAD is on; `None` whenever that is not certain.
    pub fn branch(&self) -> Option<&str> {
        match self {
            Self::OnBranch(name) | Self::Unborn(name) => Some(name),
            _ => None,
        }
    }

    /// Why there is no branch; `None` when there is one.
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::OnBranch(_) | Self::Unborn(_) => None,
            Self::Detached => Some("detached HEAD"),
            Self::RebaseInProgress => Some("rebase in progress"),
            Self::MergeInProgress => Some("merge in progress"),
            Self::NotRepository => Some("not a Git worktree"),
            Self::MissingPath => Some("worktree missing"),
        }
    }

    /// The words a view paints.
    pub fn label(&self) -> String {
        match self {
            Self::OnBranch(name) => name.clone(),
            Self::Unborn(name) => format!("{name} (no commits yet)"),
            _ => format!("unknown ({})", self.reason().unwrap_or_default()),
        }
    }

    /// `state`, `branch` and `reason`, the last two `null` when absent.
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
            BranchStatus::RebaseInProgress,
            BranchStatus::MergeInProgress,
            BranchStatus::NotRepository,
            BranchStatus::MissingPath,
        ] {
            assert_eq!(status.branch(), None);
            assert!(status.to_json()["branch"].is_null(), "{status:?}");
            assert!(status.label().starts_with("unknown ("), "{status:?}");
        }
        assert_eq!(BranchStatus::OnBranch("fix".into()).label(), "fix");
        assert_eq!(BranchStatus::Unborn("fix".into()).branch(), Some("fix"));
    }
}
