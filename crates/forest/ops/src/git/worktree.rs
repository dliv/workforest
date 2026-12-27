//! Worktree operations against one source repository.
use super::{git_bytes, text};
use anyhow::{bail, ensure, Context, Result};
use git_forest_core::plan::lock_state::WorktreeLockState;
use std::path::{Component, Path, PathBuf};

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

const LIST: &[&str] = &["worktree", "list", "--porcelain", "-z"];

/// Removal needs every registration in Git order, including duplicate paths.
/// Keep decoding the entire listing before any entry can be used.
pub(crate) fn read_worktree_inventory(source: &Path) -> Result<Vec<WorktreeInventoryEntry>> {
    Ok(text(source, LIST)?
        .split("\0\0")
        .filter_map(parse_entry)
        .collect())
}

fn parse_entry(record: &str) -> Option<WorktreeInventoryEntry> {
    let mut fields = record.split('\0');
    let path = fields.next()?.strip_prefix("worktree ")?;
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
    Some(WorktreeInventoryEntry {
        path: PathBuf::from(path),
        branch_ref,
        lock,
    })
}

/// Reporting alone can tolerate an unreadable record if its exact key is known.
pub(crate) fn read_worktree_locks(source: &Path) -> Result<Vec<(PathBuf, WorktreeLockState)>> {
    parse_locks(&git_bytes(source, LIST)?)
}

fn parse_locks(mut bytes: &[u8]) -> Result<Vec<(PathBuf, WorktreeLockState)>> {
    let mut locks = Vec::new();
    while !bytes.is_empty() {
        let end = bytes
            .windows(2)
            .position(|pair| pair == b"\0\0")
            .context("truncated worktree listing")?;
        locks.push(parse_lock_record(&bytes[..end])?);
        bytes = &bytes[end + 2..];
    }
    Ok(locks)
}

fn parse_lock_record(record: &[u8]) -> Result<(PathBuf, WorktreeLockState)> {
    // A missing separator could attach one registration's lock to another.
    let mut fields = record.split(|&byte| byte == 0);
    let header = fields.next().context("missing worktree header")?;
    ensure!(
        header.len() < record.len() && !fields.any(|f| f.starts_with(b"worktree ")),
        "invalid worktree record boundary"
    );
    let (path, state) = match std::str::from_utf8(record) {
        Ok(text) => {
            let entry = parse_entry(text).context("missing worktree header")?;
            let state = match entry.lock {
                WorktreeInventoryLock::Unlocked => WorktreeLockState::Unlocked,
                WorktreeInventoryLock::Locked { reason } => WorktreeLockState::Locked { reason },
            };
            (entry.path, state)
        }
        Err(_) => {
            let path = header
                .strip_prefix(b"worktree ")
                .context("missing worktree header")?;
            #[cfg(unix)]
            let path = {
                use std::os::unix::ffi::OsStrExt;
                PathBuf::from(std::ffi::OsStr::from_bytes(path))
            };
            #[cfg(not(unix))]
            let path = PathBuf::from(std::str::from_utf8(path)?);
            (path, WorktreeLockState::Unavailable)
        }
    };
    ensure!(path.is_absolute(), "invalid worktree path");
    Ok((path, state))
}

pub(crate) fn add_existing(source: &Path, dest: &Path, branch: &str) -> Result<()> {
    text(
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
        NewBranchTracking::GitDefault => text(
            source,
            &["worktree", "add", "-b", branch, &dest, start_commit],
        ),
        NewBranchTracking::Disabled => text(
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
        RemoveMode::Ordinary => text(source, &["worktree", "remove", &dest]),
        RemoveMode::Force => text(source, &["worktree", "remove", "--force", &dest]),
    }
    .map(|_| ())
}

/// Prune stale registrations immediately throughout the source repository.
pub(crate) fn prune_now(source: &Path) -> Result<()> {
    text(source, &["worktree", "prune", "--expire", "now"]).map(|_| ())
}

pub(crate) fn has_submodules(worktree: &Path) -> Result<bool> {
    // Git refuses even an empty/leftover worktree-specific modules directory.
    let git_dir = text(worktree, &["rev-parse", "--absolute-git-dir"])?;
    match std::fs::metadata(Path::new(&git_dir).join("modules")) {
        Ok(metadata) if metadata.is_dir() => return Ok(true),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // Inspect indexed gitlinks independently of submodule.active/ignore settings.
    // `submodule status` can call an existing checkout uninitialized when inactive.
    let index = git_bytes(worktree, &["ls-files", "--stage", "-z"])?;
    if index.is_empty() {
        return Ok(false);
    }
    let records = index
        .strip_suffix(b"\0")
        .ok_or_else(|| anyhow::anyhow!("truncated index listing"))?;
    for record in records.split(|byte| *byte == 0) {
        let tab = record
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| anyhow::anyhow!("invalid index entry"))?;
        let (fields, path) = record.split_at(tab);
        if !fields.starts_with(b"160000 ") {
            continue;
        }
        let path = &path[1..];
        #[cfg(unix)]
        let path = {
            use std::os::unix::ffi::OsStrExt;
            Path::new(std::ffi::OsStr::from_bytes(path))
        };
        #[cfg(not(unix))]
        let path = Path::new(std::str::from_utf8(path)?);
        if path.as_os_str().is_empty()
            || !path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            bail!("invalid indexed submodule path");
        }
        match std::fs::symlink_metadata(worktree.join(path).join(".git")) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_framing_or_identity_invalidates_the_lock_report() {
        for listing in [
            b"worktree /a\0detached\0".as_slice(),
            b"worktree /a\0detached\0worktree /b\0locked\0\0",
            b"worktree /a\0detached\0\0unknown /b\0locked \xff\0\0",
            b"worktree relative\0detached\0\0",
            b"worktree /a\0\0",
        ] {
            assert!(parse_locks(listing).is_err(), "{listing:?}");
        }
    }
}
