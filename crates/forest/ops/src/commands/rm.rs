use anyhow::{bail, Result};
use std::path::{Component, Path, PathBuf};

use super::branch_state::read_branch_state;
use crate::forest::{dedupe_discovered_forests, discover_forests_with_dirs};
use crate::git::refs::{self, DeleteMode};
use crate::git::status::{self as git_status, DirtinessMode};
use crate::git::worktree::{self, read_worktree_inventory, RemoveMode, WorktreeInventoryLock};
use git_forest_core::meta::{ForestMeta, RepoMeta, META_FILENAME, STAGED_META_PREFIX};
use git_forest_core::paths::{AbsolutePath, ForestName};
use git_forest_core::plan::branch_state::{
    compact_git_error, ActualBranchState, WorktreeBranchState,
};
#[cfg(test)]
pub(crate) use git_forest_core::plan::rm::legacy_error_lines;
use git_forest_core::plan::rm::{
    branch_not_fully_merged_error, decide_rm_plan, decide_rm_preflight, preflight_to_dry_run,
    rejected_rm_result, root_cleanup_results, root_entry_name_matches, worktree_removal_refusal,
    BranchObservation, Dirtiness, ForestDirListing, ForestDirObservation, ForestRootCleanupAction,
    ForestRootPlan, RepoDryRunObservation, RepoObservation, RmDryRunObservation, RmObservation,
    RmPreflight, RmWorktreeChecks, RootListing, RootObservation, SubmoduleState, WorktreeEntry,
    WorktreeLock,
};
pub use git_forest_core::plan::rm::{
    format_repo_done, format_rm_all_human, format_rm_all_summary, format_rm_human,
    format_rm_summary, CleanupIssue, CleanupIssueCode, DetachedHeadSafety, ForestRootCleanupResult,
    RepoRmPlan, RepoRmResult, RmAllProgress, RmAllResult, RmOptions, RmOutcome, RmPlan, RmProgress,
    RmResult,
};
use git_forest_core::plan::status_protocol::CommitId;

// --- Planning (read-only) ---

#[cfg(test)]
pub fn plan_rm(forest_dir: &std::path::Path, meta: &ForestMeta) -> RmPlan {
    decide_rm_plan(
        forest_dir,
        meta,
        &RmOptions::default(),
        observe_rm_planning(forest_dir, meta),
    )
    .expect("validated forest metadata should produce a removal plan")
}

/// Plans a removal: observes the forest, then decides.
fn plan_rm_with_options(
    forest_dir: &Path,
    meta: &ForestMeta,
    options: &RmOptions,
) -> Result<RmPlan> {
    let observation = observe_rm(forest_dir, meta);
    decide_rm_plan(forest_dir, meta, options, observation)
}

// --- Observation (read-only) ---

/// Reads the structural plan. The rm-only prepared phase observes status and safety
/// facts once for either preview or live execution.
fn observe_rm(forest_dir: &Path, meta: &ForestMeta) -> RmObservation {
    let repo_names = meta
        .repos
        .iter()
        .map(|repo| repo.name.as_str())
        .collect::<Vec<_>>();
    RmObservation {
        root: observe_forest_root(forest_dir, &repo_names),
        repos: meta
            .repos
            .iter()
            .map(|repo| observe_repo_with_dirtiness(forest_dir, repo, false))
            .collect(),
        dry_run: None,
    }
}

/// Reads what planning a removal needs: the forest root and, for each repo of the forest, its
/// worktree, branch state, source repo, detached-HEAD safety and dirtiness. `reset` observes
/// its forests through it.
pub(super) fn observe_rm_planning(forest_dir: &Path, meta: &ForestMeta) -> RmObservation {
    let repo_names: Vec<&str> = meta.repos.iter().map(|repo| repo.name.as_str()).collect();
    RmObservation {
        root: observe_forest_root(forest_dir, &repo_names),
        repos: meta
            .repos
            .iter()
            .map(|repo| observe_repo(forest_dir, repo))
            .collect(),
        dry_run: None,
    }
}

/// Reads what a removal's dry-run result is decided from: the root's safety read again, each
/// repo's worktree listing and branch facts (`repos` is what planning observed of each repo),
/// and the forest directory. `reset` observes its forests through it.
pub(super) fn observe_rm_dry_run(
    forest_dir: &Path,
    meta: &ForestMeta,
    repos: &[RepoObservation],
) -> RmDryRunObservation {
    RmDryRunObservation {
        current_root_refusal: current_forest_root_safety_error(forest_dir),
        repos: meta
            .repos
            .iter()
            .zip(repos)
            .map(|(repo, observed)| {
                observe_repo_dry_run(
                    &forest_dir.join(repo.name.as_str()),
                    repo,
                    observed.source_exists,
                )
            })
            .collect(),
        forest_dir: observe_forest_dir(forest_dir),
    }
}

fn observe_forest_root(forest_dir: &Path, repo_names: &[&str]) -> RootObservation {
    let metadata = match std::fs::symlink_metadata(forest_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return RootObservation::Missing;
        }
        Err(error) => return RootObservation::Uninspectable(error.to_string()),
    };
    if metadata.file_type().is_symlink() {
        return RootObservation::Symlink;
    }
    if !metadata.is_dir() {
        return RootObservation::NotADirectory;
    }

    let entries = std::fs::read_dir(forest_dir)
        .map(|entries| {
            entries
                .map(|entry| {
                    entry
                        .map(|entry| entry.file_name())
                        .map_err(|error| error.to_string())
                })
                .collect()
        })
        .map_err(|error| error.to_string());
    let repo_entries = repo_names
        .iter()
        .map(
            |repo_name| match std::fs::symlink_metadata(forest_dir.join(repo_name)) {
                Ok(_) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error.to_string()),
            },
        )
        .collect();
    RootObservation::Directory(RootListing {
        entries,
        repo_entries,
    })
}

fn observe_repo(forest_dir: &Path, repo: &RepoMeta) -> RepoObservation {
    observe_repo_with_dirtiness(forest_dir, repo, true)
}

fn observe_repo_with_dirtiness(
    forest_dir: &Path,
    repo: &RepoMeta,
    legacy_dirtiness: bool,
) -> RepoObservation {
    let worktree_path = forest_dir.join(repo.name.as_str());
    let worktree_exists = path_exists_or_symlink(&worktree_path);
    let worktree_is_symlink = path_is_symlink(&worktree_path);
    let branch_state = read_branch_state(&worktree_path, &repo.branch);
    let source_exists = repo.source.is_dir();
    let detached_head_safety = detached_head_safety(&branch_state, &repo.source, source_exists);
    let has_dirty_files = legacy_dirtiness
        && worktree_exists
        && !worktree_is_symlink
        && !matches!(&branch_state.actual, ActualBranchState::Unknown { .. })
        && git_status::is_dirty(&worktree_path, DirtinessMode::GitDefaults).unwrap_or(false);
    RepoObservation {
        worktree_inside_forest: worktree_path_is_inside_forest(&worktree_path, forest_dir),
        worktree_exists,
        branch_state,
        source_exists,
        detached_head_safety,
        has_dirty_files,
    }
}

/// What a dry-run reads about one repo whose worktree is `worktree_path`: the worktree path's
/// symlink status and canonical form, the source repo's worktree listing when the source
/// exists, and the branch facts when the forest created the branch and the source exists.
fn observe_repo_dry_run(
    worktree_path: &Path,
    repo: &RepoMeta,
    source_exists: bool,
) -> RepoDryRunObservation {
    let mut observed = observe_worktree(worktree_path, &repo.source, source_exists);
    observed.branch = (repo.branch_created && source_exists).then(|| BranchObservation {
        exists: crate::git::ref_exists(&repo.source, &format!("refs/heads/{}", repo.branch))
            .map_err(|error| error.to_string()),
        deletes_without_force: branch_delete_would_succeed_without_force(
            &repo.source,
            &repo.branch,
        ),
        safe_to_force_delete: force_delete_proof(
            &repo.source,
            &repo.branch,
            &repo.base_branch,
            repo.remote.as_deref(),
        )
        .is_some(),
    });
    observed
}

/// A confirmed reset also needs the strict inventory, but never a forecast of
/// branch deletion. Git will decide the latter after successful cleanup.
pub(super) fn observe_worktree(
    worktree_path: &Path,
    source: &Path,
    source_exists: bool,
) -> RepoDryRunObservation {
    RepoDryRunObservation {
        worktree_is_symlink: path_is_symlink(worktree_path),
        worktree_canonical: canonicalize_existing_or_parent(worktree_path),
        worktrees: source_exists.then(|| observed_worktrees(source)),
        branch: None,
    }
}

pub(super) fn checkout_matches_plan(repo: &RepoRmPlan) -> bool {
    read_branch_state(&repo.worktree_path, &repo.branch) == repo.branch_state
}

/// The source repo's worktree listing with each listed path's canonical form.
fn observed_worktrees(source: &Path) -> Result<Vec<WorktreeEntry>, String> {
    let entries = read_worktree_inventory(source).map_err(|error| error.to_string())?;
    Ok(entries
        .into_iter()
        .map(|entry| WorktreeEntry {
            canonical: entry.path.canonicalize().ok(),
            path: entry.path,
            branch: entry.branch_ref,
            lock: entry.lock.into(),
        })
        .collect())
}

fn observe_forest_dir(forest_dir: &Path) -> ForestDirObservation {
    ForestDirObservation {
        exists: forest_dir.exists(),
        is_symlink: path_is_symlink(forest_dir),
        listing: match std::fs::read_dir(forest_dir) {
            Ok(entries) => ForestDirListing::Entries(
                entries
                    .map(|entry| {
                        entry
                            .map(|entry| entry.file_name())
                            .map_err(|error| error.to_string())
                    })
                    .collect(),
            ),
            Err(error) => ForestDirListing::Unreadable(error.to_string()),
        },
    }
}

fn detached_head_safety(
    branch_state: &WorktreeBranchState,
    source: &AbsolutePath,
    source_exists: bool,
) -> DetachedHeadSafety {
    let ActualBranchState::Detached {
        actual_detached_head,
    } = &branch_state.actual
    else {
        return DetachedHeadSafety::NotDetached;
    };

    if !source_exists {
        return DetachedHeadSafety::Unverified {
            head: actual_detached_head.clone(),
            error: "source repo missing".to_string(),
        };
    }

    match detached_head_is_preserved(source, actual_detached_head) {
        Ok(true) => DetachedHeadSafety::Preserved,
        Ok(false) => DetachedHeadSafety::Unpreserved {
            head: actual_detached_head.clone(),
        },
        Err(e) => DetachedHeadSafety::Unverified {
            head: actual_detached_head.clone(),
            error: e.to_string(),
        },
    }
}

fn detached_head_is_preserved(source: &AbsolutePath, head: &str) -> Result<bool> {
    let full_head = refs::resolve_commit(source, head)?;
    refs::reachable_from_branch_remote_or_tag(source, &full_head)
}

/// `worktree_removal_refusal` with the worktree path's symlink status read now, for execution.
fn worktree_removal_safety_error(repo_plan: &RepoRmPlan, force: bool) -> Option<String> {
    worktree_removal_refusal(repo_plan, force, path_is_symlink(&repo_plan.worktree_path))
}

// --- Execution (impure) ---

struct PreparedRemoval {
    plan: RmPlan,
    force: bool,
    decision: RmPreflight,
    observation: RmDryRunObservation,
}

fn prepare_rm(plan: RmPlan, force: bool, dry_run: bool) -> PreparedRemoval {
    validate_rm_plan_paths(&plan);
    let observation = RmDryRunObservation {
        current_root_refusal: current_forest_root_safety_error(&plan.forest_dir),
        repos: plan
            .repo_plans
            .iter()
            .map(|rp| {
                observe_repo_dry_run(
                    &rp.worktree_path,
                    &RepoMeta {
                        name: rp.name.clone(),
                        source: rp.source.clone(),
                        branch: rp.branch.clone(),
                        base_branch: rp.base_branch.clone(),
                        remote: rp.remote.clone(),
                        branch_created: rp.branch_created,
                    },
                    rp.source_exists,
                )
            })
            .collect(),
        forest_dir: observe_forest_dir(&plan.forest_dir),
    };
    let checks = plan
        .repo_plans
        .iter()
        .map(observe_worktree_checks)
        .collect::<Vec<_>>();
    let decision = decide_rm_preflight(&plan, &observation, &checks, force, dry_run);
    PreparedRemoval {
        plan,
        force,
        decision,
        observation,
    }
}

fn observe_worktree_checks(plan: &RepoRmPlan) -> RmWorktreeChecks {
    // Structural safety already refuses or skips these paths; do not follow a replacement.
    if !plan.worktree_exists
        || path_is_symlink(&plan.worktree_path)
        || matches!(plan.branch_state.actual, ActualBranchState::Unknown { .. })
    {
        return RmWorktreeChecks {
            dirtiness: Dirtiness::Clean,
            submodules: SubmoduleState::Clear,
        };
    }
    let dirtiness = match git_status::is_dirty(
        &plan.worktree_path,
        DirtinessMode::AllUntrackedAndSubmodules,
    ) {
        Ok(false) => Dirtiness::Clean,
        Ok(true) => Dirtiness::Dirty,
        Err(error) => Dirtiness::Unavailable(error.to_string()),
    };
    let submodules = match worktree::has_submodules(&plan.worktree_path) {
        Ok(true) => SubmoduleState::RequiresForce,
        Ok(false) => SubmoduleState::Clear,
        Err(error) => SubmoduleState::Unavailable(error.to_string()),
    };
    RmWorktreeChecks {
        dirtiness,
        submodules,
    }
}

fn execute_rm(prepared: PreparedRemoval, on_progress: Option<&dyn Fn(RmProgress)>) -> RmResult {
    let PreparedRemoval {
        plan,
        force,
        decision,
        observation: _,
    } = prepared;
    if let RmPreflight::Blocked(result) = decision {
        if let Some(cb) = on_progress {
            for repo in &result.repos {
                cb(RmProgress::RepoStarting { name: &repo.name });
                cb(RmProgress::RepoDone(repo));
            }
        }
        return result;
    }
    let plan = &plan;
    if let Some(error) = planned_or_current_root_safety_error(plan) {
        return rejected_rm_result(plan, false, force, error);
    }

    let mut repos = Vec::new();
    let mut errors = Vec::new();

    for repo_plan in &plan.repo_plans {
        if let Some(cb) = &on_progress {
            cb(RmProgress::RepoStarting {
                name: &repo_plan.name,
            });
        }

        let (worktree_removed, wt_succeeded) = remove_worktree(repo_plan, force, &mut errors);

        let branch_deleted = delete_branch(repo_plan, force, wt_succeeded, &mut errors);

        let result = RepoRmResult {
            name: repo_plan.name.clone(),
            branch_state: repo_plan.branch_state.clone(),
            worktree_removed,
            branch_deleted,
        };

        if let Some(cb) = &on_progress {
            cb(RmProgress::RepoDone(&result));
        }
        repos.push(result);
    }

    let mut forest_root_cleanup = Vec::new();
    let forest_dir_removed = if errors.is_empty() {
        if let Some(error) = current_forest_root_safety_error(&plan.forest_dir) {
            errors.push(CleanupIssue::new(
                CleanupIssueCode::ForestRootRefused,
                error,
            ));
            false
        } else {
            forest_root_cleanup = execute_forest_root_cleanup(plan, &mut errors);
            if errors.is_empty() {
                remove_forest_dir(&plan.forest_dir, &mut errors)
            } else {
                false
            }
        }
    } else {
        // Partial failure (unexpected runtime error) — keep meta for discoverability
        false
    };

    RmResult {
        preflight_blocked: false,
        forest_name: plan.forest_name.clone(),
        forest_dir: plan.forest_dir.clone(),
        dry_run: false,
        force,
        repos,
        forest_root_cleanup,
        forest_dir_removed,
        errors,
    }
}

fn planned_or_current_root_safety_error(plan: &RmPlan) -> Option<String> {
    match &plan.root_plan {
        ForestRootPlan::Rejected { error } => Some(error.clone()),
        ForestRootPlan::Missing | ForestRootPlan::Ready { .. } => {
            current_forest_root_safety_error(&plan.forest_dir)
        }
    }
}

pub(crate) fn current_forest_root_safety_error(forest_dir: &Path) -> Option<String> {
    match std::fs::symlink_metadata(forest_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => Some(format!(
            "forest removal refused: {} is a symlink\n  hint: inspect and unlink the forest alias manually",
            forest_dir.display()
        )),
        Ok(metadata) if !metadata.is_dir() => Some(format!(
            "forest removal refused: {} is not a directory",
            forest_dir.display()
        )),
        Ok(_) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some(format!(
            "forest removal refused: failed to inspect forest root {}: {}",
            forest_dir.display(),
            error
        )),
    }
}

fn execute_forest_root_cleanup(
    plan: &RmPlan,
    errors: &mut Vec<CleanupIssue>,
) -> Vec<ForestRootCleanupResult> {
    root_cleanup_results(plan, |action| {
        let (relative_path, description) = match action {
            ForestRootCleanupAction::RemoveDisposableEntry { entry, path } => (
                path.as_path(),
                format!("disposable root entry {}", entry.as_path().display()),
            ),
            ForestRootCleanupAction::RemoveForceEntry(path) => (
                path.as_path(),
                format!("force root entry {}", path.display()),
            ),
        };

        let path = plan.forest_dir.join(relative_path);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return RmOutcome::Skipped {
                    reason: "entry already missing".to_string(),
                };
            }
            Err(error) => {
                let error = format!("failed to inspect {}: {}", description, error);
                errors.push(CleanupIssue::new(
                    CleanupIssueCode::RootEntryRemoveFailed,
                    error.clone(),
                ));
                return RmOutcome::Failed { error };
            }
        };

        let result = if metadata.is_dir() && !metadata.file_type().is_symlink() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };

        match result {
            Ok(()) => RmOutcome::Success,
            Err(error) => {
                let error = format!("failed to remove {}: {}", description, error);
                errors.push(CleanupIssue::new(
                    CleanupIssueCode::RootEntryRemoveFailed,
                    error.clone(),
                ));
                RmOutcome::Failed { error }
            }
        }
    })
}

fn validate_rm_plan_paths(plan: &RmPlan) {
    for repo_plan in &plan.repo_plans {
        assert!(
            worktree_path_is_inside_forest(&repo_plan.worktree_path, &plan.forest_dir),
            "worktree path {:?} is not inside forest dir {:?}",
            repo_plan.worktree_path,
            plan.forest_dir
        );
    }
}

fn remove_worktree(
    repo_plan: &RepoRmPlan,
    force: bool,
    errors: &mut Vec<CleanupIssue>,
) -> (RmOutcome, bool) {
    if !repo_plan.worktree_exists {
        if let Err(MissingWorktreeError::Refused(msg) | MissingWorktreeError::Stale(msg)) =
            cleanup_missing_worktree_metadata(repo_plan, force)
        {
            errors.push(CleanupIssue::new(
                CleanupIssueCode::WorktreeMetadataStale,
                msg.clone(),
            ));
            return (RmOutcome::Failed { error: msg }, false);
        }
        return (
            RmOutcome::Skipped {
                reason: "worktree already missing".to_string(),
            },
            true, // treat as success for branch deletion purposes
        );
    }

    if let Some(msg) = worktree_removal_safety_error(repo_plan, force) {
        errors.push(CleanupIssue::new(
            CleanupIssueCode::WorktreeRefused,
            msg.clone(),
        ));
        return (RmOutcome::Failed { error: msg }, false);
    }

    if !repo_plan.source_exists {
        // Source repo is gone — can't use git, remove directory directly
        match remove_corrupt_worktree_path(&repo_plan.worktree_path) {
            Ok(()) => {
                return (RmOutcome::Success, true);
            }
            Err(e) => {
                let msg = format!(
                    "{}: source repo missing, failed to remove worktree directory: {}",
                    repo_plan.name, e
                );
                errors.push(CleanupIssue::new(
                    CleanupIssueCode::WorktreeRemoveFailed,
                    msg.clone(),
                ));
                return (RmOutcome::Failed { error: msg }, false);
            }
        }
    }

    if path_is_symlink(&repo_plan.worktree_path) {
        return remove_corrupt_worktree_dir(
            repo_plan,
            "worktree path is a symlink".to_string(),
            errors,
        );
    }

    let mode = if force {
        RemoveMode::Force
    } else {
        RemoveMode::Ordinary
    };
    match worktree::remove(&repo_plan.source, &repo_plan.worktree_path, mode) {
        Ok(()) => (RmOutcome::Success, true),
        Err(e) => {
            if force
                && repo_plan.source_exists
                && matches!(
                    repo_plan.branch_state.actual,
                    ActualBranchState::Unknown { .. }
                )
            {
                return remove_corrupt_worktree_dir(repo_plan, e.to_string(), errors);
            }

            let msg = format!("{}: git worktree remove failed: {}", repo_plan.name, e);
            errors.push(CleanupIssue::new(
                CleanupIssueCode::WorktreeRemoveFailed,
                msg.clone(),
            ));
            (RmOutcome::Failed { error: msg }, false)
        }
    }
}

pub(super) enum MissingWorktreeError {
    Refused(String),
    Stale(String),
}

