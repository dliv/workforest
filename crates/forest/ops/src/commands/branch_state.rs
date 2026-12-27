//! Reading a worktree's branch state from git. The types and their pure functions are in
//! `git_forest_core::plan::branch_state`.

use std::path::{Path, PathBuf};

use crate::git::{read_head, worktree_root, Head};

pub use git_forest_core::plan::branch_state::{ActualBranchState, WorktreeBranchState};

/// Reads the branch state of the worktree at `worktree`, expected on `expected_branch`.
pub fn read_branch_state(worktree: &Path, expected_branch: &str) -> WorktreeBranchState {
    let actual = if path_exists_or_symlink(worktree) {
        read_actual_branch(worktree)
    } else {
        ActualBranchState::MissingWorktree
    };
    WorktreeBranchState::new(expected_branch.to_string(), actual)
}

pub(crate) fn path_exists_or_symlink(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn read_actual_branch(worktree: &Path) -> ActualBranchState {
    if let Err(branch_lookup_error) = verify_worktree_root(worktree) {
        return ActualBranchState::Unknown {
            branch_lookup_error,
        };
    }

    match read_head(worktree) {
        Ok(Head::Symbolic(actual_branch)) => ActualBranchState::Branch { actual_branch },
        Ok(Head::Detached(actual_detached_head)) => ActualBranchState::Detached {
            actual_detached_head,
        },
        Err(e) => ActualBranchState::Unknown {
            branch_lookup_error: e.to_string(),
        },
    }
}

fn verify_worktree_root(worktree: &Path) -> Result<(), String> {
    let top_level = worktree_root(worktree).map_err(|e| e.to_string())?;
    let canonical_top_level = canonicalize_for_compare(&top_level)?;
    let canonical_worktree = canonicalize_for_compare(worktree)?;

    if canonical_top_level != canonical_worktree {
        return Err(format!(
            "not a git worktree root: {} belongs to {}",
            worktree.display(),
            top_level.display()
        ));
    }

    Ok(())
}

fn canonicalize_for_compare(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize()
        .map_err(|e| format!("failed to canonicalize {}: {}", path.display(), e))
}
