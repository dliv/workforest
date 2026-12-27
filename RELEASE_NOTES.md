# v0.9.3

## Safer cleanup and clearer lock reports

- `git forest rm` and `git forest reset` now check the exact branch commits
  before retrying a refused branch deletion. A tag with the same name as a
  branch can no longer make an unmerged branch look safe to delete.
- `git forest reset --confirm` rechecks each worktree before cleanup. It skips
  locked or unverifiable worktrees and avoids pruning when a missing target
  is locked. Other repositories can still be cleaned up.
- `git forest ls` and `git forest status` can still show locks on other
  worktrees when one Git record contains invalid UTF-8 and its path can be
  identified reliably.

**Reset can still discard uncommitted edits in eligible worktrees**, even
if branch deletion later fails.

Existing forests need no changes.

**Upgrade** with `brew update && brew upgrade git-forest`.

[Full changelog](https://github.com/dliv/workforest/compare/v0.9.2...v0.9.3)