pub(super) fn cleanup_missing_worktree_metadata(
    repo_plan: &RepoRmPlan,
    force: bool,
) -> Result<(), MissingWorktreeError> {
    use MissingWorktreeError::{Refused, Stale};

    if !repo_plan.source_exists {
        return Ok(());
    }

    let target_canonical = canonicalize_existing_or_parent(&repo_plan.worktree_path);
    match worktree_metadata_for_path(repo_plan, target_canonical.as_deref()) {
        // Prune operates on the whole source. Even if Git keeps the locked
        // entry it can discard unrelated registrations before we report failure.
        Ok(Some(metadata)) if force && metadata.lock.is_locked() => Err(Refused(format!(
            "{}: refusing to prune because git worktree metadata is {}",
            repo_plan.name, metadata.lock.description()
        ))),
        Ok(Some(_)) if force => prune_stale_worktree_metadata(repo_plan).map_err(Stale),
        Ok(Some(_)) => Err(Stale(format!(
            "{}: source repo still lists missing worktree metadata for {}; run `git -C {} worktree prune` or retry with `git forest rm --force`",
            repo_plan.name,
            repo_plan.worktree_path.display(),
            repo_plan.source
        ))),
        Ok(None) => Ok(()),
        Err(e) if force => Err(Refused(format!(
            "{}: could not inspect git worktree metadata before missing-worktree cleanup: {}",
            repo_plan.name,
            compact_git_error(&e)
        ))),
        Err(_) => Ok(()),
    }
}

fn prune_stale_worktree_metadata(repo_plan: &RepoRmPlan) -> Result<(), String> {
    worktree::prune_now(&repo_plan.source).map_err(|e| {
        format!(
            "{}: failed to prune stale missing worktree metadata: {}",
            repo_plan.name,
            compact_git_error(&e.to_string())
        )
    })?;

    let target_canonical = canonicalize_existing_or_parent(&repo_plan.worktree_path);
    match worktree_metadata_for_path(repo_plan, target_canonical.as_deref()) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(format!(
            "{}: git worktree metadata still lists missing worktree {} after prune",
            repo_plan.name,
            repo_plan.worktree_path.display()
        )),
        Err(e) => Err(format!(
            "{}: failed to verify stale missing worktree metadata was pruned: {}",
            repo_plan.name,
            compact_git_error(&e)
        )),
    }
}

fn remove_corrupt_worktree_dir(
    repo_plan: &RepoRmPlan,
    git_error: String,
    errors: &mut Vec<CleanupIssue>,
) -> (RmOutcome, bool) {
    let target_canonical = canonicalize_existing_or_parent(&repo_plan.worktree_path);
    match worktree_metadata_for_path(repo_plan, target_canonical.as_deref()) {
        Ok(Some(metadata)) if metadata.lock.is_locked() => {
            let msg = format!(
                "{}: git worktree remove failed: {}; refusing direct removal because git worktree metadata is {}",
                repo_plan.name,
                compact_git_error(&git_error),
                metadata.lock.description()
            );
            errors.push(CleanupIssue::new(
                CleanupIssueCode::WorktreeRefused,
                msg.clone(),
            ));
            return (RmOutcome::Failed { error: msg }, false);
        }
        Ok(_) => {}
        Err(e) => {
            let msg = format!(
                "{}: git worktree remove failed: {}; could not inspect git worktree metadata before direct removal: {}",
                repo_plan.name,
                compact_git_error(&git_error),
                compact_git_error(&e)
            );
            errors.push(CleanupIssue::new(
                CleanupIssueCode::WorktreeMetadataStale,
                msg.clone(),
            ));
            return (RmOutcome::Failed { error: msg }, false);
        }
    }

    if let Err(e) = remove_corrupt_worktree_path(&repo_plan.worktree_path) {
        let msg = format!(
            "{}: git worktree remove failed: {}; direct removal also failed: {}",
            repo_plan.name,
            compact_git_error(&git_error),
            e
        );
        errors.push(CleanupIssue::new(
            CleanupIssueCode::WorktreeRemoveFailed,
            msg.clone(),
        ));
        return (RmOutcome::Failed { error: msg }, false);
    }

    match worktree::prune_now(&repo_plan.source) {
        Ok(()) => {
            match worktree_metadata_for_path(repo_plan, target_canonical.as_deref()) {
                Ok(Some(_)) => {
                    let msg = format!(
                        "{}: removed corrupt worktree directory but git worktree metadata still lists it",
                        repo_plan.name
                    );
                    errors.push(CleanupIssue::new(
                        CleanupIssueCode::WorktreeMetadataStale,
                        msg.clone(),
                    ));
                    return (RmOutcome::Failed { error: msg }, false);
                }
                Ok(None) => {}
                Err(e) => {
                    let msg = format!(
                        "{}: removed corrupt worktree directory but failed to verify git worktree metadata was pruned: {}",
                        repo_plan.name,
                        compact_git_error(&e)
                    );
                    errors.push(CleanupIssue::new(
                        CleanupIssueCode::WorktreeMetadataStale,
                        msg.clone(),
                    ));
                    return (RmOutcome::Failed { error: msg }, false);
                }
            }
            (RmOutcome::Success, true)
        }
        Err(e) => {
            let msg = format!(
                "{}: removed corrupt worktree directory but failed to prune git worktree metadata: {}",
                repo_plan.name,
                compact_git_error(&e.to_string())
            );
            errors.push(CleanupIssue::new(
                CleanupIssueCode::WorktreeMetadataStale,
                msg.clone(),
            ));
            (RmOutcome::Failed { error: msg }, false)
        }
    }
}

fn remove_corrupt_worktree_path(path: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

fn canonicalize_existing_or_parent(path: &Path) -> Option<PathBuf> {
    if path_is_symlink(path) {
        return canonicalize_parent_join_leaf(path);
    }

    if let Ok(path) = path.canonicalize() {
        return Some(path);
    }

    canonicalize_parent_join_leaf(path)
}

fn canonicalize_parent_join_leaf(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?.canonicalize().ok()?;
    let file_name = path.file_name()?;
    Some(parent.join(file_name))
}

fn worktree_path_is_inside_forest(worktree_path: &Path, forest_dir: &Path) -> bool {
    if let (Some(worktree), Ok(forest)) = (
        canonicalize_existing_or_parent(worktree_path),
        forest_dir.canonicalize(),
    ) {
        return worktree
            .strip_prefix(&forest)
            .map(|relative| !path_has_parent_dir(relative))
            .unwrap_or(false);
    }

    if forest_dir.canonicalize().is_ok() {
        if let Ok(relative) = worktree_path.strip_prefix(forest_dir) {
            return !path_has_parent_dir(relative);
        }
    }

    if path_has_parent_dir(worktree_path) || path_has_parent_dir(forest_dir) {
        return false;
    }

    worktree_path
        .strip_prefix(forest_dir)
        .map(|relative| !path_has_parent_dir(relative))
        .unwrap_or(false)
}

fn path_exists_or_symlink(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn path_is_symlink(path: &Path) -> bool {
    path.symlink_metadata()
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

struct WorktreeMetadata {
    lock: WorktreeLock,
}

impl From<WorktreeInventoryLock> for WorktreeLock {
    fn from(lock: WorktreeInventoryLock) -> Self {
        match lock {
            WorktreeInventoryLock::Unlocked => Self::Unlocked,
            WorktreeInventoryLock::Locked { reason } => Self::Locked { reason },
        }
    }
}

fn path_has_parent_dir(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::ParentDir))
}

fn worktree_metadata_for_path(
    repo_plan: &RepoRmPlan,
    target_canonical: Option<&Path>,
) -> Result<Option<WorktreeMetadata>, String> {
    let entries = read_worktree_inventory(&repo_plan.source).map_err(|error| error.to_string())?;
    for entry in entries {
        if worktree_paths_match(&entry.path, &repo_plan.worktree_path, target_canonical) {
            return Ok(Some(WorktreeMetadata {
                lock: entry.lock.into(),
            }));
        }
    }

    Ok(None)
}

fn worktree_paths_match(listed: &Path, target: &Path, target_canonical: Option<&Path>) -> bool {
    if listed == target {
        return true;
    }

    let Some(target_canonical) = target_canonical else {
        return false;
    };

    if listed == target_canonical {
        return true;
    }

    listed
        .canonicalize()
        .map(|listed| listed == target_canonical)
        .unwrap_or(false)
}

pub(super) fn delete_branch(
    repo_plan: &RepoRmPlan,
    force: bool,
    wt_succeeded: bool,
    errors: &mut Vec<CleanupIssue>,
) -> RmOutcome {
    if !wt_succeeded {
        return RmOutcome::Skipped {
            reason: "worktree not removed".to_string(),
        };
    }

    if !repo_plan.branch_created {
        return RmOutcome::Skipped {
            reason: "branch not created by forest".to_string(),
        };
    }

    if !repo_plan.source_exists {
        return RmOutcome::Skipped {
            reason: "source repo missing".to_string(),
        };
    }

    // Branch already gone — nothing to do (idempotent rm)
    let refname = format!("refs/heads/{}", repo_plan.branch);
    if let Ok(false) = crate::git::ref_exists(&repo_plan.source, &refname) {
        return RmOutcome::Skipped {
            reason: "branch already deleted".to_string(),
        };
    }

    if force {
        return match refs::delete_branch(&repo_plan.source, &repo_plan.branch, DeleteMode::Force) {
            Ok(()) => RmOutcome::Success,
            Err(e) => {
                // TOCTOU guard: branch may have been deleted between ref_exists and now
                if let Ok(false) = crate::git::ref_exists(&repo_plan.source, &refname) {
                    return RmOutcome::Skipped {
                        reason: "branch already deleted".to_string(),
                    };
                }
                let msg = format!("{}: git branch -D failed: {}", repo_plan.name, e);
                errors.push(CleanupIssue::new(
                    CleanupIssueCode::BranchDeleteFailed,
                    msg.clone(),
                ));
                RmOutcome::Failed { error: msg }
            }
        };
    }

    // Try safe delete first
    match refs::delete_branch(&repo_plan.source, &repo_plan.branch, DeleteMode::Safe) {
        Ok(()) => RmOutcome::Success,
        Err(original_err) => {
            // TOCTOU guard: branch may have been deleted between ref_exists and now
            if let Ok(false) = crate::git::ref_exists(&repo_plan.source, &refname) {
                return RmOutcome::Skipped {
                    reason: "branch already deleted".to_string(),
                };
            }
            // -d failed — check if the branch was merged via a different mechanism
            // (e.g. fully merged but HEAD isn't on base, or fully pushed to upstream)
            if force_delete_proof(
                &repo_plan.source,
                &repo_plan.branch,
                &repo_plan.base_branch,
                repo_plan.remote.as_deref(),
            )
            .is_some_and(|proof| proof.still_current(&repo_plan.source))
            {
                match refs::delete_branch(&repo_plan.source, &repo_plan.branch, DeleteMode::Force) {
                    Ok(()) => RmOutcome::Success,
                    Err(e) => {
                        let msg = format!("{}: git branch -D failed: {}", repo_plan.name, e);
                        errors.push(CleanupIssue::new(
                            CleanupIssueCode::BranchDeleteFailed,
                            msg.clone(),
                        ));
                        RmOutcome::Failed { error: msg }
                    }
                }
            } else {
                let msg = branch_not_fully_merged_error(repo_plan, Some(&original_err.to_string()));
                errors.push(CleanupIssue::new(
                    CleanupIssueCode::BranchDeleteFailed,
                    msg.clone(),
                ));
                RmOutcome::Failed { error: msg }
            }
        }
    }
}

fn branch_delete_would_succeed_without_force(source: &AbsolutePath, branch: &str) -> bool {
    // `git branch -d` checks the configured upstream when one exists; otherwise
    // it falls back to HEAD. Mirror that read-only so dry-run does not mutate.
    let Ok(Some(row)) = git_status::upstream_row(source, branch) else {
        return false;
    };
    let target = if row.detail.is_empty() {
        refs::head_commit(source)
    } else {
        branch_tip(source, &row.detail)
    };
    target.is_some_and(|tip| refs::is_proven_ancestor(source, &row.id, &tip))
}

/// Even a fully qualified revision can resolve to a tag if the intended ref is absent.
/// Read the exact ref row and give history queries only the commit ID.
fn branch_tip(source: &AbsolutePath, name: &str) -> Option<CommitId> {
    // A custom fetch refspec can store an upstream outside refs/remotes/.
    if !name.starts_with("refs/") || name.starts_with("refs/tags/") {
        return None;
    }
    git_status::comparison_commit(source, name).ok().flatten()
}

struct ForceDeleteProof {
    branch: String,
    tip: CommitId,
    target: String,
    target_tip: CommitId,
}

impl ForceDeleteProof {
    // Keep Git's checked-out branch protection. This narrows the race with
    // other writers but cannot make `git branch -D` an atomic compare-and-delete.
    fn still_current(&self, source: &AbsolutePath) -> bool {
        branch_tip(source, &self.target).as_ref() == Some(&self.target_tip)
            && branch_tip(source, &self.branch).as_ref() == Some(&self.tip)
    }
}

/// After safe deletion fails, accept a merge into the local or remote base,
/// or a configured upstream containing every local commit.
fn force_delete_proof(
    source: &AbsolutePath,
    branch: &str,
    base_branch: &str,
    remote: Option<&str>,
) -> Option<ForceDeleteProof> {
    let row = git_status::upstream_row(source, branch).ok()??;
    let proof = |target, target_tip| ForceDeleteProof {
        branch: format!("refs/heads/{branch}"),
        tip: row.id.clone(),
        target,
        target_tip,
    };
    let merged_into = |target: String| {
        let tip = branch_tip(source, &target)?;
        refs::is_proven_ancestor(source, &row.id, &tip).then(|| proof(target, tip))
    };
    merged_into(format!("refs/heads/{base_branch}"))
        .or_else(|| base_branch_remote_ref(source, base_branch, remote).and_then(merged_into))
        .or_else(|| {
            let tip = branch_tip(source, &row.detail)?;
            refs::has_no_unpushed_commits(source, &row.id, &tip)
                .ok()?
                .then(|| proof(row.detail, tip))
        })
}

fn base_branch_remote_ref(
    source: &AbsolutePath,
    base_branch: &str,
    remote: Option<&str>,
) -> Option<String> {
    if let Some(remote) = remote {
        return Some(format!("refs/remotes/{remote}/{base_branch}"));
    }

    if let Some(row) = git_status::upstream_row(source, base_branch).ok()? {
        if !row.detail.is_empty() {
            return Some(row.detail);
        }
    }

    let mut matching = refs::remote_tracking_refs_for(source, base_branch).ok()?;
    if matching.len() == 1 {
        matching.pop()
    } else {
        None
    }
}

fn remove_forest_dir(forest_dir: &std::path::Path, errors: &mut Vec<CleanupIssue>) -> bool {
    if !forest_dir.exists() {
        return true;
    }

    if path_is_symlink(forest_dir) {
        errors.push(CleanupIssue::new(CleanupIssueCode::ForestRootRefused, format!(
            "forest directory not removed: {} is a symlink\n  hint: inspect and unlink the forest alias manually",
            forest_dir.display()
        )));
        return false;
    }

    let metadata_path = match inspect_forest_dir_for_removal(forest_dir) {
        Ok(metadata_path) => metadata_path,
        Err(error) => {
            errors.push(CleanupIssue::new(
                CleanupIssueCode::ForestDirNotRemoved,
                error,
            ));
            return false;
        }
    };
    let restore_path = metadata_path
        .clone()
        .unwrap_or_else(|| forest_dir.join(META_FILENAME));
    let staged_meta = match metadata_path {
        Some(metadata_path) => match stage_forest_meta(forest_dir, &metadata_path) {
            Ok(staged_meta) => staged_meta,
            Err(error) => {
                errors.push(CleanupIssue::new(
                    CleanupIssueCode::ForestMetadataStagingFailed,
                    error,
                ));
                return false;
            }
        },
        None => None,
    };

    remove_staged_forest_dir(forest_dir, &restore_path, staged_meta, errors)
}

pub(super) fn remove_forest_dir_recursively_preserving_meta(
    forest_dir: &Path,
    errors: &mut Vec<CleanupIssue>,
) -> bool {
    if let Some(error) = current_forest_root_safety_error(forest_dir) {
        errors.push(CleanupIssue::new(
            CleanupIssueCode::ForestRootRefused,
            error,
        ));
        return false;
    }
    if !forest_dir.exists() {
        return true;
    }

    let inspection = match inspect_forest_dir(forest_dir) {
        Ok(inspection) => inspection,
        Err(error) => {
            errors.push(CleanupIssue::new(
                CleanupIssueCode::ForestDirNotRemoved,
                error,
            ));
            return false;
        }
    };
    let Some(metadata_path) = inspection.metadata_path else {
        errors.push(CleanupIssue::new(CleanupIssueCode::ForestDirNotRemoved, format!(
            "forest directory not removed: metadata is missing from {}\n  hint: inspect the directory and restore its metadata before retrying",
            forest_dir.display()
        )));
        return false;
    };
    let staged_meta = match stage_forest_meta(forest_dir, &metadata_path) {
        Ok(staged_meta) => staged_meta,
        Err(error) => {
            errors.push(CleanupIssue::new(
                CleanupIssueCode::ForestMetadataStagingFailed,
                error,
            ));
            return false;
        }
    };

    finish_staged_forest_removal(
        &metadata_path,
        staged_meta,
        std::fs::remove_dir_all(forest_dir),
        errors,
        |error| {
            format!(
                "failed to remove forest directory {}: {}\n  hint: resolve the error and retry reset",
                forest_dir.display(),
                error
            )
        },
    )
}

fn remove_staged_forest_dir(
    forest_dir: &Path,
    meta_path: &Path,
    staged_meta: Option<PathBuf>,
    errors: &mut Vec<CleanupIssue>,
) -> bool {
    finish_staged_forest_removal(
        meta_path,
        staged_meta,
        std::fs::remove_dir(forest_dir),
        errors,
        |error| {
            format!(
                "forest directory not removed (not empty): {}\n  hint: resolve errors above, then rm the directory manually or re-run with --force",
                error
            )
        },
    )
}

fn finish_staged_forest_removal(
    meta_path: &Path,
    staged_meta: Option<PathBuf>,
    removal: std::io::Result<()>,
    errors: &mut Vec<CleanupIssue>,
    removal_error: impl FnOnce(&std::io::Error) -> String,
) -> bool {
    match removal {
        Ok(()) => {
            if let Some(staged_meta) = staged_meta {
                if let Err(error) = std::fs::remove_file(&staged_meta) {
                    errors.push(CleanupIssue::new(
                        CleanupIssueCode::ForestMetadataStagingFailed,
                        format!(
                            "forest directory removed, but failed to remove staged metadata {}: {}",
                            staged_meta.display(),
                            error
                        ),
                    ));
                }
            }
            true
        }
        Err(e) => {
            if let Some(staged_meta) = staged_meta {
                if let Err(restore_error) = std::fs::rename(&staged_meta, meta_path) {
                    errors.push(CleanupIssue::new(CleanupIssueCode::ForestMetadataStagingFailed, format!(
                        "failed to restore forest metadata from {} to {}: {}\n  hint: preserve the staged file and restore it before retrying",
                        staged_meta.display(),
                        meta_path.display(),
                        restore_error
                    )));
                }
            }
            errors.push(CleanupIssue::new(
                CleanupIssueCode::ForestDirNotRemoved,
                removal_error(&e),
            ));
            false
        }
    }
}

fn stage_forest_meta(
    forest_dir: &Path,
    meta_path: &Path,
) -> std::result::Result<Option<PathBuf>, String> {
    match std::fs::symlink_metadata(meta_path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "failed to inspect forest metadata {}: {}",
                meta_path.display(),
                error
            ));
        }
    }

    let parent = forest_dir.parent().ok_or_else(|| {
        format!(
            "failed to stage forest metadata: {} has no parent directory",
            forest_dir.display()
        )
    })?;
    let staged_meta = parent.join(format!("{}{}", STAGED_META_PREFIX, std::process::id()));
    match std::fs::symlink_metadata(&staged_meta) {
        Ok(_) => {
            return Err(format!(
                "failed to stage forest metadata: temporary path already exists: {}\n  hint: inspect and remove or preserve that stale file before retrying",
                staged_meta.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "failed to inspect staged metadata path {}: {}",
                staged_meta.display(),
                error
            ));
        }
    }

    std::fs::rename(meta_path, &staged_meta).map_err(|error| {
        format!(
            "failed to stage forest metadata outside {} before removal: {}\n  hint: ensure the worktree-base parent is writable, then retry",
            forest_dir.display(),
            error
        )
    })?;
    Ok(Some(staged_meta))
}

fn inspect_forest_dir_for_removal(
    forest_dir: &Path,
) -> std::result::Result<Option<PathBuf>, String> {
    let inspection = inspect_forest_dir(forest_dir)?;

    if !inspection.remaining.is_empty() {
        return Err(format!(
            "forest directory not removed (not empty): would still contain {}\n  hint: resolve errors above, then rm the directory manually or re-run with --force",
            inspection.remaining.join(", ")
        ));
    }

    Ok(inspection.metadata_path)
}

struct ForestDirInspection {
    metadata_path: Option<PathBuf>,
    remaining: Vec<String>,
}

fn inspect_forest_dir(forest_dir: &Path) -> std::result::Result<ForestDirInspection, String> {
    let entries = match std::fs::read_dir(forest_dir) {
        Ok(entries) => entries,
        Err(e) => {
            return Err(format!(
                "forest directory not removed (not empty): failed to inspect {}: {}\n  hint: resolve errors above, then rm the directory manually or re-run with --force",
                forest_dir.display(),
                e
            ));
        }
    };

    let mut remaining = Vec::new();
    let mut metadata_paths = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                return Err(format!(
                    "forest directory not removed (not empty): failed to inspect an entry in {}: {}\n  hint: resolve errors above, then rm the directory manually or re-run with --force",
                    forest_dir.display(),
                    e
                ));
            }
        };

        if root_entry_name_matches(&entry.file_name(), META_FILENAME) {
            metadata_paths.push(entry.path());
            continue;
        }

        remaining.push(entry.file_name().to_string_lossy().into_owned());
    }

    if metadata_paths.len() > 1 {
        return Err(format!(
            "forest directory not removed: found multiple entries equivalent to {}\n  hint: inspect and preserve the real forest metadata before retrying",
            META_FILENAME
        ));
    }

    remaining.sort();
    Ok(ForestDirInspection {
        metadata_path: metadata_paths.pop(),
        remaining,
    })
}

