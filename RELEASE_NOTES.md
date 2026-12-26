# v0.9.1

## Worktree names ending in whitespace

`git forest status` now reports the correct branch and status when a worktree
directory name ends in whitespace. Previously, Workforest could drop a final
space or newline from the path Git reported and then fail to find the directory.

Existing worktrees need no changes.

**Upgrade** with `brew update && brew upgrade git-forest`.

[Full changelog](https://github.com/dliv/workforest/compare/v0.9.0...v0.9.1)
