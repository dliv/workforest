use anyhow::Result;
use std::path::{Path, PathBuf};

use super::rm::{self, CleanupIssue, CleanupIssueCode, RepoRmPlan, RmOutcome};
use crate::forest::{dedupe_discovered_forests, discover_forests_with_dirs};
use crate::git::worktree::{self, RemoveMode};
use git_forest_core::plan::reset::{
    decide_reset_plan, decide_reset_worktree, plan_to_confirm_required, plan_to_dry_run,
    repo_reset_entry, reset_worktree_missing, reset_worktree_refused, root_refused,
    BaseScanFailure, ConfigObservation, DiscoveryObservation, FileResetEntry, ForestObservation,
    ForestResetEntry, ResetFilesObservation, ResetObservation, ResetPlan, ResetWorktreeAction,
};
pub use git_forest_core::plan::reset::{format_reset_human, format_reset_summary, ResetResult};

/// What a reset acts on, as the composition root resolved it: the config and state file
/// paths, each resolution error kept for the reset to report, and the home directory the
/// config's `~` paths expand with.
#[derive(Debug)]
pub struct ResetPaths {
    /// The config file, or the error resolving its location.
    pub config_path: Result<PathBuf>,
    /// The update check's state file, or the error resolving its location.
    pub state_path: Result<PathBuf>,
    /// `HOME`, for the config's `~` paths; `None` when unset or not Unicode.
    pub home: Option<String>,
    /// Validate all result paths before a JSON reset can change anything.
    pub require_utf8_json_paths: bool,
}

pub enum ResetProgress<'a> {
    ForestStarting { name: &'a str, path: &'a Path },
    ForestDone(&'a ForestResetEntry),
}

/// How a reset runs, derived once from its flags: `--dry-run` wins, and a run without
/// `--confirm` needs confirmation. It decides both what the reset observes and what it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResetRun {
    /// `--dry-run`: preview the reset.
    DryRun,
    /// Neither `--dry-run` nor `--confirm`: preview the reset and ask for `--confirm`.
    ConfirmationRequired,
    /// `--confirm`: remove the forests, back up the config and delete the state file.
    Confirmed,
}

impl ResetRun {
    fn from_flags(confirm: bool, dry_run: bool) -> Self {
        if dry_run {
            Self::DryRun
        } else if confirm {
            Self::Confirmed
        } else {
            Self::ConfirmationRequired
        }
    }

    /// Whether the run previews the reset, and so reads each forest's dry-run facts.
    fn previews(self) -> bool {
        match self {
            Self::DryRun | Self::ConfirmationRequired => true,
            Self::Confirmed => false,
        }
    }
}

// --- Planning (read-only) ---

/// Plans a reset: observes the config, the state file and the forests, then decides.
fn plan_reset(config_only: bool, run: ResetRun, paths: ResetPaths) -> Result<ResetPlan> {
    let require_utf8 = paths.require_utf8_json_paths;
    let plan = decide_reset_plan(config_only, observe_reset(config_only, run, paths))?;
    if require_utf8 {
        plan.validate_json_paths()?;
    }
    Ok(plan)
}

// --- Observation (read-only) ---

/// Reads what planning a reset needs: whether the config and state files exist at the paths
/// the composition root resolved, and, unless `config_only`, the forests under the config's
/// worktree bases. Every read error, and either path's resolution error, is kept for
/// `decide_reset_plan`.
fn observe_reset(config_only: bool, run: ResetRun, paths: ResetPaths) -> ResetObservation {
    let ResetPaths {
        config_path,
        state_path,
        home,
        ..
    } = paths;
    let files = match (&config_path, &state_path) {
        (Ok(config_path), Ok(state_path)) => Some(observe_reset_files(
            config_path,
            state_path,
            home.as_deref(),
            config_only,
            run,
        )),
        _ => None,
    };
    ResetObservation {
        config_path,
        state_path,
        files,
    }
}

fn observe_reset_files(
    config_path: &Path,
    state_path: &Path,
    home: Option<&str>,
    config_only: bool,
    run: ResetRun,
) -> ResetFilesObservation {
    let config_exists = config_path.exists();
    let state_exists = state_path.exists();
    let config = (!config_only && config_exists).then(|| {
        match crate::config::load_config(config_path, home) {
            Ok(config) => {
                ConfigObservation::Scanned(observe_discovery(config.all_worktree_bases(), run))
            }
            Err(error) => ConfigObservation::Unparsable(error.to_string()),
        }
    });
    ResetFilesObservation {
        config_exists,
        state_exists,
        config,
    }
}

/// Scans each worktree base for forests, keeping each base's error, and observes every forest
/// found, after deduplication, as planning its removal would; a preview also reads what a
/// dry-run of its removal would, into the removal observation's `dry_run`.
fn observe_discovery(bases: Vec<&Path>, run: ResetRun) -> DiscoveryObservation {
    let mut base_failures = Vec::new();
    let mut discovered_forests = Vec::new();
    for base in bases {
        match discover_forests_with_dirs(base) {
            Ok(mut discovered) => discovered_forests.append(&mut discovered),
            Err(error) => base_failures.push(BaseScanFailure {
                base: base.to_path_buf(),
                error: error.to_string(),
            }),
        }
    }
    let forests = dedupe_discovered_forests(discovered_forests)
        .into_iter()
        .map(|discovered| {
            let mut rm = rm::observe_rm_planning(&discovered.dir, &discovered.meta);
            if run.previews() {
                rm.dry_run = Some(rm::observe_rm_dry_run(
                    &discovered.dir,
                    &discovered.meta,
                    &rm.repos,
                ));
            }
            ForestObservation {
                path_exists: discovered.dir.exists(),
                path: discovered.dir,
                meta: discovered.meta,
                rm,
            }
        })
        .collect();
    DiscoveryObservation {
        base_failures,
        forests,
    }
}

// --- Execution (impure) ---

fn execute_reset(
    plan: &ResetPlan,
    now: chrono::DateTime<chrono::Utc>,
    on_progress: Option<&dyn Fn(ResetProgress)>,
) -> ResetResult {
    let mut errors = plan.discovery_errors.clone();
    let mut forest_entries = Vec::new();

    // Remove forests first (while config still exists for reference)
    for forest in &plan.forests {
        let (name, path) = (&forest.name, &forest.path);
        if let Some(cb) = &on_progress {
            cb(ResetProgress::ForestStarting { name, path });
        }

        // Unregister git worktrees before deleting the directory.
        // If repo cleanup fails, keep the forest metadata so users can retry
        // with `git forest rm --force` or inspect the remaining state.
        let mut repos = Vec::new();
        let forest_error_start = errors.len();
        if let Some(error) = forest
            .root_rejection
            .clone()
            .or_else(|| rm::current_forest_root_safety_error(path).map(root_refused))
        {
            errors.push(error);
        } else {
            for repo in &forest.repos {
                assert!(
                    repo.worktree_path.starts_with(&forest.path),
                    "worktree dir {:?} is not inside forest dir {:?}",
                    repo.worktree_path,
                    forest.path
                );
                let (worktree_removed, wt_succeeded) = remove_reset_worktree(repo, &mut errors);
                let branch_deleted = rm::delete_branch(repo, false, wt_succeeded, &mut errors);
                repos.push(repo_reset_entry(repo, worktree_removed, branch_deleted));
            }
        }

        let removed = if errors.len() > forest_error_start || !path.exists() {
            false
        } else if let Some(error) = rm::current_forest_root_safety_error(path) {
            errors.push(CleanupIssue::new(
                CleanupIssueCode::ForestRootRefused,
                error,
            ));
            false
        } else {
            rm::remove_forest_dir_recursively_preserving_meta(path, &mut errors)
        };
        let entry = ForestResetEntry {
            name: name.clone(),
            path: path.clone(),
            removed,
            repos,
            path_exists: path.exists(),
        };

        if let Some(cb) = &on_progress {
            cb(ResetProgress::ForestDone(&entry));
        }
        forest_entries.push(entry);
    }

    let cleanup_succeeded = errors.is_empty();

    let (config_deleted, config_backed_up_to) = if cleanup_succeeded && plan.config_exists {
        backup_file(&plan.config_path, now, &mut errors)
    } else {
        (false, None)
    };

    let state_deleted = if cleanup_succeeded && plan.state_exists {
        delete_file(&plan.state_path, &mut errors)
    } else {
        false
    };

    // The renderers tell a blocked forest from an already missing one by whether its path
    // exists once every step has run.
    for entry in &mut forest_entries {
        entry.path_exists = entry.path.exists();
    }

    ResetResult {
        dry_run: false,
        confirm_required: false,
        config_only: plan.config_only,
        config_file: FileResetEntry {
            path: plan.config_path.clone(),
            existed: plan.config_exists,
            deleted: config_deleted,
            backed_up_to: config_backed_up_to,
        },
        state_file: FileResetEntry {
            path: plan.state_path.clone(),
            existed: plan.state_exists,
            deleted: state_deleted,
            backed_up_to: None,
        },
        forests: forest_entries,
        warnings: plan.warnings.clone(),
        errors,
    }
}