// --- Orchestrator ---

/// The dry-run result of a plan made for a dry-run: its paths are checked as execution checks
/// them, then the result is decided from what planning observed.
fn plan_to_dry_run_result(plan: &RmPlan, force: bool) -> RmResult {
    validate_rm_plan_paths(plan);
    let prepared = prepare_rm(plan.clone(), force, true);
    preflight_to_dry_run(prepared.decision, &prepared.plan, &prepared.observation)
}

#[cfg(test)]
pub fn cmd_rm(
    forest_dir: &std::path::Path,
    meta: &ForestMeta,
    force: bool,
    dry_run: bool,
    on_progress: Option<&dyn Fn(RmProgress)>,
) -> Result<RmResult> {
    cmd_rm_with_options(
        forest_dir,
        meta,
        RmOptions::new(force, dry_run),
        on_progress,
    )
}

pub fn cmd_rm_with_options(
    forest_dir: &Path,
    meta: &ForestMeta,
    options: RmOptions,
    on_progress: Option<&dyn Fn(RmProgress)>,
) -> Result<RmResult> {
    let plan = plan_rm_with_options(forest_dir, meta, &options)?;

    if options.dry_run {
        return Ok(plan_to_dry_run_result(&plan, options.force));
    }

    Ok(execute_rm(
        prepare_rm(plan, options.force, false),
        on_progress,
    ))
}

// --- rm --all ---

struct RmAllPlan {
    forest_plans: Vec<RmAllForestPlan>,
}

enum RmAllForestPlan {
    Ready(RmPlan, ForestMeta),
    Rejected {
        forest_name: ForestName,
        forest_dir: PathBuf,
        issue: CleanupIssue,
    },
}

impl RmAllForestPlan {
    fn forest_name(&self) -> &ForestName {
        match self {
            Self::Ready(plan, _) => &plan.forest_name,
            Self::Rejected { forest_name, .. } => forest_name,
        }
    }

    fn result(&self, options: &RmOptions) -> RmResult {
        match self {
            Self::Ready(previous, meta) => {
                match plan_rm_with_options(&previous.forest_dir, meta, options) {
                    Ok(plan) if options.dry_run => plan_to_dry_run_result(&plan, options.force),
                    Ok(plan) => execute_rm(prepare_rm(plan, options.force, false), None),
                    Err(error) => Self::Rejected {
                        forest_name: previous.forest_name.clone(),
                        forest_dir: previous.forest_dir.clone(),
                        issue: CleanupIssue::new(
                            CleanupIssueCode::ForestPlanRejected,
                            error.to_string(),
                        ),
                    }
                    .result(options),
                }
            }
            Self::Rejected {
                forest_name,
                forest_dir,
                issue,
            } => RmResult {
                preflight_blocked: true,
                forest_name: forest_name.clone(),
                forest_dir: forest_dir.clone(),
                dry_run: options.dry_run,
                force: options.force,
                repos: vec![],
                forest_root_cleanup: vec![],
                forest_dir_removed: false,
                errors: vec![issue.clone()],
            },
        }
    }
}

fn plan_rm_all(worktree_bases: &[&Path], options: &RmOptions) -> Result<RmAllPlan> {
    let mut forests = Vec::new();

    for base in worktree_bases {
        forests.extend(discover_forests_with_dirs(base)?);
    }
    let forests = dedupe_discovered_forests(forests);
    if options.require_utf8_json_paths && forests.iter().any(|forest| forest.dir.to_str().is_none())
    {
        bail!(
            "--json refuses forest removal because a forest path is not valid UTF-8\n  hint: rename the forest directory or run without --json"
        );
    }
    let forest_plans = forests
        .into_iter()
        .map(
            |forest| match plan_rm_with_options(&forest.dir, &forest.meta, options) {
                Ok(plan) => RmAllForestPlan::Ready(plan, forest.meta),
                Err(error) => RmAllForestPlan::Rejected {
                    forest_name: forest.meta.name,
                    forest_dir: forest.dir,
                    issue: CleanupIssue::new(
                        CleanupIssueCode::ForestPlanRejected,
                        error.to_string(),
                    ),
                },
            },
        )
        .collect();

    Ok(RmAllPlan { forest_plans })
}

fn execute_rm_all(
    all_plan: &RmAllPlan,
    options: &RmOptions,
    on_progress: Option<&dyn Fn(RmAllProgress)>,
) -> RmAllResult {
    let mut results = Vec::new();
    let total = all_plan.forest_plans.len();

    for forest_plan in &all_plan.forest_plans {
        let forest_name = forest_plan.forest_name();
        if let Some(cb) = &on_progress {
            cb(RmAllProgress::ForestStarting { name: forest_name });
        }

        let result = forest_plan.result(options);

        if let Some(cb) = &on_progress {
            cb(RmAllProgress::ForestDone(forest_name, &result));
        }

        results.push(result);
    }

    let succeeded = results.iter().filter(|r| r.errors.is_empty()).count();
    let failed = total - succeeded;

    RmAllResult {
        dry_run: false,
        force: options.force,
        results,
        total_forests: total,
        succeeded,
        failed,
    }
}

#[cfg(test)]
pub fn cmd_rm_all(
    worktree_bases: &[&Path],
    force: bool,
    dry_run: bool,
    on_progress: Option<&dyn Fn(RmAllProgress)>,
) -> Result<RmAllResult> {
    cmd_rm_all_with_options(worktree_bases, RmOptions::new(force, dry_run), on_progress)
}

pub fn cmd_rm_all_with_options(
    worktree_bases: &[&Path],
    options: RmOptions,
    on_progress: Option<&dyn Fn(RmAllProgress)>,
) -> Result<RmAllResult> {
    let all_plan = plan_rm_all(worktree_bases, &options)?;

    if all_plan.forest_plans.is_empty() {
        bail!("no forests found\n  hint: run `git forest ls` to verify");
    }

    if options.dry_run {
        let results: Vec<RmResult> = all_plan
            .forest_plans
            .iter()
            .map(|plan| plan.result(&options))
            .collect();
        let total = results.len();
        let succeeded = results.iter().filter(|r| r.errors.is_empty()).count();
        return Ok(RmAllResult {
            dry_run: true,
            force: options.force,
            total_forests: total,
            succeeded,
            failed: total - succeeded,
            results,
        });
    }

    Ok(execute_rm_all(&all_plan, &options, on_progress))
}

#[cfg(test)]
mod tests {
    use super::super::branch_state::ActualBranchState;
    use super::*;
    use crate::commands::cmd_ls;
    use crate::commands::cmd_new;
    use crate::commands::NewInputs;
    use crate::config::ResolvedTemplate;
    use crate::forest::{read_meta, write_meta};
    use crate::testutil::{make_meta, make_repo, TestEnv};
    use git_forest_core::meta::ForestMode;
    use git_forest_core::paths::{AbsolutePath, DisposableRootEntry, ForestName, RepoName};
    use git_forest_core::plan::new::ResolvedRepo;
    use git_forest_core::plan::rm::{validate_json_output_paths, ForestRootCleanupKind};

    fn make_new_inputs(name: &str, mode: ForestMode) -> NewInputs {
        NewInputs {
            name: name.to_string(),
            mode,
            branch_override: None,
            repo_branches: vec![],
            no_fetch: true,
            dry_run: false,
        }
    }

    fn switch_forest_worktree_to_main(forest_dir: &Path, meta: &ForestMeta) {
        let source = &meta.repos[0].source;
        crate::git::git(source, &["checkout", "-b", "source-other"]).unwrap();
        crate::git::git(&forest_dir.join("foo-api"), &["checkout", "main"]).unwrap();
    }

    fn newline_worktree_template(env: &TestEnv, repo_names: &[&str]) -> ResolvedTemplate {
        let repos = repo_names
            .iter()
            .map(|name| ResolvedRepo {
                path: env.repo_path(name),
                name: RepoName::new(name.to_string()).unwrap(),
                base_branch: "main".to_string(),
                remote: "origin".to_string(),
            })
            .collect();

        ResolvedTemplate {
            worktree_base: env.worktree_base().join("newline\nbase"),
            base_branch: "main".to_string(),
            feature_branch_template: "testuser/{name}".to_string(),
            disposable_root_entries: vec![],
            repos,
        }
    }

    // --- Plan tests ---

    #[test]
    fn plan_rm_basic() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        env.create_repo_with_remote("foo-web");
        let mut tmpl = env.default_template(&["foo-api", "foo-web"]);
        tmpl.disposable_root_entries = vec![DisposableRootEntry::new(".idea".to_string()).unwrap()];

        let inputs = make_new_inputs("plan-basic", ForestMode::Feature);
        let result = cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = result.forest_dir;
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let plan = plan_rm(&forest_dir, &meta);

