# Git backend comparison

Up: [Installed Git backend decision](decisions/0021-installed-git-backend.md)

On 2026-11-15, two disposable Rust harnesses compared direct library APIs with
Apple Git 2.54.0 on macOS. The repositories lived in temporary directories.
The Gitoxide harness pinned `gix` 0.90.0 with default features disabled and
the `sha1` and `worktree-mutation` features enabled. The `git2` harness pinned
0.21.0 with vendored libgit2 1.9.7 and default features disabled.

| Fixture | Observed behavior |
| --- | --- |
| Add a worktree on an existing local branch | Git and `gix` checked out the tracked file and rejected a second checkout on the occupied branch. Git ran a `post-checkout` hook that writes a marker. The direct `gix` API skipped it. Git recognized the `gix` registration. |
| Remove a dirty or locked worktree | Git and `gix` refused ordinary removal with an untracked file and preserved the locked worktree under single force. Once unlocked, both removed it under single force and left the branch. With `git2`, `prune` with `valid(true)` and `working_tree(true)` also honored the lock. After unlocking, those options removed the dirty directory. |
| Read a missing locked worktree created with `--relative-paths` | Git and `gix` found the registration and the multiline reason. The `gix` proxy returned an absolute path with parent components. Lexical normalization gave the path Git reported. |
| Clean up missing registrations | `gix` removed the selected missing registration and left the second one. Git's `worktree prune --expire now` removed that remaining registration. Git-forest currently invokes the repository-wide prune command. |

For the tested existing-branch checkout, `gix` used
`Repository::add_worktree` with `Head::Attached`. For removal it used
`Repository::remove_worktree` with `Force::Never` or `Force::DiscardChanges`.
For the Git CLI those modes correspond to ordinary removal or a single
`--force`. The `git2` fixture used `Repository::worktree` and
`Worktree::prune`. [Gix API](https://docs.rs/gix/latest/gix/struct.Repository.html#method.add_worktree)
· [Git2 prune options](https://docs.rs/git2/latest/git2/struct.WorktreePruneOptions.html)
· [Git worktree manual](https://git-scm.com/docs/git-worktree)

Git-forest's [new-branch paths](../crates/forest/ops/src/commands/new.rs) use
`git worktree add -b` and track the new branch's starting commit for rollback.
Gitoxide's attached add takes an existing branch. A library implementation
would have to compose branch creation with checkout and account for failure
between the two. The [status command](../crates/forest/ops/src/commands/status.rs)
also returns Git's short status text alongside structured observations.

The fixtures establish local behavior for the cases above. Comparing new
branch rollback, damaged registrations, concurrent mutations, structured
status, remote fetch and authentication, or end-to-end latency would require
additional fixtures or measurements.
