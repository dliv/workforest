# v0.9.2

## Git operations

Workforest now handles worktrees, branches, status and fetches through one
internal Git client. It still uses your installed Git. Commands, JSON output
and configuration stay the same.

New regression tests cover branch deletion when commits exist only locally
and status reporting when a branch has only one of its two upstream settings.

Existing forests need no changes.

**Upgrade** with `brew update && brew upgrade git-forest`.

[Full changelog](https://github.com/dliv/workforest/compare/v0.9.1...v0.9.2)
