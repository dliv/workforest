//! Read-only lock observation, independent of branch and directory health.
use crate::git::worktree::read_worktree_locks;
use git_forest_core::plan::lock_state::WorktreeLockState;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(crate) fn read_lock_state(source: &Path, worktree: &Path) -> WorktreeLockState {
    read_lock_inventory(source).state_for(worktree)
}

/// One observation of a source repository. Retain failures too, so a caller can
/// reuse the same observation for every forest that refers to this source.
pub(crate) enum WorktreeLockInventory {
    Available(HashMap<PathBuf, WorktreeLockState>),
    Unavailable,
}

impl WorktreeLockInventory {
    pub(crate) fn state_for(&self, worktree: &Path) -> WorktreeLockState {
        match self {
            Self::Available(states) => states
                .get(&path_key(worktree))
                .cloned()
                .unwrap_or(WorktreeLockState::Unavailable),
            Self::Unavailable => WorktreeLockState::Unavailable,
        }
    }
}

pub(crate) fn read_lock_inventory(source: &Path) -> WorktreeLockInventory {
    let Ok(entries) = read_worktree_locks(source) else {
        return WorktreeLockInventory::Unavailable;
    };
    index_locks(entries)
}

fn index_locks(entries: Vec<(PathBuf, WorktreeLockState)>) -> WorktreeLockInventory {
    let mut states = HashMap::new();
    for (path, state) in entries {
        // Last readable registration wins only if every record for this key was readable.
        let key = path_key(&path);
        if states.get(&key) != Some(&WorktreeLockState::Unavailable) {
            states.insert(key, state);
        }
    }
    WorktreeLockInventory::Available(states)
}

// Resolve aliases in the containing directory even when the worktree itself is missing.
// Do not follow a replacement symlink into another worktree's registration.
fn path_key(path: &Path) -> PathBuf {
    path.parent()
        .and_then(|parent| parent.canonicalize().ok())
        .zip(path.file_name())
        .map(|(parent, leaf)| parent.join(leaf))
        .unwrap_or_else(|| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TestEnv;

    #[test]
    fn inventory_matches_expected_path_independently_of_branch() {
        let env = TestEnv::new();
        let source = env.create_repo("source");
        let worktree = source.parent().unwrap().join("worktree with\nnewline");
        crate::git::git(
            &source,
            &["worktree", "add", "--detach", worktree.to_str().unwrap()],
        )
        .unwrap();
        assert_eq!(
            read_lock_state(&source, &worktree),
            WorktreeLockState::Unlocked
        );
        crate::git::git(
            &source,
            &[
                "worktree",
                "lock",
                "--reason",
                "stop dev first",
                worktree.to_str().unwrap(),
            ],
        )
        .unwrap();
        assert_eq!(
            read_lock_state(&source, &worktree),
            WorktreeLockState::Locked {
                reason: Some("stop dev first".to_string())
            }
        );
        // A lock in another inventory record must not be attributed to the target.
        assert_eq!(
            read_lock_state(&source, &source),
            WorktreeLockState::Unlocked
        );
        assert_eq!(
            read_lock_state(&source, &source.join("unregistered")),
            WorktreeLockState::Unavailable
        );
    }

    #[test]
    fn non_utf8_lock_reason_only_affects_its_own_report_but_blocks_strict_inventory() {
        let env = TestEnv::new();
        let source = env.create_repo("source");
        let healthy = env.root().join("healthy");
        let invalid = env.root().join("invalid");
        for worktree in [&healthy, &invalid] {
            crate::git::git(
                &source,
                &["worktree", "add", "--detach", worktree.to_str().unwrap()],
            )
            .unwrap();
        }
        assert_eq!(
            read_lock_state(&source, &healthy),
            WorktreeLockState::Unlocked
        );

        let admin = crate::git::git(&invalid, &["rev-parse", "--absolute-git-dir"]).unwrap();
        std::fs::write(Path::new(&admin).join("locked"), b"invalid \xff reason").unwrap();

        assert_eq!(
            crate::git::worktree::read_worktree_inventory(&source)
                .unwrap_err()
                .to_string(),
            "git output was not valid UTF-8"
        );
        let report = read_lock_inventory(&source);
        assert_eq!(report.state_for(&healthy), WorktreeLockState::Unlocked);
        assert_eq!(report.state_for(&invalid), WorktreeLockState::Unavailable);
    }

    #[cfg(unix)]
    #[test]
    fn invalid_path_bytes_do_not_alias_a_literal_replacement_character() {
        use std::os::unix::ffi::OsStrExt;

        let env = TestEnv::new();
        let source = env.create_repo("source");
        let healthy = env.root().join("link\u{fffd}");
        let sibling = env.root().join("sibling");
        for path in [&healthy, &sibling] {
            crate::git::git(
                &source,
                &["worktree", "add", "--detach", path.to_str().unwrap()],
            )
            .unwrap();
        }
        let admin = crate::git::git(&sibling, &["rev-parse", "--absolute-git-dir"]).unwrap();
        let invalid = env.root().join(std::ffi::OsStr::from_bytes(b"link\xff"));
        let gitdir = invalid.join(".git");
        std::fs::write(
            Path::new(&admin).join("gitdir"),
            gitdir.as_os_str().as_bytes(),
        )
        .unwrap();
        std::fs::write(Path::new(&admin).join("locked"), b"other record").unwrap();
        assert!(crate::git::worktree::read_worktree_inventory(&source).is_err());

        let report = read_lock_inventory(&source);
        assert_eq!(report.state_for(&healthy), WorktreeLockState::Unlocked);
        // A missing key would also report Unavailable. Verify that we retained the raw key.
        let WorktreeLockInventory::Available(states) = report else {
            panic!("unrelated raw path invalidated the whole source");
        };
        assert_eq!(
            states.get(&path_key(&invalid)),
            Some(&WorktreeLockState::Unavailable)
        );
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_duplicate_overrides_a_readable_alias_in_either_order() {
        let env = TestEnv::new();
        let alias = env.root().join("alias");
        std::os::unix::fs::symlink(env.root(), &alias).unwrap();
        let path = env.root().join("linked");
        let valid = (path.clone(), WorktreeLockState::Unlocked);
        let invalid = (alias.join("linked"), WorktreeLockState::Unavailable);
        for records in [vec![valid.clone(), invalid.clone()], vec![invalid, valid]] {
            assert_eq!(
                index_locks(records).state_for(&path),
                WorktreeLockState::Unavailable
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn inventory_matches_missing_worktree_through_aliased_parent() {
        let env = TestEnv::new();
        let source = env.create_repo("source");
        let parent = source.parent().unwrap();
        let worktree = parent.join("linked");
        crate::git::git(
            &source,
            &["worktree", "add", "--detach", worktree.to_str().unwrap()],
        )
        .unwrap();
        crate::git::git(&source, &["worktree", "lock", worktree.to_str().unwrap()]).unwrap();
        let alias = parent.join("alias");
        std::os::unix::fs::symlink(parent, &alias).unwrap();
        std::fs::remove_dir_all(&worktree).unwrap();
        assert_eq!(
            read_lock_state(&source, &alias.join("linked")),
            WorktreeLockState::Locked { reason: None }
        );
        // Replacement symlinks do not borrow the registration of their target.
        std::os::unix::fs::symlink(&source, parent.join("replacement")).unwrap();
        assert_eq!(
            read_lock_state(&source, &parent.join("replacement")),
            WorktreeLockState::Unavailable
        );
    }
}
