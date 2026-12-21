# v0.9.0

## Per-repo review branches must exist

Previously, `git forest new pr-123 --mode review --repo-branch web=topic`
could create a missing `topic` branch from the base commit. That left you
reviewing the base commit under the PR's branch name.

In review mode, each `--repo-branch` must now match a local branch or a
remote-tracking ref for the configured remote. If any match is missing,
preview and creation both exit 1 before adding any worktrees. The error
names the repo and branch and includes a recovery hint. With `--json`, the
error code is `command-failed`.

- Check the branch name and fetch the PR branch into the source repo. Both
  preview and creation still fetch by default. `--no-fetch` uses local refs only.
- For a companion repo, omit its `--repo-branch`. If you need a custom
  branch for that repo, create it first. Feature mode and global `--branch`
  behavior are unchanged.
- Local branches still take precedence. Before reviewing, compare each
  checkout's `git rev-parse HEAD` with the expected PR head SHA.

**Upgrade** with `brew update && brew upgrade git-forest`.

[Full changelog](https://github.com/dliv/workforest/compare/v0.8.2...v0.9.0)