        assert_eq!(plan.forest_name.as_str(), "plan-basic");
        assert_eq!(*plan.forest_dir, *forest_dir);
        assert_eq!(plan.repo_plans.len(), 2);
        assert_eq!(plan.repo_plans[0].name.as_str(), "foo-api");
        assert_eq!(plan.repo_plans[1].name.as_str(), "foo-web");
    }

    #[test]
    fn plan_rm_detects_worktree_exists() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("wt-exists", ForestMode::Feature);
        let result = cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = result.forest_dir;
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let plan = plan_rm(&forest_dir, &meta);

        assert!(plan.repo_plans[0].worktree_exists);
    }

    #[test]
    fn plan_rm_detects_worktree_missing() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("wt-missing", ForestMode::Feature);
        let result = cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = result.forest_dir;
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        // Manually delete the worktree directory
        std::fs::remove_dir_all(forest_dir.join("foo-api")).unwrap();

        let plan = plan_rm(&forest_dir, &meta);
        assert!(!plan.repo_plans[0].worktree_exists);
    }

    #[test]
    fn plan_rm_records_branch_created() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        env.create_repo_with_remote("foo-web");
        let tmpl = env.default_template(&["foo-api", "foo-web"]);

        // Review mode with exception: foo-web gets an existing branch (branch_created=false)
        let repo = env.repo_path("foo-web");
        crate::git::git(&repo, &["branch", "sue/fix-dialog"]).unwrap();

        let mut inputs = make_new_inputs("branch-created", ForestMode::Review);
        inputs.repo_branches = vec![("foo-web".to_string(), "sue/fix-dialog".to_string())];
        let result = cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = result.forest_dir;
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let plan = plan_rm(&forest_dir, &meta);

        assert!(plan.repo_plans[0].branch_created); // foo-api: new branch
        assert!(!plan.repo_plans[1].branch_created); // foo-web: existing branch
    }

    // --- Execute tests ---

    #[test]
    fn rm_removes_worktrees() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        env.create_repo_with_remote("foo-web");
        let tmpl = env.default_template(&["foo-api", "foo-web"]);

        let inputs = make_new_inputs("rm-wt", ForestMode::Feature);
        let new_result = cmd_new(inputs, &tmpl).unwrap();
        let forest_dir = new_result.forest_dir.clone();

        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join("foo-web").exists());

        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(!forest_dir.join("foo-api").exists());
        assert!(!forest_dir.join("foo-web").exists());
        assert!(rm_result.errors.is_empty());
    }

    #[test]
    fn rm_deletes_created_branches() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-branch", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-branch");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        // Verify branch exists before rm
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;
        assert!(crate::git::ref_exists(source, &format!("refs/heads/{}", branch)).unwrap());

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        // Branch should be gone
        assert!(!crate::git::ref_exists(source, &format!("refs/heads/{}", branch)).unwrap());
        assert!(matches!(
            rm_result.repos[0].branch_deleted,
            RmOutcome::Success
        ));
    }

    #[test]
    fn rm_skips_uncreated_branches() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        env.create_repo_with_remote("foo-web");
        let tmpl = env.default_template(&["foo-api", "foo-web"]);

        // Create a local branch in foo-web so it's ExistingLocal (branch_created=false)
        let web_repo = env.repo_path("foo-web");
        crate::git::git(&web_repo, &["branch", "sue/fix-dialog"]).unwrap();

        let mut inputs = make_new_inputs("rm-skip-branch", ForestMode::Review);
        inputs.repo_branches = vec![("foo-web".to_string(), "sue/fix-dialog".to_string())];
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-skip-branch");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        // foo-api branch_created=true → Success
        assert!(matches!(
            rm_result.repos[0].branch_deleted,
            RmOutcome::Success
        ));
        // foo-web branch_created=false → Skipped
        assert!(matches!(
            rm_result.repos[1].branch_deleted,
            RmOutcome::Skipped { .. }
        ));
        // The branch should still exist
        assert!(crate::git::ref_exists(&web_repo, "refs/heads/sue/fix-dialog").unwrap());
    }

    #[test]
    fn rm_removes_forest_dir() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-dir", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-dir");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        assert!(forest_dir.exists());
        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(!forest_dir.exists());
        assert!(rm_result.forest_dir_removed);
    }

    #[test]
    fn rm_removes_meta_file() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-meta", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-meta");
        let meta_path = forest_dir.join(META_FILENAME);
        assert!(meta_path.exists());

        let meta = read_meta(&meta_path).unwrap();
        cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(!meta_path.exists());
    }

    #[test]
    fn rm_dirty_repo_blocks_all_removal() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        env.create_repo_with_remote("foo-web");
        let tmpl = env.default_template(&["foo-api", "foo-web"]);

        let inputs = make_new_inputs("rm-dirty-block", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-dirty-block");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        // Make foo-api dirty so preflight blocks removal
        let dirty_file = forest_dir.join("foo-api").join("dirty.txt");
        std::fs::write(&dirty_file, "dirty").unwrap();
        crate::git::git(&forest_dir.join("foo-api"), &["add", "dirty.txt"]).unwrap();
        std::fs::create_dir(forest_dir.join(".idea")).unwrap();
        std::fs::write(forest_dir.join(".idea/workspace.xml"), "incidental").unwrap();

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        // foo-api should fail (dirty)
        assert!(matches!(
            rm_result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        // foo-web should be skipped (blocked by dirty repos), not attempted
        assert!(matches!(
            rm_result.repos[1].worktree_removed,
            RmOutcome::Skipped { .. }
        ));
        assert!(!rm_result.errors.is_empty());
        // Meta file should still exist — forest remains discoverable
        assert!(forest_dir.join(META_FILENAME).exists());
        // Forest directory should still exist
        assert!(forest_dir.exists());
        // Both worktrees should still exist (nothing was touched)
        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join("foo-web").exists());
        assert!(forest_dir.join(".idea/workspace.xml").exists());
        assert!(rm_result.forest_root_cleanup.is_empty());
        assert!(!rm_result.forest_dir_removed);
    }

    #[test]
    fn rm_force_removes_dirty_worktree() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-force-dirty", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-force-dirty");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        // Make it dirty
        let dirty_file = forest_dir.join("foo-api").join("dirty.txt");
        std::fs::write(&dirty_file, "dirty").unwrap();
        crate::git::git(&forest_dir.join("foo-api"), &["add", "dirty.txt"]).unwrap();

        let rm_result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(matches!(
            rm_result.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(!forest_dir.join("foo-api").exists());
    }

    #[test]
    fn rm_force_deletes_unmerged_branch() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-force-unmerged", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-force-unmerged");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        // Add a commit to the worktree branch to make it unmerged
        let wt_dir = forest_dir.join("foo-api");
        crate::git::git(&wt_dir, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&wt_dir, &["config", "user.email", "test@test.com"]).unwrap();
        std::fs::write(wt_dir.join("new-file.txt"), "content").unwrap();
        crate::git::git(&wt_dir, &["add", "new-file.txt"]).unwrap();
        crate::git::git(&wt_dir, &["commit", "-m", "unmerged commit"]).unwrap();

        let rm_result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        // With --force, branch should be deleted even if unmerged
        assert!(matches!(
            rm_result.repos[0].branch_deleted,
            RmOutcome::Success
        ));
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;
        assert!(!crate::git::ref_exists(source, &format!("refs/heads/{}", branch)).unwrap());
    }

    #[test]
    fn rm_missing_worktree_skips_gracefully() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-missing-wt", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-missing-wt");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        // Prune the worktree from git's perspective and delete the directory
        let source = &meta.repos[0].source;
        std::fs::remove_dir_all(forest_dir.join("foo-api")).unwrap();
        crate::git::git(source, &["worktree", "prune"]).unwrap();

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(matches!(
            rm_result.repos[0].worktree_removed,
            RmOutcome::Skipped { .. }
        ));
        assert_eq!(
            rm_result.repos[0].branch_state.expected_branch,
            "testuser/rm-missing-wt"
        );
        assert!(!rm_result.repos[0].branch_state.branch_drift);
        let json = serde_json::to_value(&rm_result).unwrap();
        assert_eq!(
            json["repos"][0]["branch_state"]["actual_type"],
            "missing_worktree"
        );
        assert_eq!(json["repos"][0]["branch_state"]["branch_drift"], false);
        // Branch should still be deleted since worktree was "successfully" handled
        assert!(matches!(
            rm_result.repos[0].branch_deleted,
            RmOutcome::Success
        ));
        assert!(rm_result.errors.is_empty());
    }

    #[test]
    fn rm_source_repo_missing_present_worktree_requires_force() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-src-missing", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-src-missing");
        let mut meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        // Point source to a nonexistent path
        meta.repos[0].source = AbsolutePath::new(PathBuf::from("/nonexistent/repo")).unwrap();

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(matches!(
            rm_result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            rm_result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&rm_result.errors)
            .iter()
            .any(|error| error.contains("source repo missing")));
        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(!rm_result.forest_dir_removed);

        let forced = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(
            forced.errors.is_empty(),
            "unexpected errors: {:?}",
            forced.errors
        );
        assert!(matches!(
            forced.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(
            forced.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "source repo missing"
        ));
        assert!(forced.forest_dir_removed);
        assert!(!forest_dir.exists());
    }

    #[test]
    fn rm_source_repo_missing_unknown_worktree_blocks_without_force() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-src-missing-unknown", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-src-missing-unknown");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = meta.repos[0].source.clone();
        std::fs::remove_dir_all(source.as_ref()).unwrap();

        let result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(matches!(
            result.repos[0].branch_state.actual,
            ActualBranchState::Unknown { .. }
        ));
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("source repo missing")));
        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(!result.forest_dir_removed);

        let retry = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();
        assert!(
            retry.errors.is_empty(),
            "unexpected errors: {:?}",
            retry.errors
        );
        assert!(matches!(
            retry.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(
            retry.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "source repo missing"
        ));
        assert!(retry.forest_dir_removed);
        assert!(!forest_dir.exists());
    }

    // --- cmd_rm / format tests ---

    #[test]
    fn cmd_rm_dry_run_no_changes() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-dry", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-dry");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let rm_result = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(rm_result.dry_run);
        // Everything should still exist
        assert!(forest_dir.exists());
        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
    }

    #[test]
    fn cmd_rm_dry_run_reports_extra_forest_files_prevent_non_force_directory_removal() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-dry-extra-file", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-dry-extra-file");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        std::fs::write(forest_dir.join("notes.txt"), "keep me").unwrap();

        let rm_result = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(rm_result.dry_run);
        assert!(!rm_result.forest_dir_removed);
        assert!(legacy_error_lines(&rm_result.errors)
            .iter()
            .any(|error| error.contains("would still contain notes.txt")));
        assert!(forest_dir.join("notes.txt").exists());
        let human = format_rm_human(&rm_result);
        assert!(human.contains("Would not remove forest directory"));
        assert!(human.contains("notes.txt"));
    }

    #[test]
    fn cmd_rm_preserves_meta_when_extra_forest_files_prevent_non_force_directory_removal() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-extra-file", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-extra-file");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        std::fs::write(forest_dir.join("notes.txt"), "keep me").unwrap();

        let result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(!result.errors.is_empty());
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("would still contain notes.txt")));
        assert!(!result.forest_dir_removed);
        assert!(forest_dir.exists());
        assert!(forest_dir.join("notes.txt").exists());
        assert!(
            forest_dir.join(META_FILENAME).exists(),
            "failed non-force cleanup must leave metadata discoverable"
        );
    }

    #[test]
    fn configured_disposable_root_entry_is_previewed_and_removed() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let mut tmpl = env.default_template(&["foo-api"]);
        tmpl.disposable_root_entries = vec![DisposableRootEntry::new(".idea".to_string()).unwrap()];

        cmd_new(
            make_new_inputs("rm-disposable-entry", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let forest_dir = tmpl.worktree_base.join("rm-disposable-entry");
        std::fs::create_dir(forest_dir.join(".idea")).unwrap();
        std::fs::write(forest_dir.join(".idea/workspace.xml"), "incidental").unwrap();
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let dry_run = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(dry_run.forest_dir_removed);
        assert_eq!(dry_run.forest_root_cleanup.len(), 1);
        assert_eq!(dry_run.forest_root_cleanup[0].path, PathBuf::from(".idea"));
        assert_eq!(
            dry_run.forest_root_cleanup[0].kind,
            ForestRootCleanupKind::DisposableEntry
        );
        assert_eq!(dry_run.forest_root_cleanup[0].removal, RmOutcome::Success);
        assert!(forest_dir.join(".idea/workspace.xml").exists());

        let actual = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(actual.errors.is_empty(), "errors: {:?}", actual.errors);
        assert!(actual.forest_dir_removed);
        assert_eq!(actual.forest_root_cleanup.len(), 1);
        assert!(!forest_dir.exists());
    }

    #[test]
    fn one_off_disposable_root_entry_removes_legacy_residue_without_force() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        cmd_new(
            make_new_inputs("rm-one-off-entry", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let forest_dir = tmpl.worktree_base.join("rm-one-off-entry");
        std::fs::create_dir(forest_dir.join(".idea")).unwrap();
        std::fs::write(forest_dir.join(".idea/workspace.xml"), "incidental").unwrap();
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        assert!(meta.disposable_root_entries.is_empty());

        let ordinary = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();
        assert!(!ordinary.forest_dir_removed);
        assert!(forest_dir.join(".idea/workspace.xml").exists());

        let options = RmOptions {
            additional_disposable_root_entries: vec![
                DisposableRootEntry::new(".idea".to_string()).unwrap()
            ],
            ..RmOptions::new(false, false)
        };
        let actual = cmd_rm_with_options(&forest_dir, &meta, options, None).unwrap();

        assert!(!actual.force);
        assert!(actual.errors.is_empty(), "errors: {:?}", actual.errors);
        assert!(actual.forest_dir_removed);
        assert!(!forest_dir.exists());
    }

    #[test]
    fn force_and_one_off_disposable_entry_are_rejected_together() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);
        cmd_new(
            make_new_inputs("rm-force-entry-conflict", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let forest_dir = tmpl.worktree_base.join("rm-force-entry-conflict");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let options = RmOptions {
            additional_disposable_root_entries: vec![
                DisposableRootEntry::new(".idea".to_string()).unwrap()
            ],
            ..RmOptions::new(true, false)
        };

        let error = cmd_rm_with_options(&forest_dir, &meta, options, None)
            .unwrap_err()
            .to_string();

        assert!(error.contains("cannot be combined"));
        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
    }

    #[test]
    fn repeated_or_snapshotted_one_off_entries_are_rejected() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let mut tmpl = env.default_template(&["foo-api"]);
        tmpl.disposable_root_entries = vec![DisposableRootEntry::new(".idea".to_string()).unwrap()];
        cmd_new(
            make_new_inputs("rm-duplicate-entry", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let forest_dir = tmpl.worktree_base.join("rm-duplicate-entry");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let duplicate = DisposableRootEntry::new(".idea".to_string()).unwrap();

        for additional_disposable_root_entries in [
            vec![duplicate.clone()],
            vec![duplicate.clone(), duplicate.clone()],
        ] {
            let options = RmOptions {
                additional_disposable_root_entries,
                ..RmOptions::new(false, true)
            };
            let error = cmd_rm_with_options(&forest_dir, &meta, options, None)
                .unwrap_err()
                .to_string();
            assert!(error.contains("duplicate disposable root entry"));
        }

        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
    }

    #[test]
    fn metadata_case_alias_is_rejected_before_mutation() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);
        cmd_new(
            make_new_inputs("rm-metadata-alias", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let forest_dir = tmpl.worktree_base.join("rm-metadata-alias");
        let mut meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        meta.disposable_root_entries =
            vec![DisposableRootEntry::new(".FOREST-META.TOML".to_string()).unwrap()];

        let error = cmd_rm(&forest_dir, &meta, false, false, None)
            .unwrap_err()
            .to_string();

        assert!(error.contains("reserved"));
        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
    }

    #[test]
    fn unlisted_dotenv_remains_a_cleanup_blocker() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        cmd_new(
            make_new_inputs("rm-preserve-dotenv", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let forest_dir = tmpl.worktree_base.join("rm-preserve-dotenv");
        std::fs::write(forest_dir.join(".env"), "LOCAL_ONLY=true").unwrap();
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let result = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(!result.forest_dir_removed);
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("would still contain .env")));
        assert!(forest_dir.join(".env").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
    }

    #[test]
    fn force_dry_run_enumerates_unexpected_root_entries() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        cmd_new(
            make_new_inputs("rm-force-preview-root", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let forest_dir = tmpl.worktree_base.join("rm-force-preview-root");
        std::fs::create_dir(forest_dir.join(".idea")).unwrap();
        std::fs::write(forest_dir.join("notes.txt"), "keep").unwrap();
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let result = cmd_rm(&forest_dir, &meta, true, true, None).unwrap();

        assert!(result.forest_dir_removed);
        assert_eq!(
            result
                .forest_root_cleanup
                .iter()
                .map(|cleanup| cleanup.path.clone())
                .collect::<Vec<_>>(),
            vec![PathBuf::from(".idea"), PathBuf::from("notes.txt")]
        );
        assert!(result
            .forest_root_cleanup
            .iter()
            .all(|cleanup| cleanup.kind == ForestRootCleanupKind::Force
                && cleanup.removal == RmOutcome::Success));
        assert!(forest_dir.join(".idea").exists());
        assert!(forest_dir.join("notes.txt").exists());
    }

    #[test]
    fn force_execution_reports_each_root_entry_outcome() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        cmd_new(
            make_new_inputs("rm-force-entry-results", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let forest_dir = tmpl.worktree_base.join("rm-force-entry-results");
        std::fs::create_dir(forest_dir.join(".idea")).unwrap();
        std::fs::write(forest_dir.join("notes.txt"), "discard").unwrap();
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let plan = plan_rm_with_options(&forest_dir, &meta, &RmOptions::new(true, false)).unwrap();
        std::fs::remove_dir(forest_dir.join(".idea")).unwrap();

        let result = execute_rm(prepare_rm(plan.clone(), true, false), None);

        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);
        assert!(result.forest_dir_removed);
        assert_eq!(result.forest_root_cleanup.len(), 2);
        assert!(matches!(
            result.forest_root_cleanup[0].removal,
            RmOutcome::Skipped { .. }
        ));
        assert_eq!(result.forest_root_cleanup[1].removal, RmOutcome::Success);
        assert!(!forest_dir.exists());
    }

    #[test]
    fn force_planning_never_treats_metadata_case_alias_as_residue() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join(".FOREST-META.TOML"), "metadata").unwrap();
        let meta = ForestMeta {
            name: ForestName::new("force-meta-alias".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: ForestMode::Feature,
            disposable_root_entries: vec![],
            repos: vec![],
        };

        let plan = plan_rm_with_options(temp.path(), &meta, &RmOptions::new(true, true)).unwrap();
        let cleanup = root_cleanup_results(&plan, |_| RmOutcome::Success);

        assert!(cleanup.is_empty());
    }

    #[test]
    fn force_treats_lone_case_variant_repo_entry_as_residue_on_case_sensitive_volume() {
        let env = TestEnv::new();
        env.create_repo_with_remote("repo-a");
        let tmpl = env.default_template(&["repo-a"]);

        cmd_new(
            make_new_inputs("force-repo-case-variant", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let forest_dir = tmpl.worktree_base.join("force-repo-case-variant");
        std::fs::rename(forest_dir.join("repo-a"), forest_dir.join("REPO-A")).unwrap();
        if forest_dir.join("repo-a").symlink_metadata().is_ok() {
            return;
        }
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let dry_run = cmd_rm(&forest_dir, &meta, true, true, None).unwrap();

        assert!(dry_run.errors.is_empty(), "errors: {:?}", dry_run.errors);
        assert!(dry_run.forest_dir_removed);
        assert!(dry_run.forest_root_cleanup.iter().any(|cleanup| {
            cleanup.path == Path::new("REPO-A")
                && cleanup.kind == ForestRootCleanupKind::Force
                && cleanup.removal == RmOutcome::Success
        }));

        let actual = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(actual.errors.is_empty(), "errors: {:?}", actual.errors);
        assert!(actual.forest_dir_removed);
        assert!(!forest_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn json_path_validation_rejects_non_utf8_cleanup_action() {
        use std::os::unix::ffi::OsStringExt;

        let invalid_path = PathBuf::from(std::ffi::OsString::from_vec(vec![b'x', 0xff]));
        let root_plan = ForestRootPlan::Ready {
            cleanup_actions: vec![ForestRootCleanupAction::RemoveForceEntry(invalid_path)],
        };

        let error = validate_json_output_paths(Path::new("/tmp/forest"), &root_plan, true)
            .expect_err("non-UTF-8 cleanup paths should be rejected for JSON");

        assert!(error
            .to_string()
            .contains("forest-root entry is not valid UTF-8"));
    }

    #[cfg(unix)]
    #[test]
    fn json_force_rejects_non_utf8_entry_before_mutation_when_supported() {
        use std::os::unix::ffi::OsStringExt;

        let env = TestEnv::new();
        env.create_repo_with_remote("repo-a");
        let tmpl = env.default_template(&["repo-a"]);
        cmd_new(make_new_inputs("json-non-utf8", ForestMode::Feature), &tmpl).unwrap();
        let forest_dir = tmpl.worktree_base.join("json-non-utf8");
        let invalid_name = std::ffi::OsString::from_vec(vec![b'r', b'a', b'w', 0xff]);
        let invalid_entry = forest_dir.join(&invalid_name);
        if std::fs::write(&invalid_entry, "preserve until JSON can represent it").is_err() {
            return;
        }
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let options = RmOptions {
            require_utf8_json_paths: true,
            ..RmOptions::new(true, false)
        };

        let result = cmd_rm_with_options(&forest_dir, &meta, options, None).unwrap();

        assert!(!result.forest_dir_removed);
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("forest-root entry is not valid UTF-8")));
        assert!(forest_dir.exists());
        assert!(forest_dir.join("repo-a").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(invalid_entry.exists());
    }

    #[cfg(unix)]
    #[test]
    fn json_ordinary_rm_rejects_unauthorized_non_utf8_residue_before_mutation_when_supported() {
        use std::os::unix::ffi::OsStringExt;

        let env = TestEnv::new();
        env.create_repo_with_remote("repo-a");
        let tmpl = env.default_template(&["repo-a"]);
        cmd_new(
            make_new_inputs("json-non-utf8-residue", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let forest_dir = tmpl.worktree_base.join("json-non-utf8-residue");
        let invalid_name = std::ffi::OsString::from_vec(vec![b'r', b'a', b'w', 0xfe]);
        let invalid_entry = forest_dir.join(&invalid_name);
        if std::fs::write(&invalid_entry, "unauthorized residue").is_err() {
            return;
        }
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let options = RmOptions {
            require_utf8_json_paths: true,
            ..RmOptions::new(false, false)
        };

        let result = cmd_rm_with_options(&forest_dir, &meta, options, None).unwrap();

        assert!(!result.forest_dir_removed);
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("forest-root entry is not valid UTF-8")));
        assert!(forest_dir.exists());
        assert!(forest_dir.join("repo-a").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(invalid_entry.exists());
    }

    #[test]
    fn ordinary_dry_run_matches_disposable_entry_case_conservatively() {
        let temp = tempfile::tempdir().unwrap();
        let forest_dir = temp.path().join("forest");
        std::fs::create_dir(&forest_dir).unwrap();
        std::fs::write(forest_dir.join(META_FILENAME), "metadata").unwrap();
        std::fs::create_dir(forest_dir.join(".IDEA")).unwrap();
        let meta = ForestMeta {
            name: ForestName::new("dry-run-case-alias".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: ForestMode::Feature,
            disposable_root_entries: vec![DisposableRootEntry::new(".idea".to_string()).unwrap()],
            repos: vec![],
        };
        let plan = plan_rm_with_options(&forest_dir, &meta, &RmOptions::new(false, true)).unwrap();

        let result = plan_to_dry_run_result(&plan, false);

        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);
        assert!(result.forest_dir_removed);
        assert_eq!(result.forest_root_cleanup[0].path, PathBuf::from(".IDEA"));

        let actual = execute_rm(prepare_rm(plan.clone(), false, false), None);

        assert!(actual.errors.is_empty(), "errors: {:?}", actual.errors);
        assert!(actual.forest_dir_removed);
        assert!(!forest_dir.exists());
    }

    #[test]
    fn dry_run_rejects_coexisting_disposable_case_aliases() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join(META_FILENAME), "metadata").unwrap();
        std::fs::create_dir(temp.path().join(".idea")).unwrap();
        if std::fs::create_dir(temp.path().join(".IDEA")).is_err() {
            return;
        }
        let meta = ForestMeta {
            name: ForestName::new("dry-run-disposable-aliases".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: ForestMode::Feature,
            disposable_root_entries: vec![DisposableRootEntry::new(".idea".to_string()).unwrap()],
            repos: vec![],
        };
        let plan = plan_rm_with_options(temp.path(), &meta, &RmOptions::new(false, true)).unwrap();

        let result = plan_to_dry_run_result(&plan, false);

        assert!(!result.forest_dir_removed);
        assert!(result.forest_root_cleanup.is_empty());
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("multiple root entries equivalent to .idea")));
    }

    #[test]
    fn force_dry_run_rejects_coexisting_metadata_case_aliases() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join(META_FILENAME), "metadata").unwrap();
        std::fs::write(temp.path().join(".FOREST-META.TOML"), "alias").unwrap();
        let metadata_alias_count = std::fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| root_entry_name_matches(&entry.file_name(), META_FILENAME))
            .count();
        if metadata_alias_count < 2 {
            return;
        }
        let meta = ForestMeta {
            name: ForestName::new("dry-run-metadata-aliases".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: ForestMode::Feature,
            disposable_root_entries: vec![],
            repos: vec![],
        };
        let plan = plan_rm_with_options(temp.path(), &meta, &RmOptions::new(true, true)).unwrap();

        let result = plan_to_dry_run_result(&plan, true);

        assert!(!result.forest_dir_removed);
        assert!(result.forest_root_cleanup.is_empty());
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("multiple root entries equivalent to .forest-meta.toml")));
    }

    #[test]
    fn final_directory_failure_restores_staged_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let forest_dir = temp.path().join("forest");
        std::fs::create_dir(&forest_dir).unwrap();
        let meta_path = forest_dir.join(META_FILENAME);
        std::fs::write(&meta_path, "recoverable metadata").unwrap();
        let staged_meta = stage_forest_meta(&forest_dir, &meta_path).unwrap();
        let staged_path = staged_meta.clone().unwrap();
        std::fs::write(forest_dir.join("late-entry"), "created after inspection").unwrap();
        let mut errors = Vec::new();

        let removed = remove_staged_forest_dir(&forest_dir, &meta_path, staged_meta, &mut errors);

        assert!(!removed);
        assert_eq!(
            std::fs::read_to_string(&meta_path).unwrap(),
            "recoverable metadata"
        );
        assert!(!staged_path.exists());
        assert!(forest_dir.join("late-entry").exists());
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn final_removal_stages_metadata_by_its_actual_case() {
        let temp = tempfile::tempdir().unwrap();
        let forest_dir = temp.path().join("forest");
        std::fs::create_dir(&forest_dir).unwrap();
        let canonical_meta = forest_dir.join(META_FILENAME);
        let case_alias_meta = forest_dir.join(".FOREST-META.TOML");
        std::fs::write(&canonical_meta, "metadata").unwrap();
        std::fs::rename(&canonical_meta, &case_alias_meta).unwrap();
        let mut errors = Vec::new();

        let removed = remove_forest_dir(&forest_dir, &mut errors);

        assert!(removed, "errors: {:?}", errors);
        assert!(errors.is_empty());
        assert!(!forest_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn force_entry_failure_does_not_hide_later_success() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let blocked = temp.path().join("blocked");
        let removable = temp.path().join("removable");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("sentinel"), "keep").unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::fs::write(&removable, "discard").unwrap();
        let plan = RmPlan {
            forest_name: ForestName::new("force-partial".to_string()).unwrap(),
            forest_dir: temp.path().to_path_buf(),
            repo_plans: vec![],
            root_plan: ForestRootPlan::Ready {
                cleanup_actions: vec![
                    ForestRootCleanupAction::RemoveForceEntry(PathBuf::from("blocked")),
                    ForestRootCleanupAction::RemoveForceEntry(PathBuf::from("removable")),
                ],
            },
            dry_run: None,
        };
        let mut errors = Vec::new();

        let results = execute_forest_root_cleanup(&plan, &mut errors);

        assert!(matches!(results[0].removal, RmOutcome::Failed { .. }));
        assert_eq!(results[1].removal, RmOutcome::Success);
        assert!(!removable.exists());
        assert_eq!(errors.len(), 1);

        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn disposable_symlink_is_unlinked_without_following_external_target() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let mut tmpl = env.default_template(&["foo-api"]);
        tmpl.disposable_root_entries = vec![DisposableRootEntry::new(".idea".to_string()).unwrap()];

        cmd_new(
            make_new_inputs("rm-disposable-symlink", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let forest_dir = tmpl.worktree_base.join("rm-disposable-symlink");
        let external = env.root().join("external-idea");
        std::fs::create_dir(&external).unwrap();
        std::fs::write(external.join("sentinel"), "keep").unwrap();
        std::os::unix::fs::symlink(&external, forest_dir.join(".idea")).unwrap();
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);
        assert!(result.forest_dir_removed);
        assert_eq!(
            std::fs::read_to_string(external.join("sentinel")).unwrap(),
            "keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn disposable_directory_removal_does_not_follow_nested_symlink() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let mut tmpl = env.default_template(&["foo-api"]);
        tmpl.disposable_root_entries = vec![DisposableRootEntry::new(".idea".to_string()).unwrap()];

        cmd_new(
            make_new_inputs("rm-nested-symlink", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let forest_dir = tmpl.worktree_base.join("rm-nested-symlink");
        let external = env.root().join("external-settings");
        std::fs::create_dir(&external).unwrap();
        std::fs::write(external.join("sentinel"), "keep").unwrap();
        std::fs::create_dir(forest_dir.join(".idea")).unwrap();
        std::os::unix::fs::symlink(&external, forest_dir.join(".idea/external")).unwrap();
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);
        assert!(result.forest_dir_removed);
        assert_eq!(
            std::fs::read_to_string(external.join("sentinel")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn disposable_directory_removal_preserves_outside_hard_link() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let mut tmpl = env.default_template(&["foo-api"]);
        tmpl.disposable_root_entries = vec![DisposableRootEntry::new(".idea".to_string()).unwrap()];

        cmd_new(make_new_inputs("rm-hard-link", ForestMode::Feature), &tmpl).unwrap();
        let forest_dir = tmpl.worktree_base.join("rm-hard-link");
        let external = env.root().join("external-file");
        std::fs::write(&external, "keep").unwrap();
        std::fs::create_dir(forest_dir.join(".idea")).unwrap();
        std::fs::hard_link(&external, forest_dir.join(".idea/shared-file")).unwrap();
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(result.errors.is_empty(), "errors: {:?}", result.errors);
        assert!(result.forest_dir_removed);
        assert_eq!(std::fs::read_to_string(external).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn cmd_rm_dry_run_refuses_symlink_forest_before_repo_planning() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-linked-forest-dry-run", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-linked-forest-dry-run");
        let target_parent = tmpl
            .worktree_base
            .as_ref()
            .parent()
            .unwrap()
            .join("linked-targets");
        let target_dir = target_parent.join("rm-linked-forest-dry-run");
        std::fs::create_dir_all(&target_parent).unwrap();
        std::fs::rename(&forest_dir, &target_dir).unwrap();
        std::os::unix::fs::symlink(&target_dir, &forest_dir).unwrap();
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let result = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(result.dry_run);
        assert!(result.repos.is_empty());
        assert!(!result.forest_dir_removed);
        assert!(legacy_error_lines(&result.errors).iter().any(|error| error
            .contains("forest removal refused")
            && error.contains("is a symlink")));
        let human = format_rm_human(&result);
        assert!(human.contains("Removal blocked for forest"));
        assert!(!human.contains("Would remove forest"));
        assert!(forest_dir.symlink_metadata().is_ok());
        assert!(target_dir.join(META_FILENAME).exists());
        assert!(target_dir.join("foo-api").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cmd_rm_refuses_symlink_forest_before_any_mutation() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-linked-forest", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-linked-forest");
        let target_parent = tmpl
            .worktree_base
            .as_ref()
            .parent()
            .unwrap()
            .join("linked-targets");
        let target_dir = target_parent.join("rm-linked-forest");
        std::fs::create_dir_all(&target_parent).unwrap();
        std::fs::rename(&forest_dir, &target_dir).unwrap();
        std::os::unix::fs::symlink(&target_dir, &forest_dir).unwrap();
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(!result.forest_dir_removed);
        assert!(legacy_error_lines(&result.errors).iter().any(|error| error
            .contains("forest removal refused")
            && error.contains("is a symlink")));
        assert!(forest_dir.symlink_metadata().is_ok());
        assert!(target_dir.join("foo-api").exists());
        assert!(
            target_dir.join(META_FILENAME).exists(),
            "refused cleanup must not delete target metadata through a symlink"
        );
        assert!(crate::git::ref_exists(
            &meta.repos[0].source,
            &format!("refs/heads/{}", meta.repos[0].branch)
        )
        .unwrap());

        let forced = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(!forced.forest_dir_removed);
        assert!(forced.repos.is_empty());
        assert!(legacy_error_lines(&forced.errors)
            .iter()
            .any(|error| error.contains("forest removal refused")));
        assert!(forest_dir.symlink_metadata().is_ok());
        assert!(target_dir.join("foo-api").exists());
        assert!(target_dir.join(META_FILENAME).exists());
    }

    #[cfg(unix)]
    #[test]
    fn cmd_rm_dry_run_reports_dangling_symlink_prevents_non_force_directory_removal() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-dry-dangling-symlink", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-dry-dangling-symlink");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let worktree = forest_dir.join("foo-api");
        std::fs::remove_dir_all(&worktree).unwrap();
        crate::git::git(source, &["worktree", "prune", "--expire", "now"]).unwrap();
        std::os::unix::fs::symlink("/missing/target", &worktree).unwrap();

        let rm_result = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(rm_result.dry_run);
        assert!(!rm_result.forest_dir_removed);
        assert!(legacy_error_lines(&rm_result.errors)
            .iter()
            .any(|error| error.contains("branch lookup failed")));
        let human = format_rm_human(&rm_result);
        assert!(human.contains("Would not remove forest directory"));
        assert!(human.contains("branch lookup failed"));
    }

    #[cfg(unix)]
    #[test]
    fn cmd_rm_blocks_dangling_symlink_before_branch_or_meta_removal() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-dangling-symlink", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-dangling-symlink");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");
        std::fs::remove_dir_all(&worktree).unwrap();
        crate::git::git(source, &["worktree", "prune", "--expire", "now"]).unwrap();
        std::os::unix::fs::symlink("/missing/target", &worktree).unwrap();

        let result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(matches!(
            result.repos[0].branch_state.actual,
            ActualBranchState::Unknown { .. }
        ));
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("branch lookup failed")));
        assert!(worktree.symlink_metadata().is_ok());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());
        assert!(!result.forest_dir_removed);
    }

    #[cfg(unix)]
    #[test]
    fn cmd_rm_blocks_repo_symlink_without_following_target() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-symlink-non-force", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-symlink-non-force");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");
        let worktree_arg = worktree.to_string_lossy().into_owned();
        crate::git::git(source, &["worktree", "remove", "--force", &worktree_arg]).unwrap();
        std::os::unix::fs::symlink(source.as_ref(), &worktree).unwrap();

        let result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("worktree path is a symlink")));
        assert!(worktree.symlink_metadata().is_ok());
        assert!(source.exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());
        assert!(!result.forest_dir_removed);
    }

    #[cfg(unix)]
    #[test]
    fn cmd_rm_force_dry_run_reports_repo_symlink_removable() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-symlink-force-dry-run", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-symlink-force-dry-run");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let worktree = forest_dir.join("foo-api");
        let worktree_arg = worktree.to_string_lossy().into_owned();
        crate::git::git(source, &["worktree", "remove", "--force", &worktree_arg]).unwrap();
        std::os::unix::fs::symlink(source.as_ref(), &worktree).unwrap();

        let result = cmd_rm(&forest_dir, &meta, true, true, None).unwrap();

        assert!(
            result.errors.is_empty(),
            "unexpected errors: {:?}",
            result.errors
        );
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(result.repos[0].branch_deleted, RmOutcome::Success));
        assert!(result.forest_dir_removed);
        assert!(worktree.symlink_metadata().is_ok());
        assert!(source.exists());
    }

    #[cfg(unix)]
    #[test]
    fn cmd_rm_force_dry_run_refuses_locked_repo_symlink_metadata() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-locked-symlink-force-dry-run", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-locked-symlink-force-dry-run");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");
        crate::git::git(source, &["worktree", "lock", worktree.to_str().unwrap()]).unwrap();
        std::fs::remove_dir_all(&worktree).unwrap();
        std::os::unix::fs::symlink(source.as_ref(), &worktree).unwrap();

        let result = cmd_rm(&forest_dir, &meta, true, true, None).unwrap();

        assert!(result.dry_run);
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("metadata is locked")));
        assert!(worktree.symlink_metadata().is_ok());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());
        assert!(!result.forest_dir_removed);
    }

    #[cfg(unix)]
    #[test]
    fn cmd_rm_force_refuses_locked_repo_symlink_metadata() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-locked-symlink-force", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-locked-symlink-force");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");
        crate::git::git(source, &["worktree", "lock", worktree.to_str().unwrap()]).unwrap();
        std::fs::remove_dir_all(&worktree).unwrap();
        std::os::unix::fs::symlink(source.as_ref(), &worktree).unwrap();

        let result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("metadata is locked")));
        assert!(worktree.symlink_metadata().is_ok());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());
        assert!(!result.forest_dir_removed);
    }

    #[cfg(unix)]
    #[test]
    fn cmd_rm_force_removes_repo_symlink_without_following_target() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-symlink-force", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-symlink-force");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");
        let worktree_arg = worktree.to_string_lossy().into_owned();
        crate::git::git(source, &["worktree", "remove", "--force", &worktree_arg]).unwrap();
        std::os::unix::fs::symlink(source.as_ref(), &worktree).unwrap();

        let result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(
            result.errors.is_empty(),
            "unexpected errors: {:?}",
            result.errors
        );
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(result.repos[0].branch_deleted, RmOutcome::Success));
        assert!(result.forest_dir_removed);
        assert!(!forest_dir.exists());
        assert!(source.exists());
        assert!(!crate::git::ref_exists(source, &branch_ref).unwrap());
    }

    #[test]
    fn cmd_rm_dry_run_reports_unmerged_branch_failure_without_mutating() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-dry-unmerged", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-dry-unmerged");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;
        let branch_ref = format!("refs/heads/{}", branch);

        let wt_dir = forest_dir.join("foo-api");
        crate::git::git(&wt_dir, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&wt_dir, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(&wt_dir, "local.txt", "local only", "local commit");

        let dry_run = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(dry_run.dry_run);
        assert!(matches!(
            dry_run.repos[0].worktree_removed,
            RmOutcome::Skipped { .. }
        ));
        assert!(
            matches!(dry_run.repos[0].branch_deleted, RmOutcome::Failed { .. }),
            "expected dry-run branch deletion failure, got: {:?}",
            dry_run.repos[0].branch_deleted
        );
        assert!(!dry_run.errors.is_empty());
        assert!(legacy_error_lines(&dry_run.errors)[0].contains("not fully merged"));
        assert!(legacy_error_lines(&dry_run.errors)[0].contains("dry-run could not prove"));
        assert!(!dry_run.forest_dir_removed);

        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());

        let actual = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();
        assert!(
            matches!(actual.repos[0].branch_deleted, RmOutcome::Failed { .. }),
            "expected actual branch deletion failure, got: {:?}",
            actual.repos[0].branch_deleted
        );
        assert!(!actual.errors.is_empty());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());
        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
    }

    #[test]
    fn cmd_rm_dry_run_reports_branch_metadata_drift_without_blocking_recovery() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-drift", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-drift");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;
        let branch_ref = format!("refs/heads/{}", branch);
        switch_forest_worktree_to_main(&forest_dir, &meta);

        let dry_run = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(dry_run.dry_run);
        assert!(dry_run.errors.is_empty());
        assert_eq!(
            dry_run.repos[0].branch_state.expected_branch,
            branch.as_str()
        );
        assert!(dry_run.repos[0].branch_state.branch_drift);
        assert!(matches!(
            &dry_run.repos[0].branch_state.actual,
            ActualBranchState::Branch { actual_branch } if actual_branch == "main"
        ));
        let json = serde_json::to_value(&dry_run).unwrap();
        assert_eq!(
            json["repos"][0]["branch_state"]["expected_branch"],
            "testuser/rm-drift"
        );
        assert_eq!(json["repos"][0]["branch_state"]["actual_type"], "branch");
        assert_eq!(json["repos"][0]["branch_state"]["actual_branch"], "main");
        assert_eq!(json["repos"][0]["branch_state"]["branch_drift"], true);
        assert!(matches!(
            dry_run.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(
            dry_run.repos[0].branch_deleted,
            RmOutcome::Success
        ));
        assert!(forest_dir.join("foo-api").exists());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());

        let human = format_rm_human(&dry_run);
        assert!(human.contains("branch drift"));
        assert!(human.contains("expected testuser/rm-drift"));
        assert!(human.contains("actual main"));

        let actual = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();
        assert!(actual.errors.is_empty());
        assert!(actual.forest_dir_removed);
        assert!(!forest_dir.exists());
        assert!(!crate::git::ref_exists(source, &branch_ref).unwrap());
    }

    #[test]
    fn cmd_rm_dry_run_reports_branch_checked_out_in_source_repo() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-branch-checked-out", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-branch-checked-out");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;
        let worktree = forest_dir.join("foo-api");
        crate::git::git(source, &["checkout", "-b", "source-other"]).unwrap();
        crate::git::git(&worktree, &["checkout", "main"]).unwrap();
        crate::git::git(source, &["checkout", branch]).unwrap();

        let dry_run = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(dry_run.repos[0].branch_state.branch_drift);
        assert!(matches!(
            dry_run.repos[0].worktree_removed,
            RmOutcome::Skipped { .. }
        ));
        assert!(matches!(
            dry_run.repos[0].branch_deleted,
            RmOutcome::Failed { .. }
        ));
        assert!(legacy_error_lines(&dry_run.errors)
            .iter()
            .any(|error| error.contains("checked out")));
        assert!(!dry_run.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_reports_reachable_detached_head_drift_without_blocking_rm() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-detached", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-detached");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let worktree = forest_dir.join("foo-api");
        let head = crate::git::git(&worktree, &["rev-parse", "HEAD"]).unwrap();
        crate::git::git(&worktree, &["checkout", "--detach", "HEAD"]).unwrap();

        let dry_run = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(dry_run.errors.is_empty());
        assert!(dry_run.repos[0].branch_state.branch_drift);
        assert!(matches!(
            &dry_run.repos[0].branch_state.actual,
            ActualBranchState::Detached {
                actual_detached_head
            } if actual_detached_head == &head
        ));
        let json = serde_json::to_value(&dry_run).unwrap();
        assert_eq!(json["repos"][0]["branch_state"]["actual_type"], "detached");
        assert_eq!(
            json["repos"][0]["branch_state"]["actual_detached_head"],
            head
        );
        assert_eq!(json["repos"][0]["branch_state"]["branch_drift"], true);
        assert!(matches!(
            dry_run.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(
            dry_run.repos[0].branch_deleted,
            RmOutcome::Success
        ));
        assert!(forest_dir.join("foo-api").exists());

        let human = format_rm_human(&dry_run);
        assert!(human.contains("branch drift"));
        assert!(human.contains("detached HEAD"));

        let actual = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();
        assert!(actual.errors.is_empty());
        assert!(actual.forest_dir_removed);
        assert!(!forest_dir.exists());
    }

    #[test]
    fn cmd_rm_blocks_unique_detached_head_without_force() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-detached-unique", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-detached-unique");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;
        let branch_ref = format!("refs/heads/{}", branch);
        let worktree = forest_dir.join("foo-api");

        crate::git::git(&worktree, &["checkout", "--detach", "HEAD"]).unwrap();
        crate::git::git(&worktree, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&worktree, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(
            &worktree,
            "detached.txt",
            "unique detached work",
            "detached commit",
        );
        let head = crate::git::git(&worktree, &["rev-parse", "HEAD"]).unwrap();

        let dry_run = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();
        assert!(matches!(
            dry_run.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            dry_run.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(!dry_run.errors.is_empty());
        assert!(legacy_error_lines(&dry_run.errors)[0].contains("detached HEAD"));
        assert!(legacy_error_lines(&dry_run.errors)[0].contains(&head));
        assert!(legacy_error_lines(&dry_run.errors)[0].contains("not reachable"));
        assert!(!dry_run.forest_dir_removed);
        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());

        let actual = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();
        assert!(matches!(
            actual.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            actual.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(!actual.errors.is_empty());
        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());
        assert!(!actual.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_force_removes_unique_detached_head() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-detached-force", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-detached-force");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;
        let branch_ref = format!("refs/heads/{}", branch);
        let worktree = forest_dir.join("foo-api");

        crate::git::git(&worktree, &["checkout", "--detach", "HEAD"]).unwrap();
        crate::git::git(&worktree, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&worktree, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(
            &worktree,
            "detached.txt",
            "unique detached work",
            "detached commit",
        );

        let result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(
            result.errors.is_empty(),
            "unexpected errors: {:?}",
            result.errors
        );
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(result.repos[0].branch_deleted, RmOutcome::Success));
        assert!(result.forest_dir_removed);
        assert!(!forest_dir.exists());
        assert!(!crate::git::ref_exists(source, &branch_ref).unwrap());
    }

    #[test]
    fn cmd_rm_blocks_detached_head_when_source_missing_without_force() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-detached-missing-source", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-detached-missing-source");
        let mut meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let real_source = meta.repos[0].source.clone();
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");

        crate::git::git(&worktree, &["checkout", "--detach", "HEAD"]).unwrap();
        crate::git::git(&worktree, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&worktree, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(
            &worktree,
            "detached.txt",
            "unique detached work",
            "detached commit",
        );
        meta.repos[0].source = AbsolutePath::new(
            tmpl.worktree_base
                .as_ref()
                .join("missing-source")
                .join("foo-api"),
        )
        .unwrap();

        let result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("source repo missing")));
        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(&real_source, &branch_ref).unwrap());
        assert!(!result.forest_dir_removed);

        let retry = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();
        assert!(
            retry.errors.is_empty(),
            "unexpected errors: {:?}",
            retry.errors
        );
        assert!(matches!(
            retry.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(
            retry.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "source repo missing"
        ));
        assert!(retry.forest_dir_removed);
        assert!(!forest_dir.exists());
        assert!(crate::git::ref_exists(&real_source, &branch_ref).unwrap());
    }

    #[test]
    fn cmd_rm_force_removes_source_missing_file_worktree_entry() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-src-missing-file", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-src-missing-file");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = meta.repos[0].source.clone();
        let worktree = forest_dir.join("foo-api");
        std::fs::remove_dir_all(source.as_ref()).unwrap();
        replace_worktree_with_plain_file(&worktree);

        let dry_run = cmd_rm(&forest_dir, &meta, true, true, None).unwrap();
        assert!(
            dry_run.errors.is_empty(),
            "dry-run errors: {:?}",
            dry_run.errors
        );
        assert!(matches!(
            dry_run.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(
            dry_run.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "source repo missing"
        ));

        let result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(
            result.errors.is_empty(),
            "unexpected errors: {:?}",
            result.errors
        );
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "source repo missing"
        ));
        assert!(result.forest_dir_removed);
        assert!(!forest_dir.exists());
    }

    #[test]
    fn cmd_rm_dry_run_reports_branch_lookup_failure_in_human_output() {
        let tmp = tempfile::tempdir().unwrap();
        let forest_dir = tmp.path().join("rm-lookup-error");
        let repo_dir = forest_dir.join("not-git");
        std::fs::create_dir_all(&repo_dir).unwrap();

        let mut repo = make_repo("not-git", "dliv/rm-lookup-error");
        repo.source = AbsolutePath::new(tmp.path().join("missing-source").join("not-git")).unwrap();
        let meta = make_meta(
            "rm-lookup-error",
            chrono::Utc::now(),
            ForestMode::Feature,
            vec![repo],
        );

        let dry_run = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(!dry_run.repos[0].branch_state.branch_drift);
        assert!(matches!(
            &dry_run.repos[0].branch_state.actual,
            ActualBranchState::Unknown { .. }
        ));
        let json = serde_json::to_value(&dry_run).unwrap();
        assert_eq!(json["repos"][0]["branch_state"]["actual_type"], "unknown");
        assert!(json["repos"][0]["branch_state"]["branch_lookup_error"]
            .as_str()
            .unwrap()
            .contains("git rev-parse --show-toplevel failed"));

        let human = format_rm_human(&dry_run);
        assert!(human.contains("branch lookup failed"));
        assert!(human.contains("not-git"));

        let repo_done = format_repo_done(&dry_run.repos[0]);
        assert!(repo_done.contains("branch lookup failed"));
    }

    #[test]
    fn cmd_rm_non_force_blocks_present_non_git_worktree() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-corrupt-non-force", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-corrupt-non-force");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = meta.repos[0].source.clone();
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        replace_worktree_with_plain_dir(&forest_dir.join("foo-api"));

        let result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(matches!(
            result.repos[0].branch_state.actual,
            ActualBranchState::Unknown { .. }
        ));
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("branch lookup failed")));
        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(&source, &branch_ref).unwrap());
        assert!(!result.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_force_recovers_present_non_git_worktree() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-corrupt-force", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-corrupt-force");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        replace_worktree_with_plain_dir(&forest_dir.join("foo-api"));

        let first = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();
        assert!(matches!(
            first.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(forest_dir.join("foo-api").exists());

        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(
            result.errors.is_empty(),
            "unexpected errors: {:?}",
            result.errors
        );
        assert!(matches!(
            result.repos[0].branch_state.actual,
            ActualBranchState::Unknown { .. }
        ));
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(result.repos[0].branch_deleted, RmOutcome::Success));
        assert!(result.forest_dir_removed);
        assert!(!forest_dir.exists());
        assert!(!crate::git::ref_exists(source, &branch_ref).unwrap());
        let worktrees = crate::git::git(source, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(
            !worktrees.contains("rm-corrupt-force"),
            "stale worktree metadata should be pruned: {}",
            worktrees
        );
    }

    #[test]
    fn live_corrupt_fallback_preserves_and_escapes_lock_reason() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);
        cmd_new(
            make_new_inputs("fallback-reason", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let dir = tmpl.worktree_base.join("fallback-reason");
        let meta = read_meta(&dir.join(META_FILENAME)).unwrap();
        let plan = plan_rm(&dir, &meta);
        let worktree = dir.join("foo-api");
        crate::git::git(
            &meta.repos[0].source,
            &[
                "worktree",
                "lock",
                "--reason",
                "stop\n  hint: not advice\t\u{1b}[31m",
                worktree.to_str().unwrap(),
            ],
        )
        .unwrap();
        replace_worktree_with_plain_dir(&worktree);
        let mut errors = Vec::new();
        let (outcome, removed) = remove_corrupt_worktree_dir(
            &plan.repo_plans[0],
            "fixture git removal failure".to_string(),
            &mut errors,
        );
        assert!(!removed);
        assert!(matches!(outcome, RmOutcome::Failed { .. }));
        assert!(worktree.exists());
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code, CleanupIssueCode::WorktreeRefused);
        assert_eq!(errors[0].hint, None);
        assert!(errors[0]
            .message
            .contains("stop\\n  hint: not advice\\t\\u{1b}[31m"));
        assert!(!errors[0].message.contains('\n'));
    }

    #[test]
    fn duplicate_worktree_paths_keep_git_order_for_reporting_and_removal() {
        use git_forest_core::plan::lock_state::WorktreeLockState;

        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);
        cmd_new(make_new_inputs("duplicate", ForestMode::Feature), &tmpl).unwrap();
        let dir = tmpl.worktree_base.join("duplicate");
        let meta = read_meta(&dir.join(META_FILENAME)).unwrap();
        let plan = plan_rm(&dir, &meta);
        let repo = &plan.repo_plans[0];
        let worktree = &repo.worktree_path;
        let canonical = worktree.canonicalize().unwrap();

        let admin = crate::git::git(worktree, &["rev-parse", "--absolute-git-dir"]).unwrap();
        let admin = Path::new(&admin);
        let duplicate = admin.parent().unwrap().join("duplicate-registration");
        std::fs::create_dir(&duplicate).unwrap();
        for name in ["HEAD", "commondir", "gitdir"] {
            std::fs::copy(admin.join(name), duplicate.join(name)).unwrap();
        }
        std::fs::write(duplicate.join("locked"), "").unwrap();

        // Read the actual order from Git because the registration names do not determine it.
        let listing =
            crate::git::git(&repo.source, &["worktree", "list", "--porcelain", "-z"]).unwrap();
        let matches_target = |path: &Path| path.canonicalize().ok().as_ref() == Some(&canonical);
        let expected: Vec<_> = listing
            .split("\0\0")
            .filter_map(|record| {
                let (path, fields) = record.strip_prefix("worktree ")?.split_once('\0')?;
                matches_target(Path::new(path)).then(|| fields.split('\0').any(|f| f == "locked"))
            })
            .collect();
        assert!(matches!(expected.as_slice(), [true, false] | [false, true]));

        let entries = read_worktree_inventory(&repo.source).unwrap();
        let actual: Vec<_> = entries
            .iter()
            .filter(|entry| matches_target(&entry.path))
            .map(|entry| matches!(entry.lock, WorktreeInventoryLock::Locked { reason: None }))
            .collect();
        assert_eq!(actual, expected);

        let expected_report = if expected[1] {
            WorktreeLockState::Locked { reason: None }
        } else {
            WorktreeLockState::Unlocked
        };
        assert_eq!(
            crate::lock_state::read_lock_state(&repo.source, worktree),
            expected_report
        );
        let live = worktree_metadata_for_path(repo, Some(&canonical))
            .unwrap()
            .unwrap();
        assert_eq!(live.lock.is_locked(), expected[0]);
    }

    #[test]
    fn post_preflight_lock_blocks_live_corrupt_worktree_fallback() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);
        cmd_new(make_new_inputs("late-lock", ForestMode::Feature), &tmpl).unwrap();
        let dir = tmpl.worktree_base.join("late-lock");
        let meta_path = dir.join(META_FILENAME);
        let meta = read_meta(&meta_path).unwrap();
        let worktree = dir.join("foo-api");
        replace_worktree_with_plain_dir(&worktree);

        let result = cmd_rm(
            &dir,
            &meta,
            true,
            false,
            Some(&|progress| {
                if let RmProgress::RepoStarting { .. } = progress {
                    crate::git::git(
                        &meta.repos[0].source,
                        &["worktree", "lock", worktree.to_str().unwrap()],
                    )
                    .unwrap();
                }
            }),
        )
        .unwrap();
        assert!(!result.preflight_blocked);
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(
            result.errors.iter().any(|issue| {
                issue.code == CleanupIssueCode::WorktreeRefused
                    && issue.message.contains("git worktree metadata is locked")
            }),
            "{:?}",
            result.errors
        );
        assert!(worktree.join("README.txt").is_file());
        assert!(meta_path.is_file());
    }

    #[test]
    fn cmd_rm_force_refuses_locked_corrupt_worktree_metadata() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-corrupt-locked", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-corrupt-locked");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");

        crate::git::git(source, &["worktree", "lock", worktree.to_str().unwrap()]).unwrap();
        replace_worktree_with_plain_dir(&worktree);

        let result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(matches!(
            result.repos[0].branch_state.actual,
            ActualBranchState::Unknown { .. }
        ));
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("metadata is locked")));
        let human = format_rm_human(&result);
        assert!(
            !human
                .lines()
                .any(|line| line.trim_start().starts_with("stderr:")),
            "rm human output should keep git diagnostics indented and single-line: {}",
            human
        );
        assert!(worktree.exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());
        assert!(!result.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_force_dry_run_reports_locked_corrupt_worktree_metadata_failure() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-corrupt-locked-dry-run", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-corrupt-locked-dry-run");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");

        crate::git::git(source, &["worktree", "lock", worktree.to_str().unwrap()]).unwrap();
        replace_worktree_with_plain_dir(&worktree);

        let result = cmd_rm(&forest_dir, &meta, true, true, None).unwrap();

        assert!(result.dry_run);
        assert!(matches!(
            result.repos[0].branch_state.actual,
            ActualBranchState::Unknown { .. }
        ));
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("metadata is locked")));
        assert!(worktree.exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());
        assert!(!result.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_dry_run_matches_actual_with_newline_worktree_base() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = newline_worktree_template(&env, &["foo-api"]);

        let inputs = make_new_inputs("rm-newline-base", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-newline-base");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let dry_run = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(
            dry_run.errors.is_empty(),
            "dry-run should parse newline paths in worktree metadata: {:?}",
            dry_run.errors
        );
        assert!(matches!(
            dry_run.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(
            dry_run.repos[0].branch_deleted,
            RmOutcome::Success
        ));
        assert!(dry_run.forest_dir_removed);
        assert!(forest_dir.exists());

        let result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(
            result.errors.is_empty(),
            "actual rm should still succeed: {:?}",
            result.errors
        );
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(result.repos[0].branch_deleted, RmOutcome::Success));
        assert!(result.forest_dir_removed);
        assert!(!forest_dir.exists());
    }

    #[test]
    fn cmd_rm_force_refuses_locked_corrupt_worktree_metadata_with_newline_base() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = newline_worktree_template(&env, &["foo-api"]);

        let inputs = make_new_inputs("rm-newline-locked-corrupt", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-newline-locked-corrupt");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");

        crate::git::git(source, &["worktree", "lock", worktree.to_str().unwrap()]).unwrap();
        replace_worktree_with_plain_dir(&worktree);

        let result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(matches!(
            result.repos[0].branch_state.actual,
            ActualBranchState::Unknown { .. }
        ));
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("metadata is locked")));
        assert!(worktree.exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());
        assert!(!result.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_force_dry_run_reports_locked_valid_worktree_metadata_failure() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-locked-valid-dry-run", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-locked-valid-dry-run");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");

        crate::git::git(source, &["worktree", "lock", worktree.to_str().unwrap()]).unwrap();

        let result = cmd_rm(&forest_dir, &meta, true, true, None).unwrap();

        assert!(result.dry_run);
        assert!(matches!(
            result.repos[0].branch_state.actual,
            ActualBranchState::Branch { .. }
        ));
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("metadata is locked")));
        assert!(worktree.exists());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());
        assert!(!result.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_force_dry_run_reports_invalid_source_before_corrupt_direct_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let forest_dir = tmp.path().join("rm-invalid-source-dry-run");
        let repo_dir = forest_dir.join("not-git");
        let source_dir = tmp.path().join("plain-source");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(repo_dir.join("README.txt"), "not a git worktree").unwrap();

        let mut repo = make_repo("not-git", "dliv/rm-invalid-source-dry-run");
        repo.source = AbsolutePath::new(source_dir).unwrap();
        let meta = make_meta(
            "rm-invalid-source-dry-run",
            chrono::Utc::now(),
            ForestMode::Feature,
            vec![repo],
        );

        let result = cmd_rm(&forest_dir, &meta, true, true, None).unwrap();

        assert!(result.dry_run);
        assert!(matches!(
            result.repos[0].branch_state.actual,
            ActualBranchState::Unknown { .. }
        ));
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("could not inspect git worktree metadata")));
        assert!(repo_dir.exists());
        assert!(!result.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_force_refuses_invalid_source_before_corrupt_direct_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let forest_dir = tmp.path().join("rm-invalid-source");
        let repo_dir = forest_dir.join("not-git");
        let source_dir = tmp.path().join("plain-source");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(repo_dir.join("README.txt"), "not a git worktree").unwrap();

        let mut repo = make_repo("not-git", "dliv/rm-invalid-source");
        repo.source = AbsolutePath::new(source_dir).unwrap();
        let meta = make_meta(
            "rm-invalid-source",
            chrono::Utc::now(),
            ForestMode::Feature,
            vec![repo],
        );

        let result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(matches!(
            result.repos[0].branch_state.actual,
            ActualBranchState::Unknown { .. }
        ));
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("could not inspect git worktree metadata")));
        assert!(repo_dir.exists());
        assert!(forest_dir.exists());
        assert!(!result.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_force_refuses_invalid_source_for_missing_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let forest_dir = tmp.path().join("rm-invalid-source-missing");
        let source_dir = tmp.path().join("plain-source");
        std::fs::create_dir_all(&forest_dir).unwrap();
        std::fs::create_dir_all(&source_dir).unwrap();

        let mut repo = make_repo("missing-repo", "dliv/rm-invalid-source-missing");
        repo.source = AbsolutePath::new(source_dir).unwrap();
        let meta = make_meta(
            "rm-invalid-source-missing",
            chrono::Utc::now(),
            ForestMode::Feature,
            vec![repo],
        );
        write_meta(&meta, &forest_dir.join(META_FILENAME)).unwrap();

        let result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("not a git repository")));
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(!result.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_dry_run_reports_stale_metadata_for_missing_worktree() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-stale-missing-dry-run", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-stale-missing-dry-run");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");
        assert!(meta.repos[0].branch_created);
        std::fs::remove_dir_all(&worktree).unwrap();
        let worktrees = crate::git::git(source, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(
            worktrees.contains(&format!("branch {}", branch_ref)),
            "expected stale metadata for {} in:\n{}",
            branch_ref,
            worktrees
        );

        let result = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(result.dry_run);
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("still lists missing worktree metadata")));
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(!result.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_force_prunes_stale_metadata_for_missing_worktree() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-stale-missing-force", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-stale-missing-force");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");
        std::fs::remove_dir_all(&worktree).unwrap();

        let result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(
            result.errors.is_empty(),
            "unexpected errors: {:?}",
            result.errors
        );
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Skipped { ref reason } if reason == "worktree already missing"
        ));
        assert!(matches!(result.repos[0].branch_deleted, RmOutcome::Success));
        assert!(result.forest_dir_removed);
        assert!(!forest_dir.exists());
        assert!(!crate::git::ref_exists(source, &branch_ref).unwrap());
        let worktrees = crate::git::git(source, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(
            !worktrees.contains("rm-stale-missing-force"),
            "stale worktree metadata should be pruned: {}",
            worktrees
        );
    }

    #[test]
    fn cmd_rm_dry_run_reports_checked_out_source_branch_after_missing_worktree_pruned() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-missing-checked-out", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-missing-checked-out");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;
        let worktree = forest_dir.join("foo-api");
        std::fs::remove_dir_all(&worktree).unwrap();
        crate::git::git(source, &["worktree", "prune", "--expire", "now"]).unwrap();
        crate::git::git(source, &["checkout", branch]).unwrap();

        let result = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Skipped { ref reason } if reason == "worktree already missing"
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Failed { .. }
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("checked out")));
        assert!(!result.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_reports_stale_missing_worktree_metadata_for_uncreated_branch() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-stale-uncreated", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-stale-uncreated");
        let mut meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        meta.repos[0].branch_created = false;
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");
        std::fs::remove_dir_all(&worktree).unwrap();

        let dry_run = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();
        assert!(matches!(
            dry_run.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(legacy_error_lines(&dry_run.errors)
            .iter()
            .any(|error| error.contains("still lists missing worktree metadata")));

        let result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(matches!(
            result.repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "worktree not removed"
        ));
        assert!(legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("still lists missing worktree metadata")));
        assert!(crate::git::ref_exists(source, &branch_ref).unwrap());
        assert!(forest_dir.join(META_FILENAME).exists());
        assert!(!result.forest_dir_removed);
    }

    #[test]
    fn cmd_rm_force_recovers_file_at_corrupt_worktree_path() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-corrupt-file-force", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-corrupt-file-force");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch_ref = format!("refs/heads/{}", meta.repos[0].branch);
        let worktree = forest_dir.join("foo-api");
        replace_worktree_with_plain_file(&worktree);

        let dry_run = cmd_rm(&forest_dir, &meta, true, true, None).unwrap();
        assert!(
            dry_run.errors.is_empty(),
            "dry-run errors: {:?}",
            dry_run.errors
        );
        assert!(matches!(
            dry_run.repos[0].worktree_removed,
            RmOutcome::Success
        ));

        let result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(
            result.errors.is_empty(),
            "unexpected errors: {:?}",
            result.errors
        );
        assert!(matches!(
            result.repos[0].branch_state.actual,
            ActualBranchState::Unknown { .. }
        ));
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(result.repos[0].branch_deleted, RmOutcome::Success));
        assert!(result.forest_dir_removed);
        assert!(!forest_dir.exists());
        assert!(!crate::git::ref_exists(source, &branch_ref).unwrap());
    }

    #[test]
    fn cmd_rm_reports_branch_lookup_failure_in_dirty_preflight_progress() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        env.create_repo_with_remote("foo-web");
        let tmpl = env.default_template(&["foo-api", "foo-web"]);

        let inputs = make_new_inputs("rm-dirty-lookup", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-dirty-lookup");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        std::fs::write(forest_dir.join("foo-api").join("dirty.txt"), "dirty").unwrap();
        crate::git::git(&forest_dir.join("foo-api"), &["add", "dirty.txt"]).unwrap();

        let lookup_error_repo = forest_dir.join("foo-web");
        std::fs::remove_dir_all(&lookup_error_repo).unwrap();
        std::fs::create_dir_all(&lookup_error_repo).unwrap();

        let progress_lines = std::cell::RefCell::new(Vec::new());
        let result = cmd_rm(
            &forest_dir,
            &meta,
            false,
            false,
            Some(&|progress| match progress {
                RmProgress::RepoStarting { name } => {
                    progress_lines
                        .borrow_mut()
                        .push(format!("{}: starting", name));
                }
                RmProgress::RepoDone(repo) => {
                    progress_lines.borrow_mut().push(format!(
                        "{}: {}",
                        repo.name,
                        format_repo_done(repo)
                    ));
                }
            }),
        )
        .unwrap();

        assert!(!result.errors.is_empty());
        let lookup_error_result = result
            .repos
            .iter()
            .find(|repo| repo.name.as_str() == "foo-web")
            .unwrap();
        assert!(matches!(
            &lookup_error_result.branch_state.actual,
            ActualBranchState::Unknown { .. }
        ));

        let progress_lines = progress_lines.borrow();
        assert!(
            progress_lines
                .iter()
                .any(|line| line.contains("foo-web") && line.contains("branch lookup failed")),
            "progress lines should include foo-web branch lookup failure: {:?}",
            *progress_lines
        );
    }

    #[test]
    fn cmd_rm_returns_result() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-result", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-result");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert_eq!(rm_result.forest_name.as_str(), "rm-result");
        assert!(!rm_result.dry_run);
        assert!(!rm_result.force);
        assert!(rm_result.forest_dir_removed);
        assert!(rm_result.errors.is_empty());
        assert_eq!(rm_result.repos.len(), 1);
    }

    #[test]
    fn format_rm_human_success() {
        let result = RmResult {
            preflight_blocked: false,
            forest_name: ForestName::new("test-forest".to_string()).unwrap(),
            forest_dir: PathBuf::from("/tmp/worktrees/test-forest"),
            dry_run: false,
            force: false,
            repos: vec![
                RepoRmResult {
                    name: RepoName::new("foo-api".to_string()).unwrap(),
                    branch_state: WorktreeBranchState::missing_worktree("dliv/test-forest"),
                    worktree_removed: RmOutcome::Success,
                    branch_deleted: RmOutcome::Success,
                },
                RepoRmResult {
                    name: RepoName::new("foo-web".to_string()).unwrap(),
                    branch_state: WorktreeBranchState::missing_worktree("dliv/test-forest"),
                    worktree_removed: RmOutcome::Success,
                    branch_deleted: RmOutcome::Skipped {
                        reason: "branch not created by forest".to_string(),
                    },
                },
            ],
            forest_root_cleanup: vec![],
            forest_dir_removed: true,
            errors: vec![],
        };

        let output = format_rm_human(&result);
        assert!(output.contains("Removed forest"));
        assert!(output.contains("foo-api"));
        assert!(output.contains("worktree removed"));
        assert!(output.contains("branch deleted"));
        assert!(output.contains("branch not ours"));
        assert!(output.contains("Forest directory removed"));
    }

    #[test]
    fn format_rm_human_dry_run() {
        let result = RmResult {
            preflight_blocked: false,
            forest_name: ForestName::new("test-forest".to_string()).unwrap(),
            forest_dir: PathBuf::from("/tmp/worktrees/test-forest"),
            dry_run: true,
            force: false,
            repos: vec![RepoRmResult {
                name: RepoName::new("foo-api".to_string()).unwrap(),
                branch_state: WorktreeBranchState::missing_worktree("dliv/test-forest"),
                worktree_removed: RmOutcome::Success,
                branch_deleted: RmOutcome::Success,
            }],
            forest_root_cleanup: vec![],
            forest_dir_removed: true,
            errors: vec![],
        };

        let output = format_rm_human(&result);
        assert!(output.contains("Dry run"));
        assert!(output.contains("Would remove forest"));
        assert!(output.contains("remove worktree"));
        assert!(output.contains("delete branch"));
    }

    #[test]
    fn format_rm_human_with_errors() {
        let result = RmResult {
            preflight_blocked: false,
            forest_name: ForestName::new("test-forest".to_string()).unwrap(),
            forest_dir: PathBuf::from("/tmp/worktrees/test-forest"),
            dry_run: false,
            force: false,
            repos: vec![RepoRmResult {
                name: RepoName::new("foo-api".to_string()).unwrap(),
                branch_state: WorktreeBranchState::missing_worktree("dliv/test-forest"),
                worktree_removed: RmOutcome::Failed {
                    error: "git worktree remove failed".to_string(),
                },
                branch_deleted: RmOutcome::Skipped {
                    reason: "worktree still exists, cannot delete branch".to_string(),
                },
            }],
            forest_root_cleanup: vec![],
            forest_dir_removed: false,
            errors: vec![CleanupIssue::new(
                CleanupIssueCode::WorktreeRemoveFailed,
                "foo-api: git worktree remove failed".to_string(),
            )],
        };

        let output = format_rm_human(&result);
        assert!(output.contains("with errors"));
        // Failed live removal may already have deleted a corrupt path before prune failed.
        assert!(!output.contains("Removal blocked"));
        assert!(!format_rm_summary(&result).contains("no changes made"));
        assert!(serde_json::to_value(&result)
            .unwrap()
            .get("preflight_blocked")
            .is_none());
        assert!(output.contains("worktree FAILED"));
        assert!(output.contains("Errors:"));
    }

    // --- Round-trip test ---

    #[test]
    fn new_then_rm_then_ls_empty() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        // Create
        let inputs = make_new_inputs("roundtrip", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let ls1 = cmd_ls(&[tmpl.worktree_base.as_ref()], chrono::Utc::now()).unwrap();
        assert_eq!(ls1.forests.len(), 1);

        // Remove
        let forest_dir = tmpl.worktree_base.join("roundtrip");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();
        assert!(rm_result.errors.is_empty());

        // ls should show empty
        let ls2 = cmd_ls(&[tmpl.worktree_base.as_ref()], chrono::Utc::now()).unwrap();
        assert_eq!(ls2.forests.len(), 0);
    }

    // --- Branch deletion fallback tests ---

    /// Helper: commit a file in a git directory.
    fn commit_file(dir: &std::path::Path, filename: &str, content: &str, message: &str) {
        std::fs::write(dir.join(filename), content).unwrap();
        crate::git::git(dir, &["add", filename]).unwrap();
        crate::git::git(dir, &["commit", "-m", message]).unwrap();
    }

    fn replace_worktree_with_plain_dir(worktree: &std::path::Path) {
        std::fs::remove_dir_all(worktree).unwrap();
        std::fs::create_dir_all(worktree).unwrap();
        std::fs::write(worktree.join("README.txt"), "not a git worktree").unwrap();
    }

    fn replace_worktree_with_plain_file(worktree: &std::path::Path) {
        std::fs::remove_dir_all(worktree).unwrap();
        std::fs::write(worktree, "not a directory").unwrap();
    }

    #[test]
    fn missing_upstream_cannot_be_supplied_by_a_shadow_tag() {
        let env = TestEnv::new();
        let source = env.create_repo_with_remote("foo-api");
        let git = |args: &[&str]| crate::git::git(&source, args).unwrap();
        git(&["checkout", "-b", "topic"]);
        commit_file(&source, "feature.txt", "local", "feature");
        git(&["checkout", "main"]);
        git(&["config", "branch.topic.remote", "origin"]);
        git(&["config", "branch.topic.merge", "refs/heads/topic"]);
        git(&["tag", "refs/remotes/origin/topic", "topic"]);
        assert!(!branch_delete_would_succeed_without_force(&source, "topic"));
        assert!(force_delete_proof(&source, "topic", "main", None).is_none());
    }

    #[test]
    fn force_delete_follows_exact_custom_upstream_but_never_a_tag() {
        let env = TestEnv::new();
        let source = env.create_repo_with_remote("foo-api");
        let git = |args: &[&str]| crate::git::git(&source, args).unwrap();
        git(&["checkout", "-b", "topic"]);
        commit_file(&source, "feature.txt", "pushed", "feature");
        git(&["checkout", "main"]);
        git(&["config", "branch.topic.remote", "origin"]);
        git(&["config", "branch.topic.merge", "refs/heads/topic"]);
        for (prefix, allowed) in [("refs/custom/origin", true), ("refs/tags", false)] {
            git(&[
                "config",
                "remote.origin.fetch",
                &format!("+refs/heads/*:{prefix}/*"),
            ]);
            git(&["update-ref", &format!("{prefix}/topic"), "refs/heads/topic"]);
            assert_eq!(
                branch_delete_would_succeed_without_force(&source, "topic"),
                allowed
            );
            assert_eq!(
                force_delete_proof(&source, "topic", "main", Some("origin")).is_some(),
                allowed
            );
        }
    }

    #[test]
    fn force_delete_proof_expires_when_either_tip_moves() {
        let env = TestEnv::new();
        let source = env.create_repo_with_remote("foo-api");
        let git = |args: &[&str]| crate::git::git(&source, args).unwrap();
        git(&["branch", "topic"]);
        let proof = force_delete_proof(&source, "topic", "main", None).unwrap();
        assert!(proof.still_current(&source));
        commit_file(&source, "base.txt", "update", "advance base");
        assert!(!proof.still_current(&source));
        let refreshed = force_delete_proof(&source, "topic", "main", None).unwrap();
        assert!(refreshed.still_current(&source));
        git(&["checkout", "topic"]);
        commit_file(&source, "local.txt", "unmerged", "advance topic");
        git(&["checkout", "main"]);
        assert!(!refreshed.still_current(&source));
    }

    #[test]
    fn force_delete_fallback_requires_evidence_for_local_only_commits() {
        let env = TestEnv::new();
        let source = env.create_repo_with_remote("foo-api");
        let git = |args: &[&str]| crate::git::git(&source, args).unwrap();
        let safe = || force_delete_proof(&source, "topic", "main", None).is_some();

        // Exercise the fallback directly. Ordinary branch deletion can succeed
        // on its own when the topic is fully pushed.
        git(&["checkout", "-b", "topic"]);
        commit_file(&source, "feature.txt", "pushed", "feature");
        git(&["push", "-u", "origin", "topic"]);
        assert!(safe());
        commit_file(&source, "feature.txt", "local", "follow-up");
        assert!(!safe());

        // Legacy metadata has no recorded remote. A single matching remote
        // base is usable until a second one makes the choice ambiguous.
        git(&["update-ref", "refs/remotes/origin/main", "topic"]);
        assert!(safe());
        assert!(force_delete_proof(&source, "topic", "main", Some("missing")).is_none());
        git(&["update-ref", "refs/remotes/other/main", "main"]);
        assert!(!safe());
        git(&["branch", "--set-upstream-to=origin/main", "main"]);
        assert!(safe());
    }

    #[test]
    fn rm_fully_pushed_branch_succeeds_via_upstream_check() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-pushed", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-pushed");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;

        // Add a commit to the feature branch and push it
        let wt_dir = forest_dir.join("foo-api");
        crate::git::git(&wt_dir, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&wt_dir, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(&wt_dir, "feature.txt", "feature work", "feat: add feature");
        crate::git::git(&wt_dir, &["push", "-u", "origin", branch]).unwrap();

        // Git can delete this branch against its upstream even when HEAD is behind.
        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(
            matches!(rm_result.repos[0].branch_deleted, RmOutcome::Success),
            "expected Success, got: {:?}",
            rm_result.repos[0].branch_deleted
        );
        assert!(!crate::git::ref_exists(source, &format!("refs/heads/{}", branch)).unwrap());
        assert!(rm_result.errors.is_empty());
    }

    #[test]
    fn rm_merged_into_base_succeeds_via_ancestor_check() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-ancestor", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-ancestor");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;

        // Add a commit on the feature branch
        let wt_dir = forest_dir.join("foo-api");
        crate::git::git(&wt_dir, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&wt_dir, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(&wt_dir, "feature.txt", "feature work", "feat: add feature");

        // Leave HEAD behind so `-d` cannot succeed on its own.
        crate::git::git(source, &["merge", branch]).unwrap();
        crate::git::git(source, &["checkout", "--detach", "main^"]).unwrap();
        assert!(!branch_delete_would_succeed_without_force(source, branch));

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(
            matches!(rm_result.repos[0].branch_deleted, RmOutcome::Success),
            "expected Success via ancestor check, got: {:?}",
            rm_result.repos[0].branch_deleted
        );
        assert!(!crate::git::ref_exists(source, &format!("refs/heads/{}", branch)).unwrap());
        assert!(rm_result.errors.is_empty());
    }

    #[test]
    fn rm_stale_local_base_succeeds_via_remote_tracking_base_check() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-stale-base", ForestMode::Review);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-stale-base");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;

        // Add a commit on the forest-created branch.
        let wt_dir = forest_dir.join("foo-api");
        crate::git::git(&wt_dir, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&wt_dir, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(
            &wt_dir,
            "review.txt",
            "review work",
            "feat: add review work",
        );

        // Advance origin/main to include the forest branch, but leave local main stale.
        let push_ref = format!("refs/heads/{}:refs/heads/main", branch);
        crate::git::git(&wt_dir, &["push", "origin", &push_ref]).unwrap();
        crate::git::git(source, &["fetch", "origin", "main"]).unwrap();

        assert!(
            crate::git::git(source, &["merge-base", "--is-ancestor", branch, "main"]).is_err(),
            "local main should remain stale"
        );
        assert!(
            crate::git::git(
                source,
                &["merge-base", "--is-ancestor", branch, "origin/main"]
            )
            .is_ok(),
            "origin/main should contain the forest branch"
        );

        let dry_run = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(
            matches!(dry_run.repos[0].branch_deleted, RmOutcome::Success),
            "expected dry-run Success via remote-tracking base check, got: {:?}",
            dry_run.repos[0].branch_deleted
        );
        assert!(dry_run.errors.is_empty());
        assert!(dry_run.forest_dir_removed);
        assert!(forest_dir.join("foo-api").exists());
        assert!(crate::git::ref_exists(source, &format!("refs/heads/{}", branch)).unwrap());

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(
            matches!(rm_result.repos[0].branch_deleted, RmOutcome::Success),
            "expected Success via remote-tracking base check, got: {:?}",
            rm_result.repos[0].branch_deleted
        );
        assert!(!crate::git::ref_exists(source, &format!("refs/heads/{}", branch)).unwrap());
        assert!(rm_result.errors.is_empty());
        assert!(rm_result.forest_dir_removed);
    }

    #[test]
    fn rm_stale_local_base_succeeds_via_recorded_non_origin_remote() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let source = env.repo_path("foo-api");
        crate::git::git(&source, &["remote", "rename", "origin", "upstream"]).unwrap();
        crate::git::git(&source, &["fetch", "upstream", "main"]).unwrap();

        let mut tmpl = env.default_template(&["foo-api"]);
        tmpl.repos[0].remote = "upstream".to_string();

        let inputs = make_new_inputs("rm-upstream-base", ForestMode::Review);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-upstream-base");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let branch = &meta.repos[0].branch;

        let wt_dir = forest_dir.join("foo-api");
        crate::git::git(&wt_dir, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&wt_dir, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(
            &wt_dir,
            "review.txt",
            "review work",
            "feat: add review work",
        );

        let push_ref = format!("refs/heads/{}:refs/heads/main", branch);
        crate::git::git(&wt_dir, &["push", "upstream", &push_ref]).unwrap();
        crate::git::git(&source, &["fetch", "upstream", "main"]).unwrap();

        assert!(
            crate::git::git(&source, &["merge-base", "--is-ancestor", branch, "main"]).is_err(),
            "local main should remain stale"
        );
        assert!(
            crate::git::git(
                &source,
                &["merge-base", "--is-ancestor", branch, "upstream/main"]
            )
            .is_ok(),
            "upstream/main should contain the forest branch"
        );

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(
            matches!(rm_result.repos[0].branch_deleted, RmOutcome::Success),
            "expected Success via recorded non-origin remote, got: {:?}",
            rm_result.repos[0].branch_deleted
        );
        assert!(!crate::git::ref_exists(&source, &format!("refs/heads/{}", branch)).unwrap());
        assert!(rm_result.errors.is_empty());
    }

    #[test]
    fn rm_does_not_use_unrecorded_origin_when_base_remote_differs() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let source = env.repo_path("foo-api");
        crate::git::git(&source, &["remote", "rename", "origin", "upstream"]).unwrap();
        crate::git::git(&source, &["fetch", "upstream", "main"]).unwrap();

        let origin_dir = tempfile::tempdir().unwrap();
        let origin_path = origin_dir.path().join("origin.git");
        std::fs::create_dir_all(&origin_path).unwrap();
        crate::git::git(&origin_path, &["init", "--bare", "-b", "main"]).unwrap();
        crate::git::git(
            &source,
            &["remote", "add", "origin", origin_path.to_str().unwrap()],
        )
        .unwrap();

        let mut tmpl = env.default_template(&["foo-api"]);
        tmpl.repos[0].remote = "upstream".to_string();

        let inputs = make_new_inputs("rm-wrong-origin", ForestMode::Review);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-wrong-origin");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let branch = &meta.repos[0].branch;

        let wt_dir = forest_dir.join("foo-api");
        crate::git::git(&wt_dir, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&wt_dir, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(
            &wt_dir,
            "review.txt",
            "review work",
            "feat: add review work",
        );

        let push_ref = format!("refs/heads/{}:refs/heads/main", branch);
        crate::git::git(&wt_dir, &["push", "origin", &push_ref]).unwrap();
        crate::git::git(&source, &["fetch", "origin", "main"]).unwrap();

        assert!(
            crate::git::git(
                &source,
                &["merge-base", "--is-ancestor", branch, "origin/main"]
            )
            .is_ok(),
            "origin/main should contain the forest branch"
        );
        assert!(
            crate::git::git(
                &source,
                &["merge-base", "--is-ancestor", branch, "upstream/main"]
            )
            .is_err(),
            "recorded upstream/main should not contain the forest branch"
        );

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(
            matches!(rm_result.repos[0].branch_deleted, RmOutcome::Failed { .. }),
            "expected Failed because recorded base remote lacks the branch, got: {:?}",
            rm_result.repos[0].branch_deleted
        );
        assert!(crate::git::ref_exists(&source, &format!("refs/heads/{}", branch)).unwrap());
    }

    #[test]
    fn rm_remote_base_check_ignores_ambiguous_local_branch_name() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-ambiguous-origin", ForestMode::Review);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-ambiguous-origin");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;

        let wt_dir = forest_dir.join("foo-api");
        crate::git::git(&wt_dir, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&wt_dir, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(
            &wt_dir,
            "review.txt",
            "review work",
            "feat: add review work",
        );

        crate::git::git(source, &["branch", "origin/main", branch]).unwrap();

        assert!(crate::git::ref_exists(source, "refs/heads/origin/main").unwrap());
        assert!(
            crate::git::git(
                source,
                &[
                    "merge-base",
                    "--is-ancestor",
                    branch,
                    "refs/heads/origin/main"
                ]
            )
            .is_ok(),
            "local origin/main should contain the forest branch"
        );
        assert!(
            crate::git::git(
                source,
                &[
                    "merge-base",
                    "--is-ancestor",
                    branch,
                    "refs/remotes/origin/main"
                ]
            )
            .is_err(),
            "remote-tracking origin/main should not contain the forest branch"
        );

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(
            matches!(rm_result.repos[0].branch_deleted, RmOutcome::Failed { .. }),
            "expected Failed because only the ambiguous local branch contains the work, got: {:?}",
            rm_result.repos[0].branch_deleted
        );
        assert!(crate::git::ref_exists(source, &format!("refs/heads/{}", branch)).unwrap());
    }

    #[test]
    fn rm_unpushed_commits_fails_without_force() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-unpushed", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-unpushed");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;

        // Add a commit but don't push — no upstream, no merge into base
        let wt_dir = forest_dir.join("foo-api");
        crate::git::git(&wt_dir, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&wt_dir, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(&wt_dir, "local.txt", "local only", "local commit");

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(
            matches!(rm_result.repos[0].branch_deleted, RmOutcome::Failed { .. }),
            "expected Failed, got: {:?}",
            rm_result.repos[0].branch_deleted
        );
        // Branch should still exist
        assert!(crate::git::ref_exists(source, &format!("refs/heads/{}", branch)).unwrap());
        // Error message should hint about squash-merge and include original git error
        assert!(legacy_error_lines(&rm_result.errors)[0].contains("squash-merge"));
        assert!(legacy_error_lines(&rm_result.errors)[0].contains("not fully merged"));
        let human = format_rm_human(&rm_result);
        assert!(human.contains("git forest rm --force"));
    }

    #[test]
    fn rm_no_remote_tracking_fails_without_force() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-no-remote", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-no-remote");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;

        // Add a commit but only push without -u (no upstream tracking)
        let wt_dir = forest_dir.join("foo-api");
        crate::git::git(&wt_dir, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&wt_dir, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(&wt_dir, "feature.txt", "feature work", "feat: add feature");
        // Push without -u so there's no upstream tracking
        crate::git::git(&wt_dir, &["push", "origin", branch]).unwrap();
        // Add another local commit that isn't pushed
        commit_file(&wt_dir, "local.txt", "local only", "local commit");

        let rm_result = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();

        assert!(
            matches!(rm_result.repos[0].branch_deleted, RmOutcome::Failed { .. }),
            "expected Failed, got: {:?}",
            rm_result.repos[0].branch_deleted
        );
        assert!(crate::git::ref_exists(source, &format!("refs/heads/{}", branch)).unwrap());
    }

    #[test]
    fn rm_force_still_deletes_unmerged_branch_directly() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-force-direct", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-force-direct");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let source = &meta.repos[0].source;
        let branch = &meta.repos[0].branch;

        // Add an unpushed commit — would fail without --force
        let wt_dir = forest_dir.join("foo-api");
        crate::git::git(&wt_dir, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&wt_dir, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(&wt_dir, "local.txt", "local only", "local commit");

        let rm_result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        assert!(
            matches!(rm_result.repos[0].branch_deleted, RmOutcome::Success),
            "expected Success with --force, got: {:?}",
            rm_result.repos[0].branch_deleted
        );
        assert!(!crate::git::ref_exists(source, &format!("refs/heads/{}", branch)).unwrap());
    }

    #[test]
    fn rm_force_bypasses_dirty_check() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        env.create_repo_with_remote("foo-web");
        let tmpl = env.default_template(&["foo-api", "foo-web"]);

        let inputs = make_new_inputs("rm-force-dirty2", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-force-dirty2");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        // Make foo-api dirty
        let dirty_file = forest_dir.join("foo-api").join("dirty.txt");
        std::fs::write(&dirty_file, "dirty").unwrap();
        crate::git::git(&forest_dir.join("foo-api"), &["add", "dirty.txt"]).unwrap();

        let rm_result = cmd_rm(&forest_dir, &meta, true, false, None).unwrap();

        // --force bypasses dirty check, everything removed
        assert!(matches!(
            rm_result.repos[0].worktree_removed,
            RmOutcome::Success
        ));
        assert!(matches!(
            rm_result.repos[1].worktree_removed,
            RmOutcome::Success
        ));
        assert!(rm_result.forest_dir_removed);
        assert!(!forest_dir.exists());
    }

    #[test]
    fn rm_retry_after_cleaning_dirty_repo() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-retry", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-retry");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        // Make dirty
        let dirty_file = forest_dir.join("foo-api").join("dirty.txt");
        std::fs::write(&dirty_file, "dirty").unwrap();
        crate::git::git(&forest_dir.join("foo-api"), &["add", "dirty.txt"]).unwrap();

        // First attempt fails
        let rm1 = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();
        assert!(!rm1.errors.is_empty());
        assert!(forest_dir.exists());
        assert!(forest_dir.join(META_FILENAME).exists());

        // Clean the dirty state: unstage and remove the file
        crate::git::git(&forest_dir.join("foo-api"), &["reset", "HEAD", "dirty.txt"]).unwrap();
        std::fs::remove_file(&dirty_file).unwrap();

        // Re-read meta (still there) and retry — re-plan to pick up clean state
        let meta2 = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let rm2 = cmd_rm(&forest_dir, &meta2, false, false, None).unwrap();
        assert!(rm2.errors.is_empty());
        assert!(rm2.forest_dir_removed);
        assert!(!forest_dir.exists());
    }

    #[test]
    fn plan_rm_detects_dirty_files() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        env.create_repo_with_remote("foo-web");
        let tmpl = env.default_template(&["foo-api", "foo-web"]);

        let inputs = make_new_inputs("plan-dirty", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("plan-dirty");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        // Make foo-api dirty
        std::fs::write(forest_dir.join("foo-api").join("dirty.txt"), "dirty").unwrap();
        crate::git::git(&forest_dir.join("foo-api"), &["add", "dirty.txt"]).unwrap();

        let plan = plan_rm(&forest_dir, &meta);
        assert!(plan.repo_plans[0].has_dirty_files);
        assert!(!plan.repo_plans[1].has_dirty_files);
    }

    #[test]
    fn dry_run_shows_dirty_rejection() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        env.create_repo_with_remote("foo-web");
        let tmpl = env.default_template(&["foo-api", "foo-web"]);

        let inputs = make_new_inputs("dry-dirty", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("dry-dirty");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        // Make foo-api dirty
        std::fs::write(forest_dir.join("foo-api").join("dirty.txt"), "dirty").unwrap();
        crate::git::git(&forest_dir.join("foo-api"), &["add", "dirty.txt"]).unwrap();

        let rm_result = cmd_rm(&forest_dir, &meta, false, true, None).unwrap();

        assert!(rm_result.dry_run);
        // Dirty repo should show as failed
        assert!(matches!(
            rm_result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        // Clean repo should show as skipped (blocked)
        assert!(matches!(
            rm_result.repos[1].worktree_removed,
            RmOutcome::Skipped { .. }
        ));
        assert!(!rm_result.forest_dir_removed);
        assert!(!rm_result.errors.is_empty());
        // Nothing should have been touched
        assert!(forest_dir.exists());
        assert!(forest_dir.join("foo-api").exists());
        assert!(forest_dir.join("foo-web").exists());
    }

    #[test]
    fn rm_retry_after_preflight_refusal() {
        // Known unsafe branch deletion preserves both repos on the first attempt.
        // A forced retry then removes the complete forest.
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        env.create_repo_with_remote("foo-web");
        let tmpl = env.default_template(&["foo-api", "foo-web"]);

        let inputs = make_new_inputs("rm-idempotent", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let forest_dir = tmpl.worktree_base.join("rm-idempotent");
        let meta = read_meta(&forest_dir.join(META_FILENAME)).unwrap();

        let api_source = &meta.repos[0].source;
        let api_branch = &meta.repos[0].branch;
        let web_source = &meta.repos[1].source;
        let web_branch = &meta.repos[1].branch;

        // Add an unpushed commit to foo-web so `git branch -d` fails ("not fully merged")
        let web_wt = forest_dir.join("foo-web");
        crate::git::git(&web_wt, &["config", "user.name", "Test"]).unwrap();
        crate::git::git(&web_wt, &["config", "user.email", "test@test.com"]).unwrap();
        commit_file(&web_wt, "local.txt", "local only", "local commit");

        // Ordinary removal keeps the entire forest intact on the unsafe branch.
        let rm1 = cmd_rm(&forest_dir, &meta, false, false, None).unwrap();
        assert!(matches!(
            rm1.repos[0].branch_deleted,
            RmOutcome::Skipped { .. }
        ));
        assert!(matches!(
            rm1.repos[1].branch_deleted,
            RmOutcome::Failed { .. }
        ));
        assert!(!rm1.errors.is_empty());
        // Both branches and worktrees survive the preflight refusal.
        assert!(crate::git::ref_exists(api_source, &format!("refs/heads/{}", api_branch)).unwrap());
        assert!(crate::git::ref_exists(web_source, &format!("refs/heads/{}", web_branch)).unwrap());
        // Forest dir still present (errors blocked cleanup)
        assert!(forest_dir.join(META_FILENAME).exists());

        // Forced retry removes both branches and worktrees.
        let meta2 = read_meta(&forest_dir.join(META_FILENAME)).unwrap();
        let rm2 = cmd_rm(&forest_dir, &meta2, true, false, None).unwrap();

        // foo-api branch is still present and is removed now.
        assert!(
            matches!(rm2.repos[0].branch_deleted, RmOutcome::Success),
            "expected Success for preserved branch, got: {:?}",
            rm2.repos[0].branch_deleted
        );
        // foo-web branch should be force-deleted
        assert!(
            matches!(rm2.repos[1].branch_deleted, RmOutcome::Success),
            "expected Success for force-deleted branch, got: {:?}",
            rm2.repos[1].branch_deleted
        );
        // No errors — forest dir should be cleaned up
        assert!(rm2.errors.is_empty(), "unexpected errors: {:?}", rm2.errors);
        assert!(rm2.forest_dir_removed);
        assert!(!forest_dir.exists());
    }

    #[test]
    #[should_panic(expected = "is not inside forest dir")]
    fn execute_rm_panics_on_path_escape() {
        let plan = RmPlan {
            forest_name: ForestName::new("test".to_string()).unwrap(),
            forest_dir: PathBuf::from("/tmp/forests/test"),
            repo_plans: vec![RepoRmPlan {
                name: RepoName::new("evil".to_string()).unwrap(),
                worktree_path: PathBuf::from("/home/user/real-work"),
                source: AbsolutePath::new(PathBuf::from("/tmp/src")).unwrap(),
                branch: "main".to_string(),
                base_branch: "main".to_string(),
                remote: Some("origin".to_string()),
                branch_created: false,
                branch_state: WorktreeBranchState::missing_worktree("main"),
                detached_head_safety: DetachedHeadSafety::NotDetached,
                worktree_exists: false,
                source_exists: false,
                has_dirty_files: false,
            }],
            root_plan: ForestRootPlan::Missing,
            dry_run: None,
        };
        execute_rm(prepare_rm(plan.clone(), false, false), None);
    }

    #[test]
    #[should_panic(expected = "is not inside forest dir")]
    fn execute_rm_panics_on_parent_dir_path_escape() {
        let plan = RmPlan {
            forest_name: ForestName::new("test".to_string()).unwrap(),
            forest_dir: PathBuf::from("/tmp/forests/test"),
            repo_plans: vec![RepoRmPlan {
                name: RepoName::new("evil".to_string()).unwrap(),
                worktree_path: PathBuf::from("/tmp/forests/test/../victim"),
                source: AbsolutePath::new(PathBuf::from("/tmp/src")).unwrap(),
                branch: "main".to_string(),
                base_branch: "main".to_string(),
                remote: Some("origin".to_string()),
                branch_created: false,
                branch_state: WorktreeBranchState::missing_worktree("main"),
                detached_head_safety: DetachedHeadSafety::NotDetached,
                worktree_exists: false,
                source_exists: false,
                has_dirty_files: false,
            }],
            root_plan: ForestRootPlan::Missing,
            dry_run: None,
        };
        execute_rm(prepare_rm(plan.clone(), false, false), None);
    }

    #[test]
    #[should_panic(expected = "is not inside forest dir")]
    fn execute_rm_validates_path_escape_before_dirty_preflight() {
        let plan = RmPlan {
            forest_name: ForestName::new("test".to_string()).unwrap(),
            forest_dir: PathBuf::from("/tmp/forests/test"),
            repo_plans: vec![RepoRmPlan {
                name: RepoName::new("evil".to_string()).unwrap(),
                worktree_path: PathBuf::from("/tmp/forests/test/../victim"),
                source: AbsolutePath::new(PathBuf::from("/tmp/src")).unwrap(),
                branch: "main".to_string(),
                base_branch: "main".to_string(),
                remote: Some("origin".to_string()),
                branch_created: false,
                branch_state: WorktreeBranchState::missing_worktree("main"),
                detached_head_safety: DetachedHeadSafety::NotDetached,
                worktree_exists: true,
                source_exists: false,
                has_dirty_files: true,
            }],
            root_plan: ForestRootPlan::Missing,
            dry_run: None,
        };
        execute_rm(prepare_rm(plan.clone(), false, false), None);
    }

    #[test]
    #[should_panic(expected = "is not inside forest dir")]
    fn dry_run_panics_on_parent_dir_path_escape() {
        let plan = RmPlan {
            forest_name: ForestName::new("test".to_string()).unwrap(),
            forest_dir: PathBuf::from("/tmp/forests/test"),
            repo_plans: vec![RepoRmPlan {
                name: RepoName::new("evil".to_string()).unwrap(),
                worktree_path: PathBuf::from("/tmp/forests/test/../victim"),
                source: AbsolutePath::new(PathBuf::from("/tmp/src")).unwrap(),
                branch: "main".to_string(),
                base_branch: "main".to_string(),
                remote: Some("origin".to_string()),
                branch_created: false,
                branch_state: WorktreeBranchState::missing_worktree("main"),
                detached_head_safety: DetachedHeadSafety::NotDetached,
                worktree_exists: true,
                source_exists: false,
                has_dirty_files: true,
            }],
            root_plan: ForestRootPlan::Missing,
            dry_run: None,
        };
        plan_to_dry_run_result(&plan, false);
    }

    #[test]
    fn plan_rm_accepts_canonical_forest_dir_with_parent_component() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("base-parent");
        let worktrees = tmp.path().join("worktrees");
        let forest_dir = parent.join("../worktrees/forest");
        let repo_dir = forest_dir.join("not-git");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::create_dir_all(&repo_dir).unwrap();

        let meta = make_meta(
            "forest",
            chrono::Utc::now(),
            ForestMode::Feature,
            vec![make_repo("not-git", "dliv/forest")],
        );

        let plan = plan_rm(&forest_dir, &meta);

        assert_eq!(plan.repo_plans.len(), 1);
        assert!(plan.repo_plans[0].worktree_exists);
        assert!(plan.repo_plans[0]
            .worktree_path
            .canonicalize()
            .unwrap()
            .starts_with(worktrees.canonicalize().unwrap()));
    }

    // --- rm --all tests ---

    #[test]
    fn rm_all_removes_multiple_forests() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        env.create_repo_with_remote("foo-web");
        let tmpl = env.default_template(&["foo-api", "foo-web"]);

        // Create two forests
        let inputs_a = make_new_inputs("forest-a", ForestMode::Feature);
        cmd_new(inputs_a, &tmpl).unwrap();
        let inputs_b = make_new_inputs("forest-b", ForestMode::Feature);
        cmd_new(inputs_b, &tmpl).unwrap();

        // Verify both exist
        let ls = cmd_ls(&[tmpl.worktree_base.as_ref()], chrono::Utc::now()).unwrap();
        assert_eq!(ls.forests.len(), 2);

        // rm --all
        let result = cmd_rm_all(&[tmpl.worktree_base.as_ref()], false, false, None).unwrap();
        assert_eq!(result.total_forests, 2);
        assert_eq!(result.succeeded, 2);
        assert_eq!(result.failed, 0);
        assert!(!result.dry_run);

        // Verify all gone
        let ls = cmd_ls(&[tmpl.worktree_base.as_ref()], chrono::Utc::now()).unwrap();
        assert_eq!(ls.forests.len(), 0);
    }

    #[test]
    fn rm_all_corrupt_metadata_blocks_all_mutation() {
        let env = TestEnv::new();
        env.create_repo_with_remote("repo-a");
        let tmpl = env.default_template(&["repo-a"]);
        cmd_new(make_new_inputs("valid-forest", ForestMode::Feature), &tmpl).unwrap();
        let valid_forest = tmpl.worktree_base.join("valid-forest");
        let corrupt_forest = tmpl.worktree_base.join("corrupt-forest");
        std::fs::create_dir_all(&corrupt_forest).unwrap();
        std::fs::write(corrupt_forest.join(META_FILENAME), "not valid metadata").unwrap();

        let error = cmd_rm_all(&[tmpl.worktree_base.as_ref()], true, false, None)
            .expect_err("corrupt metadata should block rm --all planning");

        assert!(error.to_string().contains("could not read forest metadata"));
        assert!(valid_forest.exists());
        assert!(valid_forest.join("repo-a").exists());
        assert!(valid_forest.join(META_FILENAME).exists());
        assert!(corrupt_forest.exists());
    }

    #[cfg(unix)]
    #[test]
    fn rm_all_inaccessible_base_blocks_all_mutation() {
        use std::os::unix::fs::PermissionsExt;

        let env = TestEnv::new();
        env.create_repo_with_remote("repo-a");
        let tmpl = env.default_template(&["repo-a"]);
        cmd_new(
            make_new_inputs("visible-forest", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let visible_forest = tmpl.worktree_base.join("visible-forest");

        let blocked_parent = env.root().join("blocked");
        let hidden_base = blocked_parent.join("worktrees");
        let hidden_forest = hidden_base.join("hidden-forest");
        std::fs::create_dir_all(&hidden_forest).unwrap();
        let hidden_meta = ForestMeta {
            name: ForestName::new("hidden-forest".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: ForestMode::Feature,
            disposable_root_entries: vec![],
            repos: vec![],
        };
        write_meta(&hidden_meta, &hidden_forest.join(META_FILENAME)).unwrap();
        let original_permissions = std::fs::metadata(&blocked_parent).unwrap().permissions();
        std::fs::set_permissions(&blocked_parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&hidden_base).is_ok() {
            std::fs::set_permissions(&blocked_parent, original_permissions).unwrap();
            return;
        }

        let result = cmd_rm_all(
            &[tmpl.worktree_base.as_ref(), hidden_base.as_path()],
            true,
            false,
            None,
        );
        std::fs::set_permissions(&blocked_parent, original_permissions).unwrap();
        let error = result.expect_err("an inaccessible base should block rm --all planning");

        assert!(error.to_string().contains("could not read worktree base"));
        assert!(visible_forest.exists());
        assert!(visible_forest.join("repo-a").exists());
        assert!(visible_forest.join(META_FILENAME).exists());
        assert!(hidden_forest.exists());
    }

    #[cfg(unix)]
    #[test]
    fn rm_all_dangling_base_symlink_blocks_all_mutation() {
        let env = TestEnv::new();
        env.create_repo_with_remote("repo-a");
        let tmpl = env.default_template(&["repo-a"]);
        cmd_new(
            make_new_inputs("visible-forest", ForestMode::Feature),
            &tmpl,
        )
        .unwrap();
        let visible_forest = tmpl.worktree_base.join("visible-forest");

        let offline_target = env.root().join("offline-worktrees");
        let offline_base = env.root().join("offline-worktrees-link");
        let hidden_forest = offline_target.join("hidden-forest");
        std::fs::create_dir_all(&hidden_forest).unwrap();
        let hidden_meta = ForestMeta {
            name: ForestName::new("hidden-forest".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: ForestMode::Feature,
            disposable_root_entries: vec![],
            repos: vec![],
        };
        write_meta(&hidden_meta, &hidden_forest.join(META_FILENAME)).unwrap();
        std::os::unix::fs::symlink(&offline_target, &offline_base).unwrap();
        let moved_target = env.root().join("offline-worktrees-moved");
        std::fs::rename(&offline_target, &moved_target).unwrap();

        let error = cmd_rm_all(
            &[tmpl.worktree_base.as_ref(), offline_base.as_path()],
            true,
            false,
            None,
        )
        .expect_err("an offline symlinked base should block rm --all planning");

        assert!(error.to_string().contains("could not read worktree base"));
        assert!(visible_forest.exists());
        assert!(visible_forest.join("repo-a").exists());
        assert!(visible_forest.join(META_FILENAME).exists());
        assert!(moved_target.join("hidden-forest").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rm_all_deduplicates_symlinked_worktree_bases() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("rm-all-symlink-base", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();
        let base_link = tmpl
            .worktree_base
            .as_ref()
            .parent()
            .unwrap()
            .join("worktrees-link");
        std::os::unix::fs::symlink(tmpl.worktree_base.as_ref(), &base_link).unwrap();

        let result = cmd_rm_all(
            &[tmpl.worktree_base.as_ref(), base_link.as_path()],
            false,
            false,
            None,
        )
        .unwrap();

        assert_eq!(result.total_forests, 1);
        assert_eq!(result.succeeded, 1);
        assert_eq!(result.failed, 0);
        assert!(result.results.iter().all(|result| result.errors.is_empty()));
        let ls = cmd_ls(
            &[tmpl.worktree_base.as_ref(), base_link.as_path()],
            chrono::Utc::now(),
        )
        .unwrap();
        assert_eq!(ls.forests.len(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn rm_all_rejects_symlink_forest_and_continues_with_real_forest() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        cmd_new(make_new_inputs("linked-forest", ForestMode::Feature), &tmpl).unwrap();
        cmd_new(make_new_inputs("real-forest", ForestMode::Feature), &tmpl).unwrap();

        let linked_forest = tmpl.worktree_base.join("linked-forest");
        let linked_target = env.root().join("linked-forest-target");
        std::fs::rename(&linked_forest, &linked_target).unwrap();
        std::os::unix::fs::symlink(&linked_target, &linked_forest).unwrap();

        let result = cmd_rm_all(&[tmpl.worktree_base.as_ref()], false, false, None).unwrap();

        assert_eq!(result.total_forests, 2);
        assert_eq!(result.succeeded, 1);
        assert_eq!(result.failed, 1);
        assert!(linked_forest.symlink_metadata().is_ok());
        assert!(linked_target.join("foo-api").exists());
        assert!(linked_target.join(META_FILENAME).exists());
        assert!(!tmpl.worktree_base.join("real-forest").exists());
    }

    #[test]
    fn rm_all_rejects_override_collision_per_forest_before_execution() {
        let env = TestEnv::new();
        env.create_repo_with_remote("repo-a");
        env.create_repo_with_remote("repo-b");
        let tmpl_a = env.default_template(&["repo-a"]);
        let tmpl_b = env.default_template(&["repo-b"]);

        cmd_new(make_new_inputs("forest-a", ForestMode::Feature), &tmpl_a).unwrap();
        cmd_new(make_new_inputs("forest-b", ForestMode::Feature), &tmpl_b).unwrap();

        let options = RmOptions {
            additional_disposable_root_entries: vec![DisposableRootEntry::new(
                "repo-a".to_string(),
            )
            .unwrap()],
            ..RmOptions::new(false, false)
        };
        let result =
            cmd_rm_all_with_options(&[tmpl_a.worktree_base.as_ref()], options, None).unwrap();

        assert_eq!(result.total_forests, 2);
        assert_eq!(result.succeeded, 1);
        assert_eq!(result.failed, 1);
        assert!(tmpl_a.worktree_base.join("forest-a/repo-a").exists());
        assert!(tmpl_a
            .worktree_base
            .join("forest-a")
            .join(META_FILENAME)
            .exists());
        assert!(!tmpl_b.worktree_base.join("forest-b").exists());
    }

    #[test]
    fn rm_all_dry_run_preserves_forests() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("dry-test", ForestMode::Feature);
        cmd_new(inputs, &tmpl).unwrap();

        let result = cmd_rm_all(&[tmpl.worktree_base.as_ref()], false, true, None).unwrap();
        assert!(result.dry_run);
        assert_eq!(result.total_forests, 1);

        // Forest should still exist
        let ls = cmd_ls(&[tmpl.worktree_base.as_ref()], chrono::Utc::now()).unwrap();
        assert_eq!(ls.forests.len(), 1);
    }

    #[test]
    fn rm_all_dry_run_summary_reports_failed_previews() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("dry-test-extra-file", ForestMode::Feature);
        let new_result = cmd_new(inputs, &tmpl).unwrap();
        std::fs::write(new_result.forest_dir.join("notes.txt"), "keep me").unwrap();

        let result = cmd_rm_all(&[tmpl.worktree_base.as_ref()], false, true, None).unwrap();
        assert!(result.dry_run);
        assert_eq!(result.total_forests, 1);
        assert_eq!(result.succeeded, 0);
        assert_eq!(result.failed, 1);

        let human = format_rm_all_human(&result);
        assert!(human.contains("Would not remove forest directory"));
        assert!(human.contains("Would remove 0/1 forest(s)."));
    }

    #[test]
    fn rm_all_no_forests_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let result = cmd_rm_all(&[tmp.path()], false, false, None);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("no forests found"));
    }

    #[test]
    fn rm_all_with_force() {
        let env = TestEnv::new();
        env.create_repo_with_remote("foo-api");
        let tmpl = env.default_template(&["foo-api"]);

        let inputs = make_new_inputs("force-test", ForestMode::Feature);
        let new_result = cmd_new(inputs, &tmpl).unwrap();

        // Make the worktree dirty
        std::fs::write(new_result.forest_dir.join("foo-api/dirty.txt"), "dirty").unwrap();

        // Without force, should fail
        let result = cmd_rm_all(&[tmpl.worktree_base.as_ref()], false, false, None).unwrap();
        assert_eq!(result.failed, 1);

        // With force, should succeed
        let result = cmd_rm_all(&[tmpl.worktree_base.as_ref()], true, false, None).unwrap();
        assert_eq!(result.succeeded, 1);
        assert_eq!(result.failed, 0);

        let ls = cmd_ls(&[tmpl.worktree_base.as_ref()], chrono::Utc::now()).unwrap();
        assert_eq!(ls.forests.len(), 0);
    }
    #[test]
    fn preflight_preserves_whole_forest_for_dirty_and_locked_in_either_order() {
        for lock_index in [0, 1] {
            for force in [false, true] {
                let env = TestEnv::new();
                env.create_repo_with_remote("api");
                env.create_repo_with_remote("web");
                let tmpl = env.default_template(&["api", "web"]);
                cmd_new(make_new_inputs("preflight", ForestMode::Feature), &tmpl).unwrap();
                let dir = tmpl.worktree_base.join("preflight");
                let meta = read_meta(&dir.join(META_FILENAME)).unwrap();
                let locked = &meta.repos[lock_index];
                crate::git::git(
                    &locked.source,
                    &[
                        "worktree",
                        "lock",
                        dir.join(locked.name.as_str()).to_str().unwrap(),
                    ],
                )
                .unwrap();
                let dirty = &meta.repos[1 - lock_index];
                std::fs::write(dir.join(dirty.name.as_str()).join("dirty.txt"), "keep").unwrap();
                let before_meta = std::fs::read(dir.join(META_FILENAME)).unwrap();
                let inventories: Vec<_> = meta
                    .repos
                    .iter()
                    .map(|repo| {
                        crate::git::git(&repo.source, &["worktree", "list", "--porcelain"]).unwrap()
                    })
                    .collect();
                let tips: Vec<_> = meta
                    .repos
                    .iter()
                    .map(|repo| {
                        crate::git::git(&repo.source, &["rev-parse", &repo.branch]).unwrap()
                    })
                    .collect();
                let preview = cmd_rm(&dir, &meta, force, true, None).unwrap();
                let live = cmd_rm(&dir, &meta, force, false, None).unwrap();
                assert_eq!(preview.errors, live.errors);
                assert_eq!(preview.errors.len(), if force { 1 } else { 2 });
                assert!(live
                    .errors
                    .iter()
                    .any(|issue| issue.message.contains("locked")));
                assert_eq!(std::fs::read(dir.join(META_FILENAME)).unwrap(), before_meta);
                assert_eq!(
                    std::fs::read_to_string(dir.join(dirty.name.as_str()).join("dirty.txt"))
                        .unwrap(),
                    "keep"
                );
                for (index, repo) in meta.repos.iter().enumerate() {
                    assert!(dir.join(repo.name.as_str()).is_dir());
                    assert_eq!(
                        crate::git::git(&repo.source, &["worktree", "list", "--porcelain"])
                            .unwrap(),
                        inventories[index]
                    );
                    assert_eq!(
                        crate::git::git(&repo.source, &["rev-parse", &repo.branch]).unwrap(),
                        tips[index]
                    );
                }
            }
        }
    }

    #[test]
    fn preflight_unsafe_branch_preserves_other_repo_and_branch() {
        for unsafe_index in [0, 1] {
            let env = TestEnv::new();
            env.create_repo_with_remote("api");
            env.create_repo_with_remote("web");
            let tmpl = env.default_template(&["api", "web"]);
            cmd_new(make_new_inputs("unsafe", ForestMode::Feature), &tmpl).unwrap();
            let dir = tmpl.worktree_base.join("unsafe");
            let meta = read_meta(&dir.join(META_FILENAME)).unwrap();
            let wt = dir.join(meta.repos[unsafe_index].name.as_str());
            std::fs::write(wt.join("unique.txt"), "unmerged").unwrap();
            crate::git::git(&wt, &["add", "unique.txt"]).unwrap();
            crate::git::git(&wt, &["commit", "-m", "unique"]).unwrap();
            let before = std::fs::read(dir.join(META_FILENAME)).unwrap();
            let result = cmd_rm(&dir, &meta, false, false, None).unwrap();
            assert!(result
                .errors
                .iter()
                .any(|issue| issue.code == CleanupIssueCode::BranchDeleteFailed));
            assert_eq!(std::fs::read(dir.join(META_FILENAME)).unwrap(), before);
            for repo in &meta.repos {
                assert!(dir.join(repo.name.as_str()).exists());
                assert!(crate::git::ref_exists(
                    &repo.source,
                    &format!("refs/heads/{}", repo.branch)
                )
                .unwrap());
            }
            let forced = cmd_rm(&dir, &meta, true, false, None).unwrap();
            assert!(forced.errors.is_empty(), "{:?}", forced.errors);
        }
    }

    #[test]
    fn ordinary_rm_preserves_worktree_dirtied_after_preflight() {
        let env = TestEnv::new();
        env.create_repo_with_remote("api");
        let tmpl = env.default_template(&["api"]);
        cmd_new(make_new_inputs("late-dirty", ForestMode::Feature), &tmpl).unwrap();
        let dir = tmpl.worktree_base.join("late-dirty");
        let metadata = dir.join(META_FILENAME);
        let metadata_before = std::fs::read(&metadata).unwrap();
        let meta = read_meta(&metadata).unwrap();
        let file = dir.join("api").join("late-dirty.txt");

        let result = cmd_rm(
            &dir,
            &meta,
            false,
            false,
            Some(&|progress| {
                if let RmProgress::RepoStarting { .. } = progress {
                    std::fs::write(&file, "untracked work").unwrap();
                }
            }),
        )
        .unwrap();

        assert!(!result.preflight_blocked);
        assert!(matches!(
            result.repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(result
            .errors
            .iter()
            .any(|issue| issue.code == CleanupIssueCode::WorktreeRemoveFailed));
        assert_eq!(std::fs::read_to_string(file).unwrap(), "untracked work");
        assert_eq!(std::fs::read(metadata).unwrap(), metadata_before);
    }

    #[test]
    fn post_preflight_lock_retains_live_refusal_and_partial_results() {
        let env = TestEnv::new();
        env.create_repo_with_remote("api");
        env.create_repo_with_remote("web");
        let tmpl = env.default_template(&["api", "web"]);
        cmd_new(make_new_inputs("race", ForestMode::Feature), &tmpl).unwrap();
        let dir = tmpl.worktree_base.join("race");
        let meta = read_meta(&dir.join(META_FILENAME)).unwrap();
        let result = cmd_rm(
            &dir,
            &meta,
            false,
            false,
            Some(&|progress| {
                if let RmProgress::RepoStarting { name } = progress {
                    if name.as_str() == "web" {
                        crate::git::git(
                            &meta.repos[1].source,
                            &["worktree", "lock", dir.join("web").to_str().unwrap()],
                        )
                        .unwrap();
                    }
                }
            }),
        )
        .unwrap();
        assert_eq!(result.repos[0].worktree_removed, RmOutcome::Success);
        assert!(matches!(
            result.repos[1].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(!dir.join("api").exists());
        assert!(dir.join("web").exists());
        assert!(dir.join(META_FILENAME).exists());
        crate::git::git(
            &meta.repos[1].source,
            &["worktree", "unlock", dir.join("web").to_str().unwrap()],
        )
        .unwrap();
        let retry = cmd_rm(&dir, &meta, false, false, None).unwrap();
        assert!(retry.errors.is_empty(), "{:?}", retry.errors);
        assert!(
            matches!(&retry.repos[0].worktree_removed, RmOutcome::Skipped { reason } if reason == "worktree already missing")
        );
        assert!(
            matches!(&retry.repos[0].branch_deleted, RmOutcome::Skipped { reason } if reason == "branch already deleted")
        );
        assert_eq!(retry.repos[1].worktree_removed, RmOutcome::Success);
        assert_eq!(retry.repos[1].branch_deleted, RmOutcome::Success);
        assert!(retry.forest_dir_removed);
        assert!(!dir.exists());
    }

    #[test]
    fn batch_preflight_is_per_forest_for_both_orders_and_force_modes() {
        for blocked_name in ["aaa", "zzz"] {
            for force in [false, true] {
                let env = TestEnv::new();
                env.create_repo_with_remote("api");
                let tmpl = env.default_template(&["api"]);
                for name in ["aaa", "zzz"] {
                    cmd_new(make_new_inputs(name, ForestMode::Feature), &tmpl).unwrap();
                }
                let blocked = tmpl.worktree_base.join(blocked_name);
                let healthy =
                    tmpl.worktree_base
                        .join(if blocked_name == "aaa" { "zzz" } else { "aaa" });
                let meta = read_meta(&blocked.join(META_FILENAME)).unwrap();
                crate::git::git(
                    &meta.repos[0].source,
                    &["worktree", "lock", blocked.join("api").to_str().unwrap()],
                )
                .unwrap();
                let before = std::fs::read(blocked.join(META_FILENAME)).unwrap();
                let result =
                    cmd_rm_all(&[tmpl.worktree_base.as_ref()], force, false, None).unwrap();
                assert_eq!(result.succeeded, 1);
                assert_eq!(result.failed, 1);
                assert!(!healthy.exists());
                assert!(blocked.join("api").exists());
                assert_eq!(std::fs::read(blocked.join(META_FILENAME)).unwrap(), before);
            }
        }
    }
    #[test]
    fn preview_uses_prepared_facts_instead_of_earlier_plan_observation() {
        let env = TestEnv::new();
        env.create_repo_with_remote("api");
        let tmpl = env.default_template(&["api"]);
        cmd_new(make_new_inputs("fresh-preview", ForestMode::Feature), &tmpl).unwrap();
        let dir = tmpl.worktree_base.join("fresh-preview");
        let meta = read_meta(&dir.join(META_FILENAME)).unwrap();
        std::fs::write(dir.join("api").join("dirty.txt"), "dirty").unwrap();
        let plan = plan_rm(&dir, &meta);
        assert!(plan.repo_plans[0].has_dirty_files);
        std::fs::remove_file(dir.join("api").join("dirty.txt")).unwrap();
        let preview = plan_to_dry_run_result(&plan, false);
        assert!(preview.errors.is_empty(), "{:?}", preview.errors);
        assert_eq!(preview.repos[0].worktree_removed, RmOutcome::Success);
        assert!(dir.join("api").exists());
    }
}