fn remove_reset_worktree(repo: &RepoRmPlan, errors: &mut Vec<CleanupIssue>) -> (RmOutcome, bool) {
    let observed = rm::observe_worktree(&repo.worktree_path, &repo.source, repo.source_exists);
    let missing = match decide_reset_worktree(repo, &observed) {
        ResetWorktreeAction::Refuse(message) => return reset_worktree_refused(message, errors),
        ResetWorktreeAction::Remove => false,
        ResetWorktreeAction::Missing => true,
    };
    if let Err(message) = verify_reset_checkout(repo) {
        return reset_worktree_refused(message, errors);
    }
    if missing {
        return remove_missing_reset_worktree(repo, errors);
    }

    match worktree::remove(&repo.source, &repo.worktree_path, RemoveMode::Force) {
        Ok(()) => (RmOutcome::Success, true),
        Err(_)
            if repo
                .worktree_path
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            remove_missing_reset_worktree(repo, errors)
        }
        Err(e) => {
            let msg = format!(
                "warning: git worktree remove failed for {}: {}",
                repo.worktree_path.to_string_lossy(),
                e
            );
            errors.push(CleanupIssue::new(
                CleanupIssueCode::WorktreeRemoveFailed,
                msg.clone(),
            ));
            (RmOutcome::Failed { error: msg }, false)
        }
    }
}

/// Refuse changed inputs, including a new directory at a previously missing
/// checkout. Git can follow links, so inspect the leaf again after Git reads.
fn verify_reset_checkout(repo: &RepoRmPlan) -> Result<(), String> {
    if repo.source.is_dir() != repo.source_exists || !rm::checkout_matches_plan(repo) {
        return Err(format!(
            "{}: source or checkout changed during reset",
            repo.name
        ));
    }
    match repo.worktree_path.symlink_metadata() {
        Ok(metadata) if !metadata.is_symlink() && repo.worktree_exists => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !repo.worktree_exists => Ok(()),
        Err(e) => Err(format!(
            "{}: could not inspect worktree before reset: {e}",
            repo.name
        )),
        Ok(_) => Err(format!("{}: worktree path changed during reset", repo.name)),
    }
}

fn remove_missing_reset_worktree(
    repo: &RepoRmPlan,
    errors: &mut Vec<CleanupIssue>,
) -> (RmOutcome, bool) {
    match rm::cleanup_missing_worktree_metadata(repo, true) {
        Ok(()) => reset_worktree_missing(),
        Err(rm::MissingWorktreeError::Refused(msg)) => reset_worktree_refused(msg, errors),
        Err(rm::MissingWorktreeError::Stale(msg)) => {
            errors.push(CleanupIssue::new(
                CleanupIssueCode::WorktreeMetadataStale,
                msg.clone(),
            ));
            (RmOutcome::Failed { error: msg }, false)
        }
    }
}

fn delete_file(path: &Path, errors: &mut Vec<CleanupIssue>) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(e) => {
            errors.push(CleanupIssue::new(
                CleanupIssueCode::StateDeleteFailed,
                format!("failed to delete {}: {}", path.display(), e),
            ));
            false
        }
    }
}

/// Rename a file to `<name>.<timestamp>.bak` instead of deleting it.
/// Returns `(removed_from_original_path, backup_path)`.
fn backup_file(
    path: &Path,
    now: chrono::DateTime<chrono::Utc>,
    errors: &mut Vec<CleanupIssue>,
) -> (bool, Option<PathBuf>) {
    let timestamp = now.format("%Y%m%d%H%M%S");
    let file_stem = path.file_name().unwrap_or_default().to_string_lossy();
    let backup_name = format!("{}.{}.bak", file_stem, timestamp);
    let backup_path = path.with_file_name(&backup_name);

    match std::fs::rename(path, &backup_path) {
        Ok(()) => (true, Some(backup_path)),
        Err(e) => {
            errors.push(CleanupIssue::new(
                CleanupIssueCode::ConfigBackupFailed,
                format!(
                    "failed to back up {} to {}: {}",
                    path.display(),
                    backup_path.display(),
                    e
                ),
            ));
            (false, None)
        }
    }
}

// --- Orchestrator ---

