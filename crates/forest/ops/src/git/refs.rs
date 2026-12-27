//! Branch operations and history queries against one repository.
use super::text;
use anyhow::Result;
use git_forest_core::plan::status_protocol::CommitId;
use std::path::Path;

pub(crate) fn resolve_commit(repo: &Path, start: &str) -> Result<String> {
    text(
        repo,
        &["rev-parse", "--verify", &format!("{}^{{commit}}", start)],
    )
}

pub(crate) fn set_upstream(repo: &Path, branch: &str, upstream: &str) -> Result<()> {
    let option = format!("--set-upstream-to={}", upstream);
    text(repo, &["branch", &option, branch])?;
    Ok(())
}

/// Rollback uses Git's expected old value so a concurrent ref move is preserved.
pub(crate) fn delete_if_unchanged(repo: &Path, branch: &str, expected: &str) -> Result<()> {
    let name = format!("refs/heads/{}", branch);
    text(repo, &["update-ref", "-d", &name, expected])?;
    Ok(())
}

pub(crate) enum DeleteMode {
    Safe,
    Force,
}

pub(crate) fn delete_branch(repo: &Path, branch: &str, mode: DeleteMode) -> Result<()> {
    let flag = match mode {
        DeleteMode::Safe => "-d",
        DeleteMode::Force => "-D",
    };
    text(repo, &["branch", flag, "--", branch])?;
    Ok(())
}

pub(crate) fn reachable_from_branch_remote_or_tag(repo: &Path, commit: &str) -> Result<bool> {
    let containing_refs = text(
        repo,
        &[
            "for-each-ref",
            "--contains",
            commit,
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ],
    )?;
    Ok(containing_refs.lines().next().is_some())
}

pub(crate) fn head_commit(repo: &Path) -> Option<CommitId> {
    let id = text(repo, &["show-ref", "--verify", "--hash", "--", "HEAD"]).ok()?;
    CommitId::parse(id.as_bytes()).ok()
}

pub(crate) fn remote_tracking_refs_for(repo: &Path, branch: &str) -> Result<Vec<String>> {
    let names = text(
        repo,
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
    )?;
    Ok(names
        .lines()
        .filter(|name| {
            name.strip_prefix("refs/remotes/")
                .and_then(|remote_branch| remote_branch.split_once('/'))
                .is_some_and(|(_remote, suffix)| suffix == branch)
        })
        .map(str::to_owned)
        .collect())
}

/// A negative result or a failed query supplies no proof of ancestry.
pub(crate) fn is_proven_ancestor(repo: &Path, branch: &CommitId, target: &CommitId) -> bool {
    text(
        repo,
        &[
            "merge-base",
            "--is-ancestor",
            branch.as_str(),
            target.as_str(),
        ],
    )
    .is_ok()
}

pub(crate) fn has_no_unpushed_commits(
    repo: &Path,
    branch: &CommitId,
    upstream: &CommitId,
) -> Result<bool> {
    let range = format!("{}..{}", upstream.as_str(), branch.as_str());
    let count = text(repo, &["rev-list", "--count", &range, "--"])?;
    Ok(count.trim() == "0")
}
