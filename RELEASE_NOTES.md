# v0.8.2

## Safer forest cleanup

- `reset` refuses to remove a managed worktree that has been replaced by a symlink. The preview reports the same refusal. A confirmed reset can still remove other worktrees.
- `rm --all` stops before cleanup if a broken symlink hides a configured base or an entry inside it. Full `reset` keeps configuration and state when discovery fails. Inspect the reported link and restore access before retrying.
- `reset --json` checks all result paths for valid UTF-8 before making changes. If that check fails, use `git forest reset --dry-run` to inspect the paths.

## Maintenance

- Refresh Rust dependencies and the worker build tools. Document why git-forest uses the installed Git executable.

**Upgrade** with `brew update && brew upgrade git-forest`.

[Full changelog](https://github.com/dliv/workforest/compare/v0.8.1...v0.8.2)
