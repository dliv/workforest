# 21. Use Installed Git for Repository Operations

Date: 2026-11-15
Status: Accepted

## Context

Git-forest orchestrates linked worktrees across repositories. Repository
operations include resolving refs, fetching, checking out branches, inspecting
status and locks, and removing worktrees. The installed Git executable supplies
the behavior users already get from Git in those repositories.

Gitoxide (`gix`) and `git2` offer typed access to Git data and local worktree
operations. The [backend research](../git-backend-research.md) records the tested
versions, behavior differences, and limits of the comparison. In the fixtures,
Gitoxide handled basic worktree creation and removal. Its add API skipped
Git's `post-checkout` hook. The `git2` prune API required a separate cleanliness
check to match normal Git removal.

## Decision

Use the installed `git` executable through the
[Git wrapper](../../crates/forest/ops/src/git.rs). Keep repository observations
typed where callers use them. The
[worktree inventory reader](../../crates/forest/ops/src/worktree_inventory.rs)
is one such boundary. Forest core owns planning and removal policy. Forest
ops collects repository observations and coordinates execution and rollback.
Git executes the requested repository operations.

## Consequences

- Worktree creation uses installed Git's checkout behavior, including hooks.
  Fetch uses the user's Git configuration and authentication setup.
- Git-forest requires Git on `PATH`. Its repository observations incur process
  startup and sometimes parse Git output. Behavior can vary across installed
  Git versions and repository configuration.
- Real-Git fixtures exercise the observable behavior at this boundary.
  [ADR 0007](0007-e2e-tests-with-real-git-repos.md)

Revisit a read-only library path if profiling identifies material subprocess
cost in `ls` or `status`, or if a specific observation needs a typed library API.
A write-path proposal needs evidence for branch creation and rollback, hooks,
locks, dirty worktrees, and stale registration cleanup. Include configuration
and authentication parity if the proposal replaces fetch.
