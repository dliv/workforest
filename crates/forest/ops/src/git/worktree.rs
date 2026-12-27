//! Worktree operations against one source repository.
use super::git;
use anyhow::Result;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(crate) struct WorktreeInventoryEntry {
    pub(crate) path: PathBuf,
    pub(crate) branch_ref: Option<String>,
    pub(crate) lock: WorktreeInventoryLock,
}

#[derive(Debug)]
pub(crate) enum WorktreeInventoryLock {
    Unlocked,
    Locked { reason: Option<String> },
}

/// Git's worktree records in listing order, including duplicate paths.
pub(crate) fn read_worktree_inventory(source: &Path) -> Result<Vec<WorktreeInventoryEntry>> {
    let output = git(source, &["worktree", "list", "--porcelain", "-z"])?;
    let mut entries = Vec::new();
    for record in output.split("\0\0") {
        let mut fields = record.split('\0');
        let Some(path) = fields
            .next()
            .and_then(|field| field.strip_prefix("worktree "))
        else {
            continue;
        };
        let mut branch_ref = None;
        let mut lock = WorktreeInventoryLock::Unlocked;
        for field in fields {
            if let Some(branch) = field.strip_prefix("branch ") {
                branch_ref = Some(branch.to_owned());
            } else if field == "locked" {
                lock = WorktreeInventoryLock::Locked { reason: None };
            } else if let Some(reason) = field.strip_prefix("locked ") {
                lock = WorktreeInventoryLock::Locked {
                    reason: Some(reason.to_owned()),
                };
            }
        }
        entries.push(WorktreeInventoryEntry {
            path: PathBuf::from(path),
            branch_ref,
            lock,
        });
    }
    Ok(entries)
}

pub(crate) fn add_existing(source: &Path, dest: &Path, branch: &str) -> Result<()> {
    git(
        source,
        &["worktree", "add", &dest.to_string_lossy(), branch],
    )
    .map(|_| ())
}

/// Controls whether to pass `--no-track`. The caller sets any explicit upstream separately.
pub(crate) enum NewBranchTracking {
    GitDefault,
    Disabled,
}

pub(crate) fn add_new_branch(
    source: &Path,
    dest: &Path,
    branch: &str,
    start_commit: &str,
    tracking: NewBranchTracking,
) -> Result<()> {
    let dest = dest.to_string_lossy();
    // Keep options before the path and commit for compatibility across Git versions.
    match tracking {
        NewBranchTracking::GitDefault => git(
            source,
            &["worktree", "add", "-b", branch, &dest, start_commit],
        ),
        NewBranchTracking::Disabled => git(
            source,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                "--no-track",
                &dest,
                start_commit,
            ],
        ),
    }
    .map(|_| ())
}

pub(crate) enum RemoveMode {
    Ordinary,
    /// Pass one force flag so Git still honors locks.
    Force,
}

pub(crate) fn remove(source: &Path, dest: &Path, mode: RemoveMode) -> Result<()> {
    let dest = dest.to_string_lossy();
    match mode {
        RemoveMode::Ordinary => git(source, &["worktree", "remove", &dest]),
        RemoveMode::Force => git(source, &["worktree", "remove", "--force", &dest]),
    }
    .map(|_| ())
}

/// Prune stale registrations immediately throughout the source repository.
pub(crate) fn prune_now(source: &Path) -> Result<()> {
    git(source, &["worktree", "prune", "--expire", "now"]).map(|_| ())
}
