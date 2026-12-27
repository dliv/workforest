//! Git status observations. Text display and machine-readable status are independent reads.
use super::{config_key_present, git_bytes, text};
use anyhow::Result;
use git_forest_core::plan::status_protocol::{
    has_remote_refs, parse_comparison, parse_count, parse_exact_ref, parse_porcelain, CommitId,
    PorcelainStatus, RefObservation,
};
use std::path::Path;

pub(crate) enum DirtinessMode {
    GitDefaults,
    AllUntrackedAndSubmodules,
}

pub(crate) fn is_dirty(worktree: &Path, mode: DirtinessMode) -> Result<bool> {
    let args: &[&str] = match mode {
        DirtinessMode::GitDefaults => &["--no-optional-locks", "status", "--porcelain"],
        DirtinessMode::AllUntrackedAndSubmodules => &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    };
    Ok(!text(worktree, args)?.is_empty())
}

pub(crate) fn short(worktree: &Path) -> Result<String> {
    text(worktree, &["status", "-sb"])
}

#[derive(Debug)]
pub(crate) enum ReadError {
    Git(anyhow::Error),
    InvalidOutput(String),
}

const PORCELAIN_ARGS: &[&str] = &[
    "status",
    "--porcelain=v2",
    "--branch",
    "--ahead-behind",
    "--untracked-files=all",
    "--ignore-submodules=none",
    "--find-renames=50%",
    "-z",
];

pub(crate) fn porcelain(worktree: &Path) -> Result<PorcelainStatus, ReadError> {
    let bytes = git_bytes(worktree, PORCELAIN_ARGS).map_err(ReadError::Git)?;
    parse_porcelain(&bytes).map_err(ReadError::InvalidOutput)
}

pub(crate) fn comparison_commit(worktree: &Path, target: &str) -> Result<Option<CommitId>, String> {
    let bytes = git_bytes(
        worktree,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(objecttype)",
            "--",
            target,
        ],
    )
    .map_err(|e| e.to_string())?;
    let row = parse_exact_ref(&bytes, target)?;
    Ok(row.filter(|row| row.detail == "commit").map(|row| row.id))
}

pub(crate) fn ahead_behind(
    worktree: &Path,
    head: &CommitId,
    target: &CommitId,
) -> Result<(u64, u64), String> {
    let range = format!("{}...{}", head.as_str(), target.as_str());
    let counts = git_bytes(
        worktree,
        &["rev-list", "--left-right", "--count", &range, "--"],
    )
    .map_err(|e| e.to_string())?;
    parse_comparison(&counts)
}

pub(crate) fn upstream_row(
    worktree: &Path,
    branch: &str,
) -> Result<Option<RefObservation>, String> {
    let branch_ref = format!("refs/heads/{branch}");
    let bytes = git_bytes(
        worktree,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(upstream)",
            "--",
            &branch_ref,
        ],
    )
    .map_err(|e| e.to_string())?;
    parse_exact_ref(&bytes, &branch_ref)
}

pub(crate) fn has_upstream_config(worktree: &Path, branch: &str) -> Result<bool> {
    // Observe both keys. A present key cannot mask failure to read the other.
    let remote = config_key_present(worktree, &format!("branch.{branch}.remote"));
    let merge = config_key_present(worktree, &format!("branch.{branch}.merge"));
    let (remote, merge) = (remote?, merge?);
    Ok(remote || merge)
}

/// None means there are no known remote refs to compare against.
pub(crate) fn count_not_on_remotes(
    worktree: &Path,
    head: &CommitId,
) -> Result<Option<u64>, ReadError> {
    let refs = git_bytes(
        worktree,
        &["for-each-ref", "--format=%(refname)", "--", "refs/remotes/"],
    )
    .map_err(ReadError::Git)?;
    if !has_remote_refs(&refs).map_err(ReadError::InvalidOutput)? {
        return Ok(None);
    }
    let count = git_bytes(
        worktree,
        &[
            "rev-list",
            "--count",
            head.as_str(),
            "--not",
            "--remotes",
            "--",
        ],
    )
    .map_err(ReadError::Git)?;
    parse_count(&count)
        .map(Some)
        .map_err(ReadError::InvalidOutput)
}