/// Resets git-forest: removes the forests (unless `config_only`), backs up the config file at
/// `paths.config_path` and deletes the state file at `paths.state_path`. The composition root
/// resolves both paths; an error resolving either is reported by the reset, like any other
/// read error.
pub fn cmd_reset(
    confirm: bool,
    config_only: bool,
    dry_run: bool,
    paths: ResetPaths,
    now: chrono::DateTime<chrono::Utc>,
    on_progress: Option<&dyn Fn(ResetProgress)>,
) -> Result<ResetResult> {
    let run = ResetRun::from_flags(confirm, dry_run);
    let plan = plan_reset(config_only, run, paths)?;

    Ok(match run {
        ResetRun::DryRun => plan_to_dry_run(&plan),
        ResetRun::ConfirmationRequired => plan_to_confirm_required(&plan),
        ResetRun::Confirmed => execute_reset(&plan, now, on_progress),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forest::write_meta;
    use git_forest_core::paths::RepoName;
    use git_forest_core::plan::reset::RepoResetEntry;
    use std::path::PathBuf;

    /// The application name the tests' config and state directories use.
    const APP_NAME: &str = "git-forest";

    /// The config file in `root`'s XDG config directory, as the composition root resolves it.
    fn resolved_config_path(root: &std::path::Path) -> Result<PathBuf> {
        Ok(root.join("config").join(APP_NAME).join("config.toml"))
    }

    /// The state file in `root`'s XDG state directory, as the composition root resolves it.
    fn resolved_state_path(root: &std::path::Path) -> Result<PathBuf> {
        Ok(root.join("state").join(APP_NAME).join("state.toml"))
    }

    /// What a reset in `root` acts on, as the composition root resolves it. The home is unset:
    /// the tests' configs hold absolute paths.
    fn reset_paths(root: &std::path::Path) -> ResetPaths {
        ResetPaths {
            config_path: resolved_config_path(root),
            state_path: resolved_state_path(root),
            home: None,
            require_utf8_json_paths: false,
        }
    }

    fn write_reset_config(
        tmp_root: &std::path::Path,
        worktree_base: &std::path::Path,
        repo_path: &std::path::Path,
        repo_name: &str,
    ) {
        let config_dir = tmp_root.join("config").join(APP_NAME);
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_content = format!(
            r#"
default_template = "default"

[template.default]
worktree_base = "{}"
base_branch = "main"
feature_branch_template = "testuser/{{name}}"

[[template.default.repos]]
path = "{}"
name = "{}"
"#,
            worktree_base.display(),
            repo_path.display(),
            repo_name,
        );
        std::fs::write(config_dir.join("config.toml"), &config_content).unwrap();
    }

    #[test]
    fn format_reset_human_confirm_required() {
        let result = ResetResult {
            dry_run: false,
            confirm_required: true,
            config_only: false,
            config_file: FileResetEntry {
                path: PathBuf::from("/tmp/config/git-forest/config.toml"),
                existed: true,
                deleted: true,
                backed_up_to: Some(PathBuf::from("/tmp/config/git-forest/config.toml.bak")),
            },
            state_file: FileResetEntry {
                path: PathBuf::from("/tmp/state/git-forest/state.toml"),
                existed: true,
                deleted: true,
                backed_up_to: None,
            },
            forests: vec![ForestResetEntry {
                name: "my-feature".to_string(),
                path: PathBuf::from("/tmp/worktrees/my-feature"),
                removed: true,
                repos: vec![],
                path_exists: false,
            }],
            warnings: vec![],
            errors: vec![],
        };

        let output = format_reset_human(&result);
        assert!(output.contains("would be deleted"));
        assert!(output.contains("would remove"));
        assert!(output.contains("would back up"), "output: {}", output);
        assert!(output.contains("would delete")); // state file
        assert!(output.contains("Pass --confirm to proceed"));
    }

    #[test]
    fn format_reset_human_dry_run() {
        let result = ResetResult {
            dry_run: true,
            confirm_required: false,
            config_only: false,
            config_file: FileResetEntry {
                path: PathBuf::from("/tmp/config.toml"),
                existed: true,
                deleted: true,
                backed_up_to: Some(PathBuf::from("/tmp/config.toml.bak")),
            },
            state_file: FileResetEntry {
                path: PathBuf::from("/tmp/state.toml"),
                existed: false,
                deleted: false,
                backed_up_to: None,
            },
            forests: vec![],
            warnings: vec![],
            errors: vec![],
        };

        let output = format_reset_human(&result);
        assert!(output.contains("Dry run"));
        assert!(output.contains("would back up"), "output: {}", output);
        assert!(output.contains("not found")); // state file
    }

    #[test]
    fn format_reset_human_success() {
        let result = ResetResult {
            dry_run: false,
            confirm_required: false,
            config_only: false,
            config_file: FileResetEntry {
                path: PathBuf::from("/tmp/config.toml"),
                existed: true,
                deleted: true,
                backed_up_to: Some(PathBuf::from("/tmp/config.toml.20260101.bak")),
            },
            state_file: FileResetEntry {
                path: PathBuf::from("/tmp/state.toml"),
                existed: true,
                deleted: true,
                backed_up_to: None,
            },
            forests: vec![ForestResetEntry {
                name: "test".to_string(),
                path: PathBuf::from("/tmp/worktrees/test"),
                removed: true,
                repos: vec![],
                path_exists: false,
            }],
            warnings: vec![],
            errors: vec![],
        };

        let output = format_reset_human(&result);
        assert!(output.contains("Reset complete"));
        assert!(output.contains("removed"));
        assert!(
            output.contains("backed up to"),
            "config should be backed up: {}",
            output
        );
        assert!(output.contains("deleted")); // state file
    }

    #[test]
    fn format_reset_human_with_errors() {
        let result = ResetResult {
            dry_run: false,
            confirm_required: false,
            config_only: false,
            config_file: FileResetEntry {
                path: PathBuf::from("/tmp/config.toml"),
                existed: true,
                deleted: false,
                backed_up_to: None,
            },
            state_file: FileResetEntry {
                path: PathBuf::from("/tmp/state.toml"),
                existed: true,
                deleted: true,
                backed_up_to: None,
            },
            forests: vec![],
            warnings: vec![],
            errors: vec![CleanupIssue::new(
                CleanupIssueCode::ConfigBackupFailed,
                "failed to delete config".to_string(),
            )],
        };

        let output = format_reset_human(&result);
        assert!(output.contains("with errors"));
        assert!(output.contains("Errors:"));
    }

    #[test]
    fn format_reset_human_config_only() {
        let result = ResetResult {
            dry_run: false,
            confirm_required: false,
            config_only: true,
            config_file: FileResetEntry {
                path: PathBuf::from("/tmp/config.toml"),
                existed: true,
                deleted: true,
                backed_up_to: Some(PathBuf::from("/tmp/config.toml.20260101.bak")),
            },
            state_file: FileResetEntry {
                path: PathBuf::from("/tmp/state.toml"),
                existed: true,
                deleted: true,
                backed_up_to: None,
            },
            forests: vec![],
            warnings: vec![],
            errors: vec![],
        };

        let output = format_reset_human(&result);
        assert!(output.contains("Reset complete"));
        assert!(!output.contains("Forests:"));
    }

    #[test]
    fn format_reset_human_with_warnings() {
        let result = ResetResult {
            dry_run: false,
            confirm_required: false,
            config_only: false,
            config_file: FileResetEntry {
                path: PathBuf::from("/tmp/config.toml"),
                existed: true,
                deleted: true,
                backed_up_to: None,
            },
            state_file: FileResetEntry {
                path: PathBuf::from("/tmp/state.toml"),
                existed: false,
                deleted: false,
                backed_up_to: None,
            },
            forests: vec![],
            warnings: vec!["config could not be parsed".to_string()],
            errors: vec![],
        };

        let output = format_reset_human(&result);
        assert!(output.contains("Warnings:"));
        assert!(output.contains("config could not be parsed"));
    }

    #[test]
    fn format_reset_human_reports_repo_branch_cleanup() {
        let result = ResetResult {
            dry_run: true,
            confirm_required: false,
            config_only: false,
            config_file: FileResetEntry {
                path: PathBuf::from("/tmp/config.toml"),
                existed: true,
                deleted: true,
                backed_up_to: None,
            },
            state_file: FileResetEntry {
                path: PathBuf::from("/tmp/state.toml"),
                existed: false,
                deleted: false,
                backed_up_to: None,
            },
            forests: vec![ForestResetEntry {
                name: "reset-repro".to_string(),
                path: PathBuf::from("/tmp/worktrees/reset-repro"),
                removed: true,
                repos: vec![RepoResetEntry {
                    name: RepoName::new("repo-a".to_string()).unwrap(),
                    branch: "forest/reset-repro".to_string(),
                    branch_created: true,
                    worktree_removed: RmOutcome::Success,
                    branch_deleted: RmOutcome::Success,
                }],
                path_exists: false,
            }],
            warnings: vec![],
            errors: vec![],
        };

        let output = format_reset_human(&result);
        assert!(output
            .contains("repo-a: would remove worktree, would delete branch forest/reset-repro"));
    }

    // --- Integration tests ---

    #[test]
    fn reset_nothing_to_do() {
        let tmp = tempfile::tempdir().unwrap();

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("nothing to reset"));
    }

    #[cfg(unix)]
    #[test]
    fn json_config_only_reset_rejects_unrepresentable_paths_before_mutation() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let config = resolved_config_path(tmp.path()).unwrap();
        let state = resolved_state_path(tmp.path()).unwrap();
        for file in [&config, &state] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "keep").unwrap();
        }
        for bad_config in [true, false] {
            let mut paths = reset_paths(tmp.path());
            paths.require_utf8_json_paths = true;
            let bad = tmp.path().join(std::ffi::OsStr::from_bytes(b"bad-\xff"));
            if bad_config {
                paths.config_path = Ok(bad);
            } else {
                paths.state_path = Ok(bad);
            }
            let error = cmd_reset(true, true, false, paths, chrono::Utc::now(), None).unwrap_err();
            assert!(error.to_string().contains("UTF-8"));
            assert!(config.exists() && state.exists());
        }
    }

    #[test]
    fn reset_deletes_config_and_state() {
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config").join(APP_NAME);
        let state_dir = tmp.path().join("state").join(APP_NAME);
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();

        let config_content = r#"
default_template = "default"

[template.default]
worktree_base = "/tmp/nonexistent-worktrees"
base_branch = "main"
feature_branch_template = "test/{name}"

[[template.default.repos]]
path = "/tmp/nonexistent-repo"
"#;
        std::fs::write(config_dir.join("config.toml"), config_content).unwrap();
        std::fs::write(state_dir.join("state.toml"), "").unwrap();

        let result = cmd_reset(
            true,
            true,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();

        assert!(!result.dry_run);
        assert!(result.config_file.deleted);
        assert!(result.config_file.backed_up_to.is_some());
        assert!(result.config_file.backed_up_to.as_ref().unwrap().exists());
        assert!(result.state_file.deleted);
        assert!(!config_dir.join("config.toml").exists());
        assert!(!state_dir.join("state.toml").exists());
    }

    #[test]
    fn reset_confirm_required_without_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config").join(APP_NAME);
        std::fs::create_dir_all(&config_dir).unwrap();

        let config_content = r#"
default_template = "default"

[template.default]
worktree_base = "/tmp/nonexistent-worktrees"
base_branch = "main"
feature_branch_template = "test/{name}"

[[template.default.repos]]
path = "/tmp/nonexistent-repo"
"#;
        std::fs::write(config_dir.join("config.toml"), config_content).unwrap();

        let result = cmd_reset(
            false,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(result.confirm_required);
        assert!(config_dir.join("config.toml").exists());
    }

    #[test]
    fn reset_dry_run_no_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config").join(APP_NAME);
        std::fs::create_dir_all(&config_dir).unwrap();

        let config_content = r#"
default_template = "default"

[template.default]
worktree_base = "/tmp/nonexistent-worktrees"
base_branch = "main"
feature_branch_template = "test/{name}"

[[template.default.repos]]
path = "/tmp/nonexistent-repo"
"#;
        std::fs::write(config_dir.join("config.toml"), config_content).unwrap();

        let result = cmd_reset(
            false,
            false,
            true,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(result.dry_run);
        assert!(config_dir.join("config.toml").exists());
    }

    #[test]
    fn reset_removes_forests() {
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config").join(APP_NAME);
        let worktree_base = tmp.path().join("worktrees");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&worktree_base).unwrap();

        let forest_dir = worktree_base.join("my-feature");
        std::fs::create_dir_all(&forest_dir).unwrap();
        let meta = git_forest_core::meta::ForestMeta {
            name: git_forest_core::paths::ForestName::new("my-feature".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: git_forest_core::meta::ForestMode::Feature,
            disposable_root_entries: vec![],
            repos: vec![],
        };
        write_meta(
            &meta,
            &forest_dir.join(git_forest_core::meta::META_FILENAME),
        )
        .unwrap();

        let config_content = format!(
            r#"
default_template = "default"

[template.default]
worktree_base = "{}"
base_branch = "main"
feature_branch_template = "test/{{name}}"

[[template.default.repos]]
path = "/tmp/nonexistent-repo"
"#,
            worktree_base.display()
        );
        std::fs::write(config_dir.join("config.toml"), &config_content).unwrap();

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();

        assert!(!result.dry_run);
        assert_eq!(result.forests.len(), 1);
        assert!(result.forests[0].removed);
        assert!(!forest_dir.exists());
        assert!(result.errors.is_empty());
    }

    #[test]
    fn observe_reset_reads_dry_run_facts_only_for_a_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree_base = tmp.path().join("worktrees");
        let forest_dir = worktree_base.join("my-feature");
        std::fs::create_dir_all(&forest_dir).unwrap();
        let meta = git_forest_core::meta::ForestMeta {
            name: git_forest_core::paths::ForestName::new("my-feature".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: git_forest_core::meta::ForestMode::Feature,
            disposable_root_entries: vec![],
            repos: vec![],
        };
        write_meta(
            &meta,
            &forest_dir.join(git_forest_core::meta::META_FILENAME),
        )
        .unwrap();
        write_reset_config(
            tmp.path(),
            &worktree_base,
            &tmp.path().join("nonexistent-repo"),
            "nonexistent-repo",
        );

        let reads_dry_run_facts = |run: ResetRun| {
            let files = observe_reset(false, run, reset_paths(tmp.path()))
                .files
                .expect("both paths resolve");
            let Some(ConfigObservation::Scanned(discovery)) = files.config else {
                panic!("the config's worktree base is scanned");
            };
            assert_eq!(discovery.forests.len(), 1);
            discovery.forests[0].rm.dry_run.is_some()
        };

        assert!(reads_dry_run_facts(ResetRun::DryRun));
        assert!(reads_dry_run_facts(ResetRun::ConfirmationRequired));
        assert!(!reads_dry_run_facts(ResetRun::Confirmed));
    }

    #[cfg(unix)]
    #[test]
    fn reset_preserves_metadata_when_parent_prevents_final_directory_removal() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config").join(APP_NAME);
        let worktree_base = tmp.path().join("worktrees");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&worktree_base).unwrap();

        let forest_dir = worktree_base.join("recoverable-reset");
        std::fs::create_dir_all(&forest_dir).unwrap();
        let meta = git_forest_core::meta::ForestMeta {
            name: git_forest_core::paths::ForestName::new("recoverable-reset".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: git_forest_core::meta::ForestMode::Feature,
            disposable_root_entries: vec![],
            repos: vec![],
        };
        let meta_path = forest_dir.join(git_forest_core::meta::META_FILENAME);
        write_meta(&meta, &meta_path).unwrap();
        std::fs::write(forest_dir.join("residue.txt"), "discard during reset").unwrap();

        let config_content = format!(
            r#"
default_template = "default"

[template.default]
worktree_base = "{}"
base_branch = "main"
feature_branch_template = "test/{{name}}"

[[template.default.repos]]
path = "/tmp/nonexistent-repo"
"#,
            worktree_base.display()
        );
        let config_path = config_dir.join("config.toml");
        std::fs::write(&config_path, &config_content).unwrap();

        let original_permissions = std::fs::metadata(&worktree_base).unwrap().permissions();
        std::fs::set_permissions(&worktree_base, std::fs::Permissions::from_mode(0o555)).unwrap();
        let permission_probe = worktree_base.join("permission-probe");
        if std::fs::write(&permission_probe, "probe").is_ok() {
            std::fs::set_permissions(&worktree_base, original_permissions).unwrap();
            std::fs::remove_file(permission_probe).unwrap();
            return;
        }

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        std::fs::set_permissions(&worktree_base, original_permissions).unwrap();

        assert!(!result.forests[0].removed);
        assert!(rm::legacy_error_lines(&result.errors)
            .iter()
            .any(|error| error.contains("failed to stage forest metadata")));
        assert!(meta_path.exists());
        assert!(forest_dir.join("residue.txt").exists());
        assert!(config_path.exists());

        let retry = cmd_reset(
            false,
            false,
            true,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert_eq!(retry.forests.len(), 1);
        assert_eq!(retry.forests[0].path, forest_dir);
    }

    #[test]
    fn reset_corrupt_metadata_blocks_config_and_state_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree_base = tmp.path().join("worktrees");
        let forest_dir = worktree_base.join("corrupt-forest");
        std::fs::create_dir_all(&forest_dir).unwrap();
        std::fs::write(
            forest_dir.join(git_forest_core::meta::META_FILENAME),
            "not valid metadata",
        )
        .unwrap();
        write_reset_config(
            tmp.path(),
            &worktree_base,
            Path::new("/tmp/nonexistent-repo"),
            "repo-a",
        );
        let config_path = tmp.path().join("config").join(APP_NAME).join("config.toml");
        let state_path = tmp.path().join("state").join(APP_NAME).join("state.toml");
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        std::fs::write(&state_path, "").unwrap();

        let dry_run = cmd_reset(
            false,
            false,
            true,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();

        assert!(!dry_run.config_file.deleted);
        assert!(!dry_run.state_file.deleted);
        assert!(rm::legacy_error_lines(&dry_run.errors)
            .iter()
            .any(
                |error| error.contains("could not safely scan worktree base")
                    && error.contains("could not read forest metadata")
            ));

        let actual = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();

        assert!(!actual.config_file.deleted);
        assert!(!actual.state_file.deleted);
        assert!(config_path.exists());
        assert!(state_path.exists());
        assert!(forest_dir.exists());
    }

    #[test]
    fn reset_staged_metadata_blocks_config_and_state_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree_base = tmp.path().join("worktrees");
        std::fs::create_dir_all(worktree_base.join("interrupted-forest")).unwrap();
        let staged_meta = worktree_base.join(format!(
            "{}999999",
            git_forest_core::meta::STAGED_META_PREFIX
        ));
        std::fs::write(&staged_meta, "recoverable metadata").unwrap();
        write_reset_config(
            tmp.path(),
            &worktree_base,
            Path::new("/tmp/nonexistent-repo"),
            "repo-a",
        );
        let config_path = tmp.path().join("config").join(APP_NAME).join("config.toml");

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();

        assert!(!result.config_file.deleted);
        assert!(rm::legacy_error_lines(&result.errors).iter().any(|error| {
            error.contains("could not safely scan worktree base")
                && error.contains("found staged forest metadata")
        }));
        assert!(config_path.exists());
        assert!(staged_meta.exists());
        assert!(worktree_base.join("interrupted-forest").exists());
    }

    #[cfg(unix)]
    #[test]
    fn reset_inaccessible_worktree_base_blocks_config_and_state_cleanup() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let blocked_parent = tmp.path().join("blocked");
        let worktree_base = blocked_parent.join("worktrees");
        let forest_dir = worktree_base.join("hidden-forest");
        std::fs::create_dir_all(&forest_dir).unwrap();
        let meta = git_forest_core::meta::ForestMeta {
            name: git_forest_core::paths::ForestName::new("hidden-forest".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: git_forest_core::meta::ForestMode::Feature,
            disposable_root_entries: vec![],
            repos: vec![],
        };
        write_meta(
            &meta,
            &forest_dir.join(git_forest_core::meta::META_FILENAME),
        )
        .unwrap();
        write_reset_config(
            tmp.path(),
            &worktree_base,
            Path::new("/tmp/nonexistent-repo"),
            "repo-a",
        );
        let config_path = tmp.path().join("config").join(APP_NAME).join("config.toml");
        let state_path = tmp.path().join("state").join(APP_NAME).join("state.toml");
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        std::fs::write(&state_path, "").unwrap();

        let original_permissions = std::fs::metadata(&blocked_parent).unwrap().permissions();
        std::fs::set_permissions(&blocked_parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&worktree_base).is_ok() {
            std::fs::set_permissions(&blocked_parent, original_permissions).unwrap();
            return;
        }

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        std::fs::set_permissions(&blocked_parent, original_permissions).unwrap();

        assert!(!result.config_file.deleted);
        assert!(!result.state_file.deleted);
        assert!(rm::legacy_error_lines(&result.errors).iter().any(|error| {
            error.contains("could not safely scan worktree base")
                && error.contains("could not read worktree base")
        }));
        assert!(config_path.exists());
        assert!(state_path.exists());
        assert!(forest_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn reset_dangling_worktree_base_symlink_blocks_config_and_state_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let worktree_target = tmp.path().join("worktrees");
        let worktree_base = tmp.path().join("worktrees-link");
        let forest_dir = worktree_target.join("offline-forest");
        std::fs::create_dir_all(&forest_dir).unwrap();
        let meta = git_forest_core::meta::ForestMeta {
            name: git_forest_core::paths::ForestName::new("offline-forest".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: git_forest_core::meta::ForestMode::Feature,
            disposable_root_entries: vec![],
            repos: vec![],
        };
        write_meta(
            &meta,
            &forest_dir.join(git_forest_core::meta::META_FILENAME),
        )
        .unwrap();
        std::os::unix::fs::symlink(&worktree_target, &worktree_base).unwrap();
        write_reset_config(
            tmp.path(),
            &worktree_base,
            Path::new("/tmp/nonexistent-repo"),
            "repo-a",
        );
        let config_path = tmp.path().join("config").join(APP_NAME).join("config.toml");
        let state_path = tmp.path().join("state").join(APP_NAME).join("state.toml");
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        std::fs::write(&state_path, "").unwrap();
        let offline_target = tmp.path().join("worktrees-offline");
        std::fs::rename(&worktree_target, &offline_target).unwrap();

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();

        assert!(!result.config_file.deleted);
        assert!(!result.state_file.deleted);
        assert!(rm::legacy_error_lines(&result.errors).iter().any(|error| {
            error.contains("could not safely scan worktree base")
                && error.contains("could not read worktree base")
        }));
        assert!(config_path.exists());
        assert!(state_path.exists());
        assert!(offline_target.join("offline-forest").exists());
    }

    #[test]
    fn reset_uses_discovered_forest_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config").join(APP_NAME);
        let worktree_base = tmp.path().join("worktrees");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&worktree_base).unwrap();

        let forest_dir = worktree_base.join("actual-dir");
        std::fs::create_dir_all(&forest_dir).unwrap();
        let meta = git_forest_core::meta::ForestMeta {
            name: git_forest_core::paths::ForestName::new("metadata-name".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: git_forest_core::meta::ForestMode::Feature,
            disposable_root_entries: vec![],
            repos: vec![],
        };
        write_meta(
            &meta,
            &forest_dir.join(git_forest_core::meta::META_FILENAME),
        )
        .unwrap();

        let config_content = format!(
            r#"
default_template = "default"

[template.default]
worktree_base = "{}"
base_branch = "main"
feature_branch_template = "test/{{name}}"

[[template.default.repos]]
path = "/tmp/nonexistent-repo"
"#,
            worktree_base.display()
        );
        std::fs::write(config_dir.join("config.toml"), &config_content).unwrap();

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();

        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.forests[0].path, forest_dir);
        assert!(result.forests[0].removed);
        assert!(!forest_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn reset_deduplicates_symlinked_worktree_bases() {
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config").join(APP_NAME);
        let worktree_base = tmp.path().join("worktrees");
        let worktree_base_alias = tmp.path().join("worktrees-alias");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&worktree_base).unwrap();
        std::os::unix::fs::symlink(&worktree_base, &worktree_base_alias).unwrap();

        let forest_dir = worktree_base.join("dedupe-me");
        std::fs::create_dir_all(&forest_dir).unwrap();
        let meta = git_forest_core::meta::ForestMeta {
            name: git_forest_core::paths::ForestName::new("dedupe-me".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: git_forest_core::meta::ForestMode::Feature,
            disposable_root_entries: vec![],
            repos: vec![],
        };
        write_meta(
            &meta,
            &forest_dir.join(git_forest_core::meta::META_FILENAME),
        )
        .unwrap();

        let config_content = format!(
            r#"
default_template = "default"

[template.default]
worktree_base = "{}"
base_branch = "main"
feature_branch_template = "test/{{name}}"

[[template.default.repos]]
path = "/tmp/nonexistent-repo"

[template.alias]
worktree_base = "{}"
base_branch = "main"
feature_branch_template = "test/{{name}}"

[[template.alias.repos]]
path = "/tmp/nonexistent-repo"
"#,
            worktree_base.display(),
            worktree_base_alias.display()
        );
        std::fs::write(config_dir.join("config.toml"), &config_content).unwrap();

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();

        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.forests.len(), 1);
        assert_eq!(result.forests[0].path, forest_dir);
        assert!(result.forests[0].removed);
        assert!(!forest_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn reset_refuses_symlinked_forest_before_mutation() {
        use crate::commands::new::{cmd_new, NewInputs};
        use crate::testutil::TestEnv;
        use git_forest_core::meta::{ForestMode, META_FILENAME};

        let env = TestEnv::new();
        let repo = env.create_repo_with_remote("repo-reset-symlink");
        let tmpl = env.default_template(&["repo-reset-symlink"]);
        cmd_new(
            NewInputs {
                name: "reset-symlink".to_string(),
                mode: ForestMode::Feature,
                branch_override: None,
                repo_branches: vec![],
                no_fetch: true,
                dry_run: false,
            },
            &tmpl,
        )
        .unwrap();

        let base = env.worktree_base();
        let forest_alias = base.join("reset-symlink");
        let target = env.root().join("relocated-reset-symlink");
        std::fs::rename(&forest_alias, &target).unwrap();
        std::os::unix::fs::symlink(&target, &forest_alias).unwrap();

        let tmp_root = base.parent().unwrap();
        write_reset_config(tmp_root, &base, &repo, "repo-reset-symlink");
        let config_file = tmp_root.join("config").join(APP_NAME).join("config.toml");
        let state_dir = tmp_root.join("state").join(APP_NAME);
        std::fs::create_dir_all(&state_dir).unwrap();
        let state_file = state_dir.join("state.toml");
        std::fs::write(&state_file, "").unwrap();
        let branch_ref = "refs/heads/testuser/reset-symlink";

        let dry_run = cmd_reset(
            false,
            false,
            true,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(!dry_run.forests[0].removed);
        assert!(dry_run.forests[0].repos.is_empty());
        assert!(rm::legacy_error_lines(&dry_run.errors)
            .iter()
            .any(|error| error.contains("forest removal refused") && error.contains("symlink")));
        assert!(!dry_run.config_file.deleted);
        assert!(!dry_run.state_file.deleted);

        let actual = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(!actual.forests[0].removed);
        assert!(actual.forests[0].repos.is_empty());
        assert!(rm::legacy_error_lines(&actual.errors)
            .iter()
            .any(|error| error.contains("forest removal refused") && error.contains("symlink")));
        assert!(forest_alias
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(target.join("repo-reset-symlink").exists());
        assert!(target.join(META_FILENAME).exists());
        assert!(crate::git::ref_exists(&repo, branch_ref).unwrap());
        assert!(config_file.exists());
        assert!(state_file.exists());
    }

    #[test]
    fn reset_config_only_leaves_forests() {
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config").join(APP_NAME);
        let worktree_base = tmp.path().join("worktrees");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&worktree_base).unwrap();

        let forest_dir = worktree_base.join("my-feature");
        std::fs::create_dir_all(&forest_dir).unwrap();
        let meta = git_forest_core::meta::ForestMeta {
            name: git_forest_core::paths::ForestName::new("my-feature".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: git_forest_core::meta::ForestMode::Feature,
            disposable_root_entries: vec![],
            repos: vec![],
        };
        write_meta(
            &meta,
            &forest_dir.join(git_forest_core::meta::META_FILENAME),
        )
        .unwrap();

        let config_content = format!(
            r#"
default_template = "default"

[template.default]
worktree_base = "{}"
base_branch = "main"
feature_branch_template = "test/{{name}}"

[[template.default.repos]]
path = "/tmp/nonexistent-repo"
"#,
            worktree_base.display()
        );
        std::fs::write(config_dir.join("config.toml"), &config_content).unwrap();

        let result = cmd_reset(
            true,
            true,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();

        assert!(result.config_only);
        assert!(result.forests.is_empty());
        assert!(result.config_file.deleted);
        assert!(forest_dir.exists());
    }

    #[test]
    fn reset_unparseable_config_warns() {
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config").join(APP_NAME);
        std::fs::create_dir_all(&config_dir).unwrap();

        std::fs::write(config_dir.join("config.toml"), "this is not valid toml [[[").unwrap();

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();

        assert!(!result.warnings.is_empty());
        assert!(result.warnings[0].contains("could not be parsed"));
        assert!(result.config_file.deleted);
        assert!(result.config_file.backed_up_to.is_some());
        assert!(!config_dir.join("config.toml").exists());
    }

    // --- Bug reproduction tests ---
    // These tests document bugs where reset leaves stale git worktree
    // registrations, causing `git forest new` to fail on re-creation.

    /// After reset, git worktree registrations should be cleaned up so that
    /// creating a new forest with the same repo reuses the branch name cleanly.
    #[test]
    fn reset_cleans_up_git_worktree_registrations() {
        use crate::commands::new::{cmd_new, NewInputs};
        use crate::testutil::TestEnv;
        use git_forest_core::meta::ForestMode;

        let env = TestEnv::new();
        let repo_a = env.create_repo_with_remote("repo-a");
        let tmpl = env.default_template(&["repo-a"]);

        // 1. Create a forest (registers worktrees in repo-a's .git/worktrees/)
        let inputs = NewInputs {
            name: "wt-cleanup-test".to_string(),
            mode: ForestMode::Feature,
            branch_override: None,
            repo_branches: vec![],
            no_fetch: true,
            dry_run: false,
        };
        let result = cmd_new(inputs, &tmpl).unwrap();
        assert!(!result.dry_run);

        // Verify the worktree is registered in git
        let wt_list = crate::git::git(&repo_a, &["worktree", "list"]).unwrap();
        assert!(
            wt_list.contains("wt-cleanup-test"),
            "worktree should be registered after new: {}",
            wt_list
        );

        // 2. Write config so reset can find the forest
        let base = env.worktree_base();
        let tmp_root = base.parent().unwrap();
        let config_dir = tmp_root.join("config").join(APP_NAME);
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_content = format!(
            r#"
default_template = "default"

[template.default]
worktree_base = "{}"
base_branch = "main"
feature_branch_template = "testuser/{{name}}"

[[template.default.repos]]
path = "{}"
name = "repo-a"
"#,
            base.display(),
            repo_a.display(),
        );
        std::fs::write(config_dir.join("config.toml"), &config_content).unwrap();

        // 3. Reset — should delete forest directory AND clean up worktree registrations
        let reset_result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert_eq!(reset_result.forests.len(), 1);
        assert!(reset_result.forests[0].removed);

        // 4. Verify git no longer has a stale worktree registration
        let wt_list_after = crate::git::git(&repo_a, &["worktree", "list"]).unwrap();
        assert!(
            !wt_list_after.contains("wt-cleanup-test"),
            "stale worktree registration should be cleaned up after reset, but got: {}",
            wt_list_after
        );
    }

    #[test]
    fn reset_deletes_forest_created_branches() {
        use crate::commands::new::{cmd_new, NewInputs};
        use crate::testutil::TestEnv;
        use git_forest_core::meta::ForestMode;

        let env = TestEnv::new();
        let repo = env.create_repo_with_remote("repo-reset-branch");
        let tmpl = env.default_template(&["repo-reset-branch"]);

        cmd_new(
            NewInputs {
                name: "reset-repro".to_string(),
                mode: ForestMode::Review,
                branch_override: None,
                repo_branches: vec![],
                no_fetch: true,
                dry_run: false,
            },
            &tmpl,
        )
        .unwrap();

        let branch_ref = "refs/heads/forest/reset-repro";
        assert!(crate::git::ref_exists(&repo, branch_ref).unwrap());
        let branch_worktree = crate::git::git(
            &repo,
            &["for-each-ref", "--format=%(worktreepath)", branch_ref],
        )
        .unwrap();
        assert!(
            branch_worktree.ends_with("worktrees/reset-repro/repo-reset-branch"),
            "branch should be checked out in the forest worktree: {}",
            branch_worktree
        );

        let base = env.worktree_base();
        let tmp_root = base.parent().unwrap();
        write_reset_config(tmp_root, &base, &repo, "repo-reset-branch");

        let reset_result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(reset_result.errors.is_empty(), "{:?}", reset_result.errors);
        assert!(reset_result.forests[0].removed);
        assert!(matches!(
            reset_result.forests[0].repos[0].branch_deleted,
            RmOutcome::Success
        ));
        assert!(!base.join("reset-repro").exists());
        assert!(!crate::git::ref_exists(&repo, branch_ref).unwrap());
    }

    #[test]
    fn reset_preserves_metadata_when_branch_deletion_fails() {
        use crate::commands::new::{cmd_new, NewInputs};
        use crate::testutil::TestEnv;
        use git_forest_core::meta::ForestMode;

        let env = TestEnv::new();
        let repo = env.create_repo_with_remote("repo-unmerged-branch");
        let tmpl = env.default_template(&["repo-unmerged-branch"]);

        cmd_new(
            NewInputs {
                name: "reset-unmerged".to_string(),
                mode: ForestMode::Review,
                branch_override: None,
                repo_branches: vec![],
                no_fetch: true,
                dry_run: false,
            },
            &tmpl,
        )
        .unwrap();

        let base = env.worktree_base();
        let forest_dir = base.join("reset-unmerged");
        let worktree = forest_dir.join("repo-unmerged-branch");
        std::fs::write(worktree.join("unmerged.txt"), "keep me").unwrap();
        crate::git::git(&worktree, &["add", "unmerged.txt"]).unwrap();
        crate::git::git(
            &worktree,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@test.com",
                "commit",
                "-m",
                "unmerged forest work",
            ],
        )
        .unwrap();

        let tmp_root = base.parent().unwrap();
        write_reset_config(tmp_root, &base, &repo, "repo-unmerged-branch");
        let state_dir = tmp_root.join("state").join(APP_NAME);
        std::fs::create_dir_all(&state_dir).unwrap();
        let state_file = state_dir.join("state.toml");
        std::fs::write(&state_file, "").unwrap();
        let config_file = tmp_root.join("config").join(APP_NAME).join("config.toml");

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(
            rm::legacy_error_lines(&result.errors)
                .iter()
                .any(|error| error.contains("not fully merged")),
            "{:?}",
            result.errors
        );
        assert!(!result.forests[0].removed);
        assert!(
            forest_dir.exists(),
            "forest metadata should remain retryable"
        );
        assert!(config_file.exists(), "config should remain for retry");
        assert!(
            state_file.exists(),
            "state should remain when reset is incomplete"
        );
        assert!(crate::git::ref_exists(&repo, "refs/heads/forest/reset-unmerged").unwrap());

        let summary = format_reset_summary(&result);
        assert!(summary.contains("Config: preserved"), "{}", summary);
        assert!(summary.contains("State:  preserved"), "{}", summary);
    }

    #[test]
    fn reset_dry_run_reports_planned_branch_deletion_in_json() {
        use crate::commands::new::{cmd_new, NewInputs};
        use crate::testutil::TestEnv;
        use git_forest_core::meta::ForestMode;

        let env = TestEnv::new();
        let repo = env.create_repo_with_remote("repo-reset-dry-run");
        let tmpl = env.default_template(&["repo-reset-dry-run"]);

        cmd_new(
            NewInputs {
                name: "reset-dry-run".to_string(),
                mode: ForestMode::Review,
                branch_override: None,
                repo_branches: vec![],
                no_fetch: true,
                dry_run: false,
            },
            &tmpl,
        )
        .unwrap();

        let base = env.worktree_base();
        let tmp_root = base.parent().unwrap();
        write_reset_config(tmp_root, &base, &repo, "repo-reset-dry-run");

        let result = cmd_reset(
            false,
            false,
            true,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(
            json["forests"][0]["repos"][0]["branch"],
            "forest/reset-dry-run"
        );
        assert_eq!(json["forests"][0]["repos"][0]["branch_created"], true);
        assert_eq!(
            json["forests"][0]["repos"][0]["branch_deleted"]["status"],
            "success"
        );
        assert!(crate::git::ref_exists(&repo, "refs/heads/forest/reset-dry-run").unwrap());
        assert!(base.join("reset-dry-run").exists());
    }

    #[test]
    fn reset_dry_run_reports_source_missing_as_top_level_error() {
        use git_forest_core::meta::{ForestMeta, ForestMode, RepoMeta, META_FILENAME};
        use git_forest_core::paths::{AbsolutePath, ForestName};

        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config").join(APP_NAME);
        let worktree_base = tmp.path().join("worktrees");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&worktree_base).unwrap();

        let forest_dir = worktree_base.join("source-missing");
        std::fs::create_dir_all(forest_dir.join("repo-missing-source")).unwrap();
        let missing_source =
            AbsolutePath::new(tmp.path().join("src").join("missing-source")).unwrap();
        let meta = ForestMeta {
            name: ForestName::new("source-missing".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: ForestMode::Review,
            disposable_root_entries: vec![],
            repos: vec![RepoMeta {
                name: RepoName::new("repo-missing-source".to_string()).unwrap(),
                source: missing_source,
                branch: "forest/source-missing".to_string(),
                base_branch: "main".to_string(),
                remote: Some("origin".to_string()),
                branch_created: true,
            }],
        };
        write_meta(&meta, &forest_dir.join(META_FILENAME)).unwrap();

        let config_content = format!(
            r#"
default_template = "default"

[template.default]
worktree_base = "{}"
base_branch = "main"
feature_branch_template = "testuser/{{name}}"

[[template.default.repos]]
path = "{}"
name = "repo-missing-source"
"#,
            worktree_base.display(),
            tmp.path().join("src").join("missing-source").display(),
        );
        std::fs::write(config_dir.join("config.toml"), &config_content).unwrap();

        let result = cmd_reset(
            false,
            false,
            true,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(!result.errors.is_empty());
        assert!(matches!(
            result.forests[0].repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(!result.forests[0].removed);
        assert!(!result.config_file.deleted);

        let output = format_reset_human(&result);
        assert!(output.contains("source-missing: blocked"), "{}", output);
        assert!(output.contains("Config: blocked"), "{}", output);

        let confirm_result = cmd_reset(
            false,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(!confirm_result.confirm_required);
        let confirm_output = format_reset_human(&confirm_result);
        assert!(
            !confirm_output.contains("Pass --confirm to proceed"),
            "{}",
            confirm_output
        );
        assert!(
            confirm_output.contains("Reset blocked by errors."),
            "{}",
            confirm_output
        );
    }

    #[test]
    fn reset_source_missing_and_worktree_missing_matches_dry_run() {
        use git_forest_core::meta::{ForestMeta, ForestMode, RepoMeta, META_FILENAME};
        use git_forest_core::paths::{AbsolutePath, ForestName};

        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config").join(APP_NAME);
        let worktree_base = tmp.path().join("worktrees");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&worktree_base).unwrap();

        let forest_dir = worktree_base.join("source-and-worktree-missing");
        std::fs::create_dir_all(&forest_dir).unwrap();
        let missing_source =
            AbsolutePath::new(tmp.path().join("src").join("missing-source")).unwrap();
        let meta = ForestMeta {
            name: ForestName::new("source-and-worktree-missing".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: ForestMode::Review,
            disposable_root_entries: vec![],
            repos: vec![RepoMeta {
                name: RepoName::new("repo-missing-both".to_string()).unwrap(),
                source: missing_source,
                branch: "forest/source-and-worktree-missing".to_string(),
                base_branch: "main".to_string(),
                remote: Some("origin".to_string()),
                branch_created: true,
            }],
        };
        write_meta(&meta, &forest_dir.join(META_FILENAME)).unwrap();

        let config_content = format!(
            r#"
default_template = "default"

[template.default]
worktree_base = "{}"
base_branch = "main"
feature_branch_template = "testuser/{{name}}"

[[template.default.repos]]
path = "{}"
name = "repo-missing-both"
"#,
            worktree_base.display(),
            tmp.path().join("src").join("missing-source").display(),
        );
        let config_file = config_dir.join("config.toml");
        std::fs::write(&config_file, &config_content).unwrap();

        let dry_run = cmd_reset(
            false,
            false,
            true,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(dry_run.errors.is_empty(), "{:?}", dry_run.errors);
        assert!(dry_run.forests[0].removed);
        assert!(dry_run.config_file.deleted);

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(result.forests[0].removed);
        assert!(!forest_dir.exists());
        assert!(!config_file.exists());
    }

    #[cfg(unix)]
    #[test]
    fn reset_source_missing_and_dangling_symlink_worktree_blocks() {
        use git_forest_core::meta::{ForestMeta, ForestMode, RepoMeta, META_FILENAME};
        use git_forest_core::paths::{AbsolutePath, ForestName};

        let tmp = tempfile::tempdir().unwrap();
        let config_dir = tmp.path().join("config").join(APP_NAME);
        let worktree_base = tmp.path().join("worktrees");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&worktree_base).unwrap();

        let forest_dir = worktree_base.join("dangling-source-missing");
        std::fs::create_dir_all(&forest_dir).unwrap();
        let worktree = forest_dir.join("repo-dangling");
        std::os::unix::fs::symlink(tmp.path().join("missing-target"), &worktree).unwrap();

        let missing_source =
            AbsolutePath::new(tmp.path().join("src").join("missing-source")).unwrap();
        let meta = ForestMeta {
            name: ForestName::new("dangling-source-missing".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: ForestMode::Review,
            disposable_root_entries: vec![],
            repos: vec![RepoMeta {
                name: RepoName::new("repo-dangling".to_string()).unwrap(),
                source: missing_source,
                branch: "forest/dangling-source-missing".to_string(),
                base_branch: "main".to_string(),
                remote: Some("origin".to_string()),
                branch_created: true,
            }],
        };
        write_meta(&meta, &forest_dir.join(META_FILENAME)).unwrap();

        let config_content = format!(
            r#"
default_template = "default"

[template.default]
worktree_base = "{}"
base_branch = "main"
feature_branch_template = "testuser/{{name}}"

[[template.default.repos]]
path = "{}"
name = "repo-dangling"
"#,
            worktree_base.display(),
            tmp.path().join("src").join("missing-source").display(),
        );
        let config_file = config_dir.join("config.toml");
        std::fs::write(&config_file, &config_content).unwrap();

        let dry_run = cmd_reset(
            false,
            false,
            true,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(!dry_run.errors.is_empty());
        assert!(!dry_run.forests[0].removed);

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp.path()),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(!result.errors.is_empty());
        assert!(!result.forests[0].removed);
        assert!(forest_dir.exists());
        assert!(config_file.exists());
    }

    #[cfg(unix)]
    #[test]
    fn reset_dry_run_blocks_source_present_dangling_symlink_worktree() {
        use crate::testutil::TestEnv;
        use git_forest_core::meta::{ForestMeta, ForestMode, RepoMeta, META_FILENAME};
        use git_forest_core::paths::ForestName;

        let env = TestEnv::new();
        let repo = env.create_repo_with_remote("repo-source-present-dangling");
        let base = env.worktree_base();
        let forest_dir = base.join("source-present-dangling");
        std::fs::create_dir_all(&forest_dir).unwrap();
        let worktree = forest_dir.join("repo-source-present-dangling");
        std::os::unix::fs::symlink(base.join("missing-target"), &worktree).unwrap();

        let meta = ForestMeta {
            name: ForestName::new("source-present-dangling".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: ForestMode::Review,
            disposable_root_entries: vec![],
            repos: vec![RepoMeta {
                name: RepoName::new("repo-source-present-dangling".to_string()).unwrap(),
                source: repo.clone(),
                branch: "forest/source-present-dangling".to_string(),
                base_branch: "main".to_string(),
                remote: Some("origin".to_string()),
                branch_created: true,
            }],
        };
        write_meta(&meta, &forest_dir.join(META_FILENAME)).unwrap();

        let tmp_root = base.parent().unwrap();
        write_reset_config(tmp_root, &base, &repo, "repo-source-present-dangling");
        let config_file = tmp_root.join("config").join(APP_NAME).join("config.toml");

        let dry_run = cmd_reset(
            false,
            false,
            true,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(!dry_run.errors.is_empty());
        assert!(matches!(
            dry_run.forests[0].repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(!dry_run.config_file.deleted);

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(!result.errors.is_empty());
        assert!(!result.forests[0].removed);
        assert!(forest_dir.exists());
        assert!(config_file.exists());
    }

    #[test]
    fn reset_dry_run_blocks_source_present_corrupt_worktree_dir() {
        use crate::testutil::TestEnv;
        use git_forest_core::meta::{ForestMeta, ForestMode, RepoMeta, META_FILENAME};
        use git_forest_core::paths::ForestName;

        let env = TestEnv::new();
        let repo = env.create_repo_with_remote("repo-source-present-corrupt");
        let base = env.worktree_base();
        let forest_dir = base.join("source-present-corrupt");
        let worktree = forest_dir.join("repo-source-present-corrupt");
        std::fs::create_dir_all(&worktree).unwrap();

        let meta = ForestMeta {
            name: ForestName::new("source-present-corrupt".to_string()).unwrap(),
            created_at: chrono::Utc::now(),
            mode: ForestMode::Review,
            disposable_root_entries: vec![],
            repos: vec![RepoMeta {
                name: RepoName::new("repo-source-present-corrupt".to_string()).unwrap(),
                source: repo.clone(),
                branch: "forest/source-present-corrupt".to_string(),
                base_branch: "main".to_string(),
                remote: Some("origin".to_string()),
                branch_created: true,
            }],
        };
        write_meta(&meta, &forest_dir.join(META_FILENAME)).unwrap();

        let tmp_root = base.parent().unwrap();
        write_reset_config(tmp_root, &base, &repo, "repo-source-present-corrupt");
        let config_file = tmp_root.join("config").join(APP_NAME).join("config.toml");

        let dry_run = cmd_reset(
            false,
            false,
            true,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(!dry_run.errors.is_empty());
        assert!(matches!(
            dry_run.forests[0].repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));
        assert!(!dry_run.config_file.deleted);

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(!result.errors.is_empty());
        assert!(!result.forests[0].removed);
        assert!(forest_dir.exists());
        assert!(config_file.exists());
    }

    #[test]
    fn confirmed_reset_keeps_a_directory_that_appears_after_planning() {
        use crate::commands::new::{cmd_new, NewInputs};
        use crate::testutil::TestEnv;
        use git_forest_core::meta::{ForestMode, META_FILENAME};

        let env = TestEnv::new();
        let repo = env.create_repo_with_remote("repo");
        let base = env.worktree_base();
        let root = base.parent().unwrap();
        write_reset_config(root, &base, &repo, "repo");
        cmd_new(
            NewInputs {
                name: "reappeared".to_string(),
                mode: ForestMode::Feature,
                branch_override: None,
                repo_branches: vec![],
                no_fetch: true,
                dry_run: false,
            },
            &env.default_template(&["repo"]),
        )
        .unwrap();
        let forest = base.join("reappeared");
        let worktree = forest.join("repo");
        crate::git::git(&repo, &["worktree", "remove", worktree.to_str().unwrap()]).unwrap();
        let plan = plan_reset(false, ResetRun::Confirmed, reset_paths(root)).unwrap();
        assert!(!plan.forests[0].repos[0].worktree_exists);
        let refs = crate::git::git(&repo, &["show-ref"]).unwrap();

        std::fs::create_dir(&worktree).unwrap();
        let scratch = worktree.join("scratch");
        std::fs::write(&scratch, "new work").unwrap();
        let result = execute_reset(&plan, chrono::Utc::now(), None);
        assert_eq!(result.errors[0].code, CleanupIssueCode::WorktreeRefused);
        assert_eq!(std::fs::read_to_string(scratch).unwrap(), "new work");
        assert_eq!(crate::git::git(&repo, &["show-ref"]).unwrap(), refs);
        assert!(forest.join(META_FILENAME).is_file());
    }

    #[test]
    fn confirmed_reset_preserves_present_locked_worktree() {
        use crate::commands::new::{cmd_new, NewInputs};
        use crate::testutil::TestEnv;
        use git_forest_core::meta::{ForestMode, META_FILENAME};

        let env = TestEnv::new();
        let repo = env.create_repo_with_remote("repo");
        let tmpl = env.default_template(&["repo"]);
        cmd_new(
            NewInputs {
                name: "reset-locked".to_string(),
                mode: ForestMode::Feature,
                branch_override: None,
                repo_branches: vec![],
                no_fetch: true,
                dry_run: false,
            },
            &tmpl,
        )
        .unwrap();

        let base = env.worktree_base();
        let forest_dir = base.join("reset-locked");
        let worktree = forest_dir.join("repo");
        let inventory_args = ["worktree", "list", "--porcelain", "-z"];
        let metadata = forest_dir.join(META_FILENAME);
        let metadata_before = std::fs::read(&metadata).unwrap();
        let tmp_root = base.parent().unwrap();
        write_reset_config(tmp_root, &base, &repo, "repo");

        // A lock taken after discovery must be observed before removal.
        let inventory_before = std::cell::OnceCell::new();
        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            Some(&|event| {
                if let ResetProgress::ForestStarting { .. } = event {
                    crate::git::git(
                        &worktree,
                        &["worktree", "lock", "--reason", "keep\nedits", "."],
                    )
                    .unwrap();
                    inventory_before
                        .set(crate::git::git(&repo, &inventory_args).unwrap())
                        .unwrap();
                }
            }),
        )
        .unwrap();

        assert!(
            result.errors.iter().any(|issue| {
                issue.code == CleanupIssueCode::WorktreeRefused
                    && issue.message.contains("locked")
                    && issue.message.contains(r"keep\nedits")
            }),
            "{:?}",
            result.errors
        );
        assert!(!result.forests[0].removed);
        assert!(worktree.is_dir());
        assert_eq!(
            crate::git::git(&repo, &inventory_args).unwrap(),
            inventory_before.into_inner().unwrap()
        );
        assert_eq!(std::fs::read(metadata).unwrap(), metadata_before);
    }

    #[test]
    fn reset_preserves_metadata_for_locked_missing_worktree_metadata() {
        use crate::commands::new::{cmd_new, NewInputs};
        use crate::testutil::TestEnv;
        use git_forest_core::meta::ForestMode;

        let env = TestEnv::new();
        let repo = env.create_repo_with_remote("repo-locked-missing");
        let tmpl = env.default_template(&["repo-locked-missing"]);

        cmd_new(
            NewInputs {
                name: "reset-locked-missing".to_string(),
                mode: ForestMode::Review,
                branch_override: None,
                repo_branches: vec![],
                no_fetch: true,
                dry_run: false,
            },
            &tmpl,
        )
        .unwrap();

        let base = env.worktree_base();
        let forest_dir = base.join("reset-locked-missing");
        let worktree = forest_dir.join("repo-locked-missing");
        let worktree_str = worktree.to_string_lossy();
        crate::git::git(&repo, &["worktree", "lock", &worktree_str]).unwrap();
        std::fs::remove_dir_all(&worktree).unwrap();

        let tmp_root = base.parent().unwrap();
        // A source-wide prune would silently discard this unrelated registration.
        let other = tmp_root.join("other");
        crate::git::git(
            &repo,
            &["worktree", "add", "--detach", other.to_str().unwrap()],
        )
        .unwrap();
        std::fs::remove_dir_all(&other).unwrap();
        let inventory = ["worktree", "list", "--porcelain", "-z"];
        let before = crate::git::git(&repo, &inventory).unwrap();
        assert!(before.contains(other.to_str().unwrap()));
        write_reset_config(tmp_root, &base, &repo, "repo-locked-missing");
        let config_file = tmp_root.join("config").join(APP_NAME).join("config.toml");

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert_eq!(crate::git::git(&repo, &inventory).unwrap(), before);
        assert!(
            result.errors.iter().any(|issue| {
                issue.code == CleanupIssueCode::WorktreeRefused && issue.message.contains("locked")
            }),
            "{:?}",
            result.errors
        );
        assert!(!result.forests[0].removed);
        assert!(
            forest_dir.exists(),
            "forest metadata should remain after a lock refusal"
        );
        assert!(config_file.exists(), "config should remain for retry");
        assert!(matches!(
            result.forests[0].repos[0].worktree_removed,
            RmOutcome::Failed { .. }
        ));

        // A lock arriving between the decision and the prune must also block cleanup.
        crate::git::git(&repo, &["worktree", "unlock", &worktree_str]).unwrap();
        let plan = plan_reset(false, ResetRun::Confirmed, reset_paths(tmp_root)).unwrap();
        let target = &plan.forests[0].repos[0];
        let observed =
            rm::observe_worktree(&target.worktree_path, &target.source, target.source_exists);
        assert!(matches!(
            decide_reset_worktree(target, &observed),
            ResetWorktreeAction::Missing
        ));
        crate::git::git(&repo, &["worktree", "lock", &worktree_str]).unwrap();
        let mut errors = Vec::new();
        let (outcome, succeeded) = remove_missing_reset_worktree(target, &mut errors);
        assert!(!succeeded);
        assert!(matches!(outcome, RmOutcome::Failed { .. }));
        assert_eq!(errors[0].code, CleanupIssueCode::WorktreeRefused);
        assert!(errors[0].message.contains("locked"));
        assert_eq!(crate::git::git(&repo, &inventory).unwrap(), before);

        // Once the target is unlocked, its stale registration can be pruned.
        crate::git::git(&repo, &["worktree", "unlock", &worktree_str]).unwrap();
        let retry = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(retry.errors.is_empty(), "{:?}", retry.errors);
        assert!(retry.forests[0].removed);
        assert!(!crate::git::git(&repo, &inventory)
            .unwrap()
            .contains("reset-locked-missing"));
    }

    #[test]
    fn reset_reports_already_missing_branch_without_failing() {
        use crate::commands::new::{cmd_new, NewInputs};
        use crate::testutil::TestEnv;
        use git_forest_core::meta::ForestMode;

        let env = TestEnv::new();
        let repo = env.create_repo_with_remote("repo-missing-branch");
        let tmpl = env.default_template(&["repo-missing-branch"]);

        cmd_new(
            NewInputs {
                name: "reset-missing-branch".to_string(),
                mode: ForestMode::Review,
                branch_override: None,
                repo_branches: vec![],
                no_fetch: true,
                dry_run: false,
            },
            &tmpl,
        )
        .unwrap();

        let base = env.worktree_base();
        let worktree = base
            .join("reset-missing-branch")
            .join("repo-missing-branch");
        let worktree_str = worktree.to_string_lossy();
        crate::git::git(&repo, &["worktree", "remove", "--force", &worktree_str]).unwrap();
        crate::git::git(&repo, &["branch", "-d", "forest/reset-missing-branch"]).unwrap();

        let tmp_root = base.parent().unwrap();
        write_reset_config(tmp_root, &base, &repo, "repo-missing-branch");

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(result.forests[0].removed);
        assert!(matches!(
            result.forests[0].repos[0].branch_deleted,
            RmOutcome::Skipped { ref reason } if reason == "branch already deleted"
        ));
        assert!(!base.join("reset-missing-branch").exists());
    }

    #[test]
    fn reset_keeps_branches_not_created_by_forest() {
        use crate::commands::new::{cmd_new, NewInputs};
        use crate::testutil::TestEnv;
        use git_forest_core::meta::ForestMode;

        let env = TestEnv::new();
        let repo = env.create_repo_with_remote("repo-existing-branch");
        crate::git::git(&repo, &["branch", "forest/reset-existing", "origin/main"]).unwrap();
        let tmpl = env.default_template(&["repo-existing-branch"]);

        cmd_new(
            NewInputs {
                name: "reset-existing".to_string(),
                mode: ForestMode::Review,
                branch_override: None,
                repo_branches: vec![],
                no_fetch: true,
                dry_run: false,
            },
            &tmpl,
        )
        .unwrap();

        let base = env.worktree_base();
        let tmp_root = base.parent().unwrap();
        write_reset_config(tmp_root, &base, &repo, "repo-existing-branch");

        let result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(
            !result.forests[0].repos[0].branch_created,
            "pre-existing branch should be marked user-owned"
        );
        assert!(matches!(
            result.forests[0].repos[0].branch_deleted,
            RmOutcome::Skipped { .. }
        ));
        assert!(crate::git::ref_exists(&repo, "refs/heads/forest/reset-existing").unwrap());
    }

    /// After reset, re-creating a forest with the same name should succeed.
    /// This is the end-to-end repro of the bug: reset → re-init → new fails.
    #[test]
    fn reset_then_recreate_forest_succeeds() {
        use crate::commands::new::{cmd_new, NewInputs};
        use crate::testutil::TestEnv;
        use git_forest_core::meta::ForestMode;

        let env = TestEnv::new();
        env.create_repo_with_remote("repo-b");
        let tmpl = env.default_template(&["repo-b"]);

        // 1. Create a forest
        let inputs = NewInputs {
            name: "recreate-test".to_string(),
            mode: ForestMode::Feature,
            branch_override: None,
            repo_branches: vec![],
            no_fetch: true,
            dry_run: false,
        };
        cmd_new(inputs, &tmpl).unwrap();

        // 2. Write config and reset
        let base = env.worktree_base();
        let tmp_root = base.parent().unwrap();
        let config_dir = tmp_root.join("config").join(APP_NAME);
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_content = format!(
            r#"
default_template = "default"

[template.default]
worktree_base = "{}"
base_branch = "main"
feature_branch_template = "testuser/{{name}}"

[[template.default.repos]]
path = "{}"
name = "repo-b"
"#,
            base.display(),
            env.repo_path("repo-b").display(),
        );
        std::fs::write(config_dir.join("config.toml"), &config_content).unwrap();

        let reset_result = cmd_reset(
            true,
            false,
            false,
            reset_paths(tmp_root),
            chrono::Utc::now(),
            None,
        )
        .unwrap();
        assert!(reset_result.forests[0].removed);
        assert!(reset_result.errors.is_empty());

        // 3. Re-write config (reset deleted it) and try to create the same forest again
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("config.toml"), &config_content).unwrap();

        let inputs2 = NewInputs {
            name: "recreate-test".to_string(),
            mode: ForestMode::Feature,
            branch_override: None,
            repo_branches: vec![],
            no_fetch: true,
            dry_run: false,
        };
        let result2 = cmd_new(inputs2, &tmpl);
        assert!(
            result2.is_ok(),
            "re-creating forest after reset should succeed, but got: {}",
            result2.unwrap_err()
        );
    }
}
