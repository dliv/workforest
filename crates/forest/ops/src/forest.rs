use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs::DirEntry;
use std::path::{Path, PathBuf};

use git_forest_core::meta::{ForestMeta, META_FILENAME, STAGED_META_PREFIX};
use git_forest_core::paths::sanitize_forest_name;

#[derive(Debug)]
pub(crate) struct DiscoveredForest {
    pub dir: PathBuf,
    pub meta: ForestMeta,
}

struct ForestLookup {
    found: Option<(PathBuf, ForestMeta)>,
    unreadable_alias: Option<anyhow::Error>,
}

#[derive(Debug)]
pub(crate) enum ForestInventoryEntry {
    Discovered(DiscoveredForest),
    MissingMetadata { dir: PathBuf },
    UnreadableMetadata { dir: PathBuf, message: String },
}

#[cfg(test)]
pub(crate) fn discover_forests(worktree_base: &Path) -> Result<Vec<ForestMeta>> {
    Ok(discover_forests_with_dirs(worktree_base)?
        .into_iter()
        .map(|forest| forest.meta)
        .collect())
}

pub(crate) fn discover_forests_with_dirs(worktree_base: &Path) -> Result<Vec<DiscoveredForest>> {
    discover_forests_for(worktree_base, Discovery::Cleanup)
}

#[derive(Clone, Copy)]
enum Discovery {
    Cleanup,
    Lookup,
}

fn discover_forests_for(worktree_base: &Path, purpose: Discovery) -> Result<Vec<DiscoveredForest>> {
    let mut forests: Vec<DiscoveredForest> = Vec::new();

    let Some(entries) = worktree_base_entries(worktree_base)? else {
        if matches!(purpose, Discovery::Cleanup) {
            check_missing_base(worktree_base)?;
        }
        return Ok(forests);
    };

    for entry in entries {
        let is_dir = entry_path_is_dir(&entry, purpose)?;
        reject_staged_metadata_entry(&entry, is_dir)?;
        let path = entry.path();
        if !is_dir {
            continue;
        }
        let meta_path = path.join(META_FILENAME);
        let Some(meta) = read_forest_meta_if_present(&meta_path)? else {
            continue;
        };
        forests.push(DiscoveredForest { dir: path, meta });
    }

    Ok(dedupe_discovered_forests(forests))
}

pub(crate) fn scan_forest_inventory(worktree_base: &Path) -> Result<Vec<ForestInventoryEntry>> {
    let Some(entries) = worktree_base_entries(worktree_base)? else {
        return Ok(Vec::new());
    };

    let mut inventory = Vec::new();
    for entry in entries {
        let is_dir = entry_path_is_dir(&entry, Discovery::Lookup)?;
        reject_staged_metadata_entry(&entry, is_dir)?;
        if !is_dir {
            continue;
        }

        let dir = entry.path();
        let meta_path = dir.join(META_FILENAME);
        match read_forest_meta_if_present(&meta_path) {
            Ok(Some(meta)) => {
                inventory.push(ForestInventoryEntry::Discovered(DiscoveredForest {
                    dir,
                    meta,
                }));
            }
            Ok(None) => inventory.push(ForestInventoryEntry::MissingMetadata { dir }),
            Err(error) => inventory.push(ForestInventoryEntry::UnreadableMetadata {
                dir,
                message: format!("{error:#}"),
            }),
        }
    }

    Ok(inventory)
}

pub(crate) fn dedupe_discovered_forests(forests: Vec<DiscoveredForest>) -> Vec<DiscoveredForest> {
    let mut deduped: Vec<DiscoveredForest> = Vec::new();
    let mut seen_meta_paths: BTreeMap<PathBuf, usize> = BTreeMap::new();

    for forest in forests {
        let meta_path = forest.dir.join(META_FILENAME);
        let key = meta_path.canonicalize().unwrap_or(meta_path);
        if let Some(existing_index) = seen_meta_paths.get(&key) {
            if should_prefer_discovered_dir(&forest.dir, &deduped[*existing_index].dir) {
                deduped[*existing_index] = forest;
            }
        } else {
            seen_meta_paths.insert(key, deduped.len());
            deduped.push(forest);
        }
    }

    deduped
}

pub(crate) fn find_forest(
    worktree_base: &Path,
    name_or_dir: &str,
) -> Result<Option<(PathBuf, ForestMeta)>> {
    let lookup = find_forest_in_base(worktree_base, name_or_dir)?;
    match (lookup.found, lookup.unreadable_alias) {
        (Some(found), _) => Ok(Some(found)),
        (None, Some(error)) => Err(error),
        (None, None) => Ok(None),
    }
}

fn find_forest_in_base(worktree_base: &Path, name_or_dir: &str) -> Result<ForestLookup> {
    let sanitized = sanitize_forest_name(name_or_dir);

    let Some(entries) = worktree_base_entries(worktree_base)? else {
        return Ok(ForestLookup {
            found: None,
            unreadable_alias: None,
        });
    };

    let mut meta_match = None;
    let mut alias_match = None;
    let mut unreadable_alias = None;
    for entry in entries {
        let is_dir = entry_path_is_dir(&entry, Discovery::Lookup)?;
        reject_staged_metadata_entry(&entry, is_dir)?;
        let path = entry.path();
        if !is_dir {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().to_string();
        let is_alias = dir_name == sanitized;
        let meta_path = path.join(META_FILENAME);
        let meta = match read_forest_meta_if_present(&meta_path) {
            Ok(Some(meta)) => meta,
            Ok(None) => continue,
            Err(error) if is_alias => {
                if unreadable_alias.is_none() {
                    unreadable_alias = Some(error);
                }
                continue;
            }
            Err(_) => continue,
        };

        if meta.name.as_str() == name_or_dir {
            if !path_is_symlink(&path) {
                return Ok(ForestLookup {
                    found: Some((path, meta)),
                    unreadable_alias,
                });
            }
            if meta_match.is_none() {
                meta_match = Some((path.clone(), meta.clone()));
            }
        }

        if is_alias && alias_match.is_none() {
            alias_match = Some((path, meta));
        }
    }

    Ok(ForestLookup {
        found: meta_match.or(alias_match),
        unreadable_alias,
    })
}

fn worktree_base_entries(path: &Path) -> Result<Option<Vec<DirEntry>>> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(path) {
                Err(inspect_error) if inspect_error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Ok(_) => {
                    return Err(anyhow::anyhow!(
                        "could not read worktree base {}: {}\n  hint: the configured path exists but its target may be unavailable; restore access before retrying",
                        path.display(),
                        error
                    ));
                }
                Err(inspect_error) => {
                    return Err(anyhow::anyhow!(
                        "could not inspect unavailable worktree base {}: {}\n  hint: repair filesystem access before retrying",
                        path.display(),
                        inspect_error
                    ));
                }
            }
        }
        Err(error) => {
            return Err(anyhow::anyhow!(
                "could not read worktree base {}: {}\n  hint: repair filesystem access before retrying",
                path.display(),
                error
            ));
        }
    };
    let mut entries = entries
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| {
            anyhow::anyhow!(
                "could not read an entry in worktree base {}: {}\n  hint: repair filesystem access before retrying",
                path.display(),
                error
            )
        })?;
    entries.sort_by_key(|entry| entry.path());
    Ok(Some(entries))
}

// A base may never have been created. Before cleanup, check that its nearest
// existing component is reachable, even if several path components are missing.
fn check_missing_base(base: &Path) -> Result<()> {
    for path in base.components().as_path().ancestors() {
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => bail!(
                "could not inspect worktree base {}: {}",
                base.display(),
                error
            ),
            Ok(metadata) if metadata.is_symlink() => {
                path.metadata().with_context(|| format!(
                    "could not read worktree base {} through symlink {}\n  hint: restore access before retrying",
                    base.display(), path.display()
                ))?;
            }
            Ok(_) => {}
        }
        break;
    }
    Ok(())
}

fn entry_path_is_dir(entry: &DirEntry, purpose: Discovery) -> Result<bool> {
    match std::fs::metadata(entry.path()) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
            && (matches!(purpose, Discovery::Lookup) || !entry.file_type()?.is_symlink()) => Ok(false),
        Err(error) => Err(anyhow::anyhow!(
            "could not inspect worktree-base entry {}: {}\n  hint: repair filesystem access before retrying",
            entry.path().display(),
            error
        )),
    }
}

fn reject_staged_metadata_entry(entry: &DirEntry, is_dir: bool) -> Result<()> {
    if !is_dir
        && entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(STAGED_META_PREFIX))
    {
        bail!(
            "found staged forest metadata at {}\n  hint: a previous removal may have been interrupted; preserve the staged file and restore the matching forest metadata before retrying",
            entry.path().display()
        );
    }
    Ok(())
}

fn read_forest_meta_if_present(path: &Path) -> Result<Option<ForestMeta>> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => read_meta(path).map(Some).map_err(|error| {
            anyhow::anyhow!(
                "could not read forest metadata {}: {:#}\n  hint: repair or restore this metadata before retrying",
                path.display(),
                error
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(anyhow::anyhow!(
            "could not inspect forest metadata {}: {}\n  hint: repair filesystem access before retrying",
            path.display(),
            error
        )),
    }
}

fn should_prefer_discovered_dir(candidate: &Path, current: &Path) -> bool {
    path_is_symlink(current) && !path_is_symlink(candidate)
}

fn path_is_symlink(path: &Path) -> bool {
    path.symlink_metadata()
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

pub(crate) fn detect_current_forest(start: &Path) -> Result<Option<(PathBuf, ForestMeta)>> {
    let mut current = start.to_path_buf();
    loop {
        let meta_path = current.join(META_FILENAME);
        if let Some(meta) = read_forest_meta_if_present(&meta_path)? {
            return Ok(Some((current, meta)));
        }
        if !current.pop() {
            break;
        }
    }
    Ok(None)
}

/// The process's working directory as the composition root read it once: `current`, the
/// physical directory or the error reading it (kept for the one call that needs it), and
/// `pwd` from `PWD`.
#[derive(Debug)]
pub struct WorkingDirectory {
    /// The physical working directory, or the error reading it.
    pub current: std::io::Result<PathBuf>,
    /// `PWD`, the shell's logical working directory, when set.
    pub pwd: Option<PathBuf>,
}

/// The forest named `name` under any of `worktree_bases`, or, without a name, the forest
/// containing `working_directory`, which only name-less resolution reads.
pub fn resolve_forest_multi(
    worktree_bases: &[&Path],
    name: Option<&str>,
    working_directory: WorkingDirectory,
) -> Result<(PathBuf, ForestMeta)> {
    match name {
        Some(n) => resolve_forest_by_name_or_dir(worktree_bases, n)?.ok_or_else(|| {
            anyhow::anyhow!(
                "forest {:?} not found\n  hint: run `git forest ls` to see available forests",
                n
            )
        }),
        None => {
            let cwd = logical_working_directory(working_directory)?;
            resolve_current_forest(worktree_bases, &cwd)?
                .ok_or_else(|| anyhow::anyhow!("not inside a forest directory\n  hint: specify a forest name, or cd into a forest directory"))
        }
    }
}

fn resolve_forest_by_name_or_dir(
    worktree_bases: &[&Path],
    name_or_dir: &str,
) -> Result<Option<(PathBuf, ForestMeta)>> {
    let mut symlink_meta_match = None;
    let mut alias_match = None;
    let mut unreadable_alias = None;

    for base in worktree_bases {
        let lookup = find_forest_in_base(base, name_or_dir)?;
        if unreadable_alias.is_none() {
            unreadable_alias = lookup.unreadable_alias;
        }
        let Some(found) = lookup.found else {
            continue;
        };

        if found.1.name.as_str() == name_or_dir {
            if !path_is_symlink(&found.0) {
                return Ok(Some(found));
            }
            if symlink_meta_match.is_none() {
                symlink_meta_match = Some(found);
            }
            continue;
        }

        if alias_match.is_none() {
            alias_match = Some(found);
        }
    }

    match symlink_meta_match.or(alias_match) {
        Some(found) => Ok(Some(found)),
        None => match unreadable_alias {
            Some(error) => Err(error),
            None => Ok(None),
        },
    }
}

/// The directory name-less resolution starts from: the physical working directory, or `PWD`
/// when it is absolute and names the same directory, which keeps a path through a symlink. The
/// physical directory's read error is raised here, for name-less resolution only.
fn logical_working_directory(working_directory: WorkingDirectory) -> Result<PathBuf> {
    let physical = working_directory.current?;
    let Some(logical) = working_directory.pwd else {
        return Ok(physical);
    };

    if !logical.is_absolute() {
        return Ok(physical);
    }

    let Ok(canonical_logical) = logical.canonicalize() else {
        return Ok(physical);
    };
    let Ok(canonical_physical) = physical.canonicalize() else {
        return Ok(physical);
    };

    if canonical_logical == canonical_physical {
        Ok(logical)
    } else {
        Ok(physical)
    }
}

fn resolve_current_forest(
    worktree_bases: &[&Path],
    cwd: &Path,
) -> Result<Option<(PathBuf, ForestMeta)>> {
    let Some((detected_dir, detected_meta)) = detect_current_forest(cwd)? else {
        return Ok(None);
    };

    if forest_dir_is_under_any_base(&detected_dir, worktree_bases) {
        return Ok(Some((detected_dir, detected_meta)));
    }

    let detected_meta_path = detected_dir.join(META_FILENAME);
    let detected_meta_key = detected_meta_path
        .canonicalize()
        .unwrap_or(detected_meta_path);

    for base in worktree_bases {
        for discovered in discover_forests_for(base, Discovery::Lookup)? {
            let meta_path = discovered.dir.join(META_FILENAME);
            let meta_key = meta_path.canonicalize().unwrap_or(meta_path);
            if meta_key == detected_meta_key {
                return Ok(Some((discovered.dir, discovered.meta)));
            }
        }
    }

    Ok(Some((detected_dir, detected_meta)))
}

fn forest_dir_is_under_any_base(forest_dir: &Path, worktree_bases: &[&Path]) -> bool {
    worktree_bases.iter().any(|base| {
        forest_dir
            .strip_prefix(base)
            .map(|relative| {
                relative.components().next().is_some()
                    && !relative
                        .components()
                        .any(|component| matches!(component, std::path::Component::ParentDir))
            })
            .unwrap_or(false)
    })
}

// The metadata file's I/O lives here, beside the other forest discovery effects; the types
// themselves are in the core crate's Pure module `git_forest_core::meta`.

/// Validates `meta` and writes it as TOML to `path`.
pub(crate) fn write_meta(meta: &ForestMeta, path: &Path) -> Result<()> {
    meta.validate()
        .context("forest metadata has invalid disposable root entries")?;
    let content = toml::to_string_pretty(meta).context("failed to serialize forest meta")?;
    std::fs::write(path, content)
        .with_context(|| format!("failed to write forest meta to {}", path.display()))?;
    Ok(())
}

/// Reads and validates the forest metadata file at `path`.
pub(crate) fn read_meta(path: &Path) -> Result<ForestMeta> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read forest meta from {}", path.display()))?;
    let meta: ForestMeta = toml::from_str(&content).context("failed to parse forest meta TOML")?;
    meta.validate()
        .context("forest metadata has invalid disposable root entries")?;
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use git_forest_core::meta::{ForestMode, RepoMeta};
    use git_forest_core::paths::{AbsolutePath, DisposableRootEntry, ForestName, RepoName};

    fn write_test_meta(dir: &Path, name: &str, mode: ForestMode) {
        let meta = ForestMeta {
            name: ForestName::new(name.to_string()).unwrap(),
            created_at: Utc::now(),
            mode,
            disposable_root_entries: vec![],
            repos: vec![RepoMeta {
                name: RepoName::new("foo".to_string()).unwrap(),
                source: AbsolutePath::new(PathBuf::from("/tmp/foo")).unwrap(),
                branch: format!("forest/{}", name),
                base_branch: "dev".to_string(),
                remote: Some("origin".to_string()),
                branch_created: true,
            }],
        };
        std::fs::create_dir_all(dir).unwrap();
        write_meta(&meta, &dir.join(META_FILENAME)).unwrap();
    }

    /// A working directory for named resolution, which does not read it.
    fn unread_working_directory() -> WorkingDirectory {
        WorkingDirectory {
            current: Ok(PathBuf::from("/nonexistent-working-directory")),
            pwd: None,
        }
    }

    #[test]
    fn discover_forests_finds_meta_files() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();

        write_test_meta(&base.join("forest-a"), "forest-a", ForestMode::Feature);
        write_test_meta(&base.join("forest-b"), "forest-b", ForestMode::Review);
        std::fs::create_dir_all(base.join("no-meta")).unwrap();

        let forests = discover_forests(base).unwrap();
        assert_eq!(forests.len(), 2);
        let names: Vec<&str> = forests.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"forest-a"));
        assert!(names.contains(&"forest-b"));
    }

    #[test]
    fn discover_forests_rejects_corrupt_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let forest_dir = tmp.path().join("corrupt-forest");
        std::fs::create_dir_all(&forest_dir).unwrap();
        std::fs::write(forest_dir.join(META_FILENAME), "not valid metadata").unwrap();

        let error = discover_forests_with_dirs(tmp.path())
            .expect_err("corrupt metadata should block discovery");

        assert!(error.to_string().contains("could not read forest metadata"));
        assert!(error.to_string().contains("repair or restore"));
    }

    #[test]
    fn discover_forests_rejects_staged_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(format!("{}999999", STAGED_META_PREFIX)),
            "recoverable metadata",
        )
        .unwrap();

        let error = discover_forests_with_dirs(tmp.path())
            .expect_err("staged metadata should block discovery");

        assert!(error.to_string().contains("found staged forest metadata"));
        assert!(error
            .to_string()
            .contains("previous removal may have been interrupted"));
    }

    #[test]
    fn discover_forests_allows_directory_with_staged_metadata_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let forest_name = format!("{}legitimate", STAGED_META_PREFIX);
        write_test_meta(
            &tmp.path().join(&forest_name),
            &forest_name,
            ForestMode::Feature,
        );

        let forests = discover_forests_with_dirs(tmp.path()).unwrap();

        assert_eq!(forests.len(), 1);
        assert_eq!(forests[0].meta.name.as_str(), forest_name);
    }

    #[cfg(unix)]
    #[test]
    fn discover_forests_propagates_inaccessible_worktree_base() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let blocked_parent = tmp.path().join("blocked");
        let base = blocked_parent.join("worktrees");
        write_test_meta(&base.join("forest-a"), "forest-a", ForestMode::Feature);
        let original_permissions = std::fs::metadata(&blocked_parent).unwrap().permissions();
        std::fs::set_permissions(&blocked_parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&base).is_ok() {
            std::fs::set_permissions(&blocked_parent, original_permissions).unwrap();
            return;
        }

        let result = discover_forests_with_dirs(&base);
        std::fs::set_permissions(&blocked_parent, original_permissions).unwrap();
        let error = result.expect_err("an inaccessible base should block discovery");

        assert!(error.to_string().contains("could not read worktree base"));
    }

    #[cfg(unix)]
    #[test]
    fn discover_forests_rejects_dangling_worktree_base_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("worktrees");
        let base = tmp.path().join("worktrees-link");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &base).unwrap();
        std::fs::remove_dir(&target).unwrap();

        let error = discover_forests_with_dirs(&base)
            .expect_err("a dangling configured base should block discovery");

        assert!(error.to_string().contains("could not read worktree base"));
        assert!(error
            .to_string()
            .contains("configured path exists but its target may be unavailable"));
    }

    #[cfg(unix)]
    #[test]
    fn discover_forests_rejects_offline_base_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("linked-storage");
        let base = link.join("nested/worktrees");
        std::os::unix::fs::symlink(tmp.path().join("offline"), &link).unwrap();

        let error = discover_forests_with_dirs(&base).expect_err("the linked storage is offline");
        assert!(error.to_string().contains("could not read worktree base"));
        assert!(error.to_string().contains(&link.display().to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn discover_forests_allows_missing_base_under_live_link() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("storage");
        let link = tmp.path().join("linked-storage");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let base = link.join("nested/worktrees");
        assert!(discover_forests_with_dirs(&base).unwrap().is_empty());
        write_test_meta(&base.join("forest"), "forest", ForestMode::Feature);
        let visible = discover_forests_with_dirs(&base).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].dir, base.join("forest"));
    }

    #[cfg(unix)]
    #[test]
    fn discover_forests_rejects_offline_base_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("linked-forest");
        std::os::unix::fs::symlink(tmp.path().join("offline"), &link).unwrap();

        let error = discover_forests_with_dirs(tmp.path()).expect_err("the forest is offline");
        assert!(error
            .to_string()
            .contains("could not inspect worktree-base entry"));
        assert!(error.to_string().contains(&link.display().to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn lookup_and_inventory_still_skip_offline_links() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let broken = base.join("a-offline");
        let target = tmp.path().join("target");
        let visible = base.join("visible");
        std::fs::create_dir(&base).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("offline"), &broken).unwrap();
        write_test_meta(&target, "visible", ForestMode::Feature);
        std::os::unix::fs::symlink(&target, &visible).unwrap();

        let missing_base = broken.join("worktrees");
        assert!(scan_forest_inventory(&missing_base).unwrap().is_empty());
        assert_eq!(scan_forest_inventory(&base).unwrap().len(), 1);
        let bases = [missing_base.as_path(), base.as_path()];
        let named =
            resolve_forest_multi(&bases, Some("visible"), unread_working_directory()).unwrap();
        assert_eq!(named.0, visible);
        let current = resolve_current_forest(&bases, &target).unwrap().unwrap();
        assert_eq!(current.0, visible);
    }

    #[cfg(unix)]
    #[test]
    fn discover_forests_propagates_inaccessible_symlink_target() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("worktrees");
        let blocked_parent = tmp.path().join("blocked");
        let target = blocked_parent.join("forest-a");
        std::fs::create_dir_all(&base).unwrap();
        write_test_meta(&target, "forest-a", ForestMode::Feature);
        std::os::unix::fs::symlink(&target, base.join("forest-a")).unwrap();
        let original_permissions = std::fs::metadata(&blocked_parent).unwrap().permissions();
        std::fs::set_permissions(&blocked_parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::metadata(base.join("forest-a")).is_ok() {
            std::fs::set_permissions(&blocked_parent, original_permissions).unwrap();
            return;
        }

        let result = discover_forests_with_dirs(&base);
        std::fs::set_permissions(&blocked_parent, original_permissions).unwrap();
        let error = result.expect_err("an inaccessible symlink target should block discovery");

        assert!(error
            .to_string()
            .contains("could not inspect worktree-base entry"));
    }

    #[cfg(unix)]
    #[test]
    fn discover_forests_follows_directory_symlinks_to_meta_files() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let target = tmp.path().join("target-forest");
        std::fs::create_dir_all(&base).unwrap();
        write_test_meta(&target, "linked-forest", ForestMode::Feature);
        std::os::unix::fs::symlink(&target, base.join("linked-forest")).unwrap();

        let forests = discover_forests_with_dirs(&base).unwrap();

        assert_eq!(forests.len(), 1);
        assert_eq!(forests[0].meta.name.as_str(), "linked-forest");
        assert_eq!(forests[0].dir, base.join("linked-forest"));
    }

    #[cfg(unix)]
    #[test]
    fn discover_forests_deduplicates_symlink_aliases_to_visible_forests() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let target = base.join("dup");
        write_test_meta(&target, "dup", ForestMode::Feature);
        std::os::unix::fs::symlink(&target, base.join("dup-link")).unwrap();

        let forests = discover_forests_with_dirs(base).unwrap();

        assert_eq!(forests.len(), 1);
        assert_eq!(forests[0].meta.name.as_str(), "dup");
        assert_eq!(forests[0].dir, target);
    }

    #[test]
    fn discover_forests_empty_when_no_forests() {
        let tmp = tempfile::tempdir().unwrap();
        let forests = discover_forests(tmp.path()).unwrap();
        assert!(forests.is_empty());
    }

    #[test]
    fn discover_forests_empty_when_base_missing() {
        let forests = discover_forests(Path::new("/nonexistent/path")).unwrap();
        assert!(forests.is_empty());
    }

    #[test]
    fn find_forest_by_meta_name() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        write_test_meta(
            &base.join("java-84-refactor-auth"),
            "java-84/refactor-auth",
            ForestMode::Feature,
        );

        let result = find_forest(base, "java-84/refactor-auth").unwrap();
        assert!(result.is_some());
        let (_, meta) = result.unwrap();
        assert_eq!(meta.name.as_str(), "java-84/refactor-auth");
    }

    #[test]
    fn find_forest_by_directory_name() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        write_test_meta(
            &base.join("java-84-refactor-auth"),
            "java-84/refactor-auth",
            ForestMode::Feature,
        );

        let result = find_forest(base, "java-84-refactor-auth").unwrap();
        assert!(result.is_some());
    }

    #[test]
    fn find_forest_ignores_unreadable_sibling_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let unreadable_dir = base.join("bad-one");
        std::fs::create_dir_all(&unreadable_dir).unwrap();
        std::fs::write(unreadable_dir.join(META_FILENAME), "not valid metadata").unwrap();
        write_test_meta(&base.join("good-one"), "good-one", ForestMode::Feature);

        let result = find_forest(base, "good-one").unwrap();

        assert!(result.is_some());
        assert_eq!(result.unwrap().1.name.as_str(), "good-one");
    }

    #[test]
    fn find_forest_rejects_unreadable_named_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("bad-one");
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::write(target_dir.join(META_FILENAME), "not valid metadata").unwrap();

        let error = find_forest(tmp.path(), "bad-one")
            .expect_err("the requested unreadable forest should fail resolution");

        assert!(error.to_string().contains("could not read forest metadata"));
    }

    #[cfg(unix)]
    #[test]
    fn find_forest_follows_directory_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let target = tmp.path().join("target-forest");
        std::fs::create_dir_all(&base).unwrap();
        write_test_meta(&target, "linked/name", ForestMode::Feature);
        std::os::unix::fs::symlink(&target, base.join("linked-name")).unwrap();

        let result = find_forest(&base, "linked/name").unwrap();

        assert!(result.is_some());
        let (dir, meta) = result.unwrap();
        assert_eq!(dir, base.join("linked-name"));
        assert_eq!(meta.name.as_str(), "linked/name");
    }

    #[cfg(unix)]
    #[test]
    fn find_forest_prefers_visible_directory_over_symlink_alias_by_meta_name() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let target = base.join("dup");
        let alias = base.join("aaa-dup-link");
        write_test_meta(&target, "dup", ForestMode::Feature);
        std::os::unix::fs::symlink(&target, &alias).unwrap();

        let result = find_forest(base, "dup").unwrap();

        assert!(result.is_some());
        let (dir, meta) = result.unwrap();
        assert_eq!(dir, target);
        assert_eq!(meta.name.as_str(), "dup");
    }

    #[cfg(unix)]
    #[test]
    fn find_forest_resolves_explicit_symlink_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let target = base.join("dup");
        let alias = base.join("dup-link");
        write_test_meta(&target, "dup", ForestMode::Feature);
        std::os::unix::fs::symlink(&target, &alias).unwrap();

        let result = find_forest(base, "dup-link").unwrap();

        assert!(result.is_some());
        let (dir, meta) = result.unwrap();
        assert_eq!(dir, alias);
        assert_eq!(meta.name.as_str(), "dup");
    }

    #[cfg(unix)]
    #[test]
    fn find_forest_prefers_metadata_name_over_symlink_alias_name() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let alpha = base.join("aaa-alpha");
        let dup = base.join("zzz-dup");
        write_test_meta(&alpha, "alpha", ForestMode::Feature);
        write_test_meta(&dup, "dup", ForestMode::Feature);
        std::os::unix::fs::symlink(&alpha, base.join("dup")).unwrap();

        let result = find_forest(base, "dup").unwrap();

        assert!(result.is_some());
        let (dir, meta) = result.unwrap();
        assert_eq!(dir, dup);
        assert_eq!(meta.name.as_str(), "dup");
    }

    #[test]
    fn find_forest_returns_none_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let result = find_forest(tmp.path(), "nonexistent").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn detect_current_forest_from_inside() {
        let tmp = tempfile::tempdir().unwrap();
        let forest_dir = tmp.path().join("my-forest");
        write_test_meta(&forest_dir, "my-forest", ForestMode::Feature);

        let subdir = forest_dir.join("foo-api");
        std::fs::create_dir_all(&subdir).unwrap();

        let result = detect_current_forest(&subdir).unwrap();
        assert!(result.is_some());
        let (path, meta) = result.unwrap();
        assert_eq!(meta.name.as_str(), "my-forest");
        assert_eq!(path, forest_dir);
    }

    #[test]
    fn detect_current_forest_from_root() {
        let tmp = tempfile::tempdir().unwrap();
        let forest_dir = tmp.path().join("my-forest");
        write_test_meta(&forest_dir, "my-forest", ForestMode::Feature);

        let result = detect_current_forest(&forest_dir).unwrap();
        assert!(result.is_some());
    }

    #[test]
    fn detect_current_forest_returns_none_outside() {
        let tmp = tempfile::tempdir().unwrap();
        let result = detect_current_forest(tmp.path()).unwrap();
        assert!(result.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_current_forest_maps_physical_symlink_target_to_configured_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let target = tmp.path().join("target").join("linked-forest");
        let alias = base.join("linked-forest");
        std::fs::create_dir_all(&base).unwrap();
        write_test_meta(&target, "linked-forest", ForestMode::Feature);
        std::fs::create_dir_all(target.join("foo-api")).unwrap();
        std::os::unix::fs::symlink(&target, &alias).unwrap();

        let bases = vec![base.as_path()];
        let result = resolve_current_forest(&bases, &target.join("foo-api")).unwrap();

        assert!(result.is_some());
        let (dir, meta) = result.unwrap();
        assert_eq!(dir, alias);
        assert_eq!(meta.name.as_str(), "linked-forest");
    }

    #[test]
    fn resolve_forest_multi_finds_across_bases() {
        let tmp = tempfile::tempdir().unwrap();
        let base_a = tmp.path().join("base-a");
        let base_b = tmp.path().join("base-b");

        // Put forest only in base_b
        write_test_meta(
            &base_b.join("my-feature"),
            "my-feature",
            ForestMode::Feature,
        );
        // base_a exists but is empty
        std::fs::create_dir_all(&base_a).unwrap();

        let bases: Vec<&Path> = vec![base_a.as_path(), base_b.as_path()];
        let (path, meta) =
            resolve_forest_multi(&bases, Some("my-feature"), unread_working_directory()).unwrap();
        assert_eq!(meta.name.as_str(), "my-feature");
        assert_eq!(path, base_b.join("my-feature"));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_forest_multi_prefers_later_metadata_name_over_earlier_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let base_a = tmp.path().join("a-base");
        let base_b = tmp.path().join("b-base");
        let alpha_target = tmp.path().join("target").join("aaa-alpha");
        let dup_dir = base_b.join("zzz-dup");
        std::fs::create_dir_all(&base_a).unwrap();
        std::fs::create_dir_all(&base_b).unwrap();
        write_test_meta(&alpha_target, "alpha", ForestMode::Feature);
        write_test_meta(&dup_dir, "dup", ForestMode::Feature);
        std::os::unix::fs::symlink(&alpha_target, base_a.join("dup")).unwrap();

        let bases: Vec<&Path> = vec![base_a.as_path(), base_b.as_path()];
        let (dir, meta) =
            resolve_forest_multi(&bases, Some("dup"), unread_working_directory()).unwrap();

        assert_eq!(dir, dup_dir);
        assert_eq!(meta.name.as_str(), "dup");
    }

    #[test]
    fn resolve_forest_multi_prefers_readable_target_over_unreadable_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let base_a = tmp.path().join("a-base");
        let base_b = tmp.path().join("b-base");
        let unreadable_alias = base_a.join("dup");
        let readable_target = base_b.join("zzz-dup");
        std::fs::create_dir_all(&unreadable_alias).unwrap();
        std::fs::write(unreadable_alias.join(META_FILENAME), "not valid metadata").unwrap();
        write_test_meta(&readable_target, "dup", ForestMode::Feature);

        let bases: Vec<&Path> = vec![base_a.as_path(), base_b.as_path()];
        let (dir, meta) =
            resolve_forest_multi(&bases, Some("dup"), unread_working_directory()).unwrap();

        assert_eq!(dir, readable_target);
        assert_eq!(meta.name.as_str(), "dup");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_forest_multi_prefers_later_real_dir_over_earlier_symlink_meta_match() {
        let tmp = tempfile::tempdir().unwrap();
        let base_a = tmp.path().join("a-base");
        let base_b = tmp.path().join("b-base");
        let dup_dir = base_b.join("dup");
        std::fs::create_dir_all(&base_a).unwrap();
        std::fs::create_dir_all(&base_b).unwrap();
        write_test_meta(&dup_dir, "dup", ForestMode::Feature);
        std::os::unix::fs::symlink(&dup_dir, base_a.join("dup")).unwrap();

        let bases: Vec<&Path> = vec![base_a.as_path(), base_b.as_path()];
        let (dir, meta) =
            resolve_forest_multi(&bases, Some("dup"), unread_working_directory()).unwrap();

        assert_eq!(dir, dup_dir);
        assert_eq!(meta.name.as_str(), "dup");
    }

    #[test]
    fn resolve_forest_multi_not_found_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let base_a = tmp.path().join("base-a");
        let base_b = tmp.path().join("base-b");
        std::fs::create_dir_all(&base_a).unwrap();
        std::fs::create_dir_all(&base_b).unwrap();

        let bases: Vec<&Path> = vec![base_a.as_path(), base_b.as_path()];
        let result = resolve_forest_multi(&bases, Some("nonexistent"), unread_working_directory());
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not found"));
    }

    #[test]
    fn resolve_forest_multi_resolves_the_given_working_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base");
        let forest_dir = base.join("feat");
        write_test_meta(&forest_dir, "feat", ForestMode::Feature);
        let subdir = forest_dir.join("foo-api");
        std::fs::create_dir_all(&subdir).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let bases = vec![base.as_path()];
        let at = |current: std::io::Result<PathBuf>| WorkingDirectory { current, pwd: None };

        let (dir, meta) = resolve_forest_multi(&bases, None, at(Ok(subdir))).unwrap();
        assert_eq!(dir, forest_dir);
        assert_eq!(meta.name.as_str(), "feat");

        let error = resolve_forest_multi(&bases, None, at(Ok(outside))).unwrap_err();
        assert!(
            error.to_string().contains("not inside a forest directory"),
            "error: {error}"
        );

        let gone = || {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "the working directory is gone",
            ))
        };
        let error = resolve_forest_multi(&bases, None, at(gone())).unwrap_err();
        assert_eq!(error.to_string(), "the working directory is gone");

        let (dir, meta) = resolve_forest_multi(&bases, Some("feat"), at(gone())).unwrap();
        assert_eq!(dir, forest_dir);
        assert_eq!(meta.name.as_str(), "feat");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_forest_multi_keeps_pwd_only_when_it_names_the_working_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("wt");
        let linked_base = tmp.path().join("wt-link");
        let physical = base.join("feat");
        write_test_meta(&physical, "feat", ForestMode::Feature);
        std::os::unix::fs::symlink(&base, &linked_base).unwrap();
        let logical = linked_base.join("feat");
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let bases = vec![base.as_path(), linked_base.as_path()];
        let resolve = |pwd: Option<PathBuf>| {
            let working_directory = WorkingDirectory {
                current: Ok(physical.clone()),
                pwd,
            };
            resolve_forest_multi(&bases, None, working_directory)
                .unwrap()
                .0
        };

        assert_eq!(resolve(Some(logical.clone())), logical);
        assert_eq!(resolve(Some(elsewhere)), physical);
        assert_eq!(resolve(Some(PathBuf::from("wt-link/feat"))), physical);
        assert_eq!(resolve(None), physical);
    }

    fn sample_meta() -> ForestMeta {
        ForestMeta {
            name: ForestName::new("review-sues-dialog".to_string()).unwrap(),
            created_at: Utc.with_ymd_and_hms(2026, 2, 7, 14, 30, 0).unwrap(),
            mode: ForestMode::Review,
            disposable_root_entries: vec![DisposableRootEntry::new(".idea".to_string()).unwrap()],
            repos: vec![
                RepoMeta {
                    name: RepoName::new("foo-api".to_string()).unwrap(),
                    source: AbsolutePath::new(PathBuf::from("/tmp/src/foo-api")).unwrap(),
                    branch: "forest/review-sues-dialog".to_string(),
                    base_branch: "dev".to_string(),
                    remote: Some("origin".to_string()),
                    branch_created: true,
                },
                RepoMeta {
                    name: RepoName::new("foo-web".to_string()).unwrap(),
                    source: AbsolutePath::new(PathBuf::from("/tmp/src/foo-web")).unwrap(),
                    branch: "sue/gh-100/fix-dialog".to_string(),
                    base_branch: "dev".to_string(),
                    remote: Some("upstream".to_string()),
                    branch_created: false,
                },
            ],
        }
    }

    #[test]
    fn round_trip_write_then_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(META_FILENAME);

        let original = sample_meta();
        write_meta(&original, &path).unwrap();
        let serialized = std::fs::read_to_string(&path).unwrap();
        assert!(serialized.contains("disposable_root_entries = [\".idea\"]"));

        let loaded = read_meta(&path).unwrap();
        assert_eq!(loaded.name, original.name);
        assert_eq!(loaded.created_at, original.created_at);
        assert_eq!(loaded.mode, original.mode);
        assert_eq!(
            loaded.disposable_root_entries,
            original.disposable_root_entries
        );
        assert_eq!(loaded.repos.len(), original.repos.len());
        assert_eq!(loaded.repos[0].name.as_str(), "foo-api");
        assert!(loaded.repos[0].branch_created);
        assert_eq!(loaded.repos[0].remote.as_deref(), Some("origin"));
        assert_eq!(loaded.repos[1].name.as_str(), "foo-web");
        assert_eq!(loaded.repos[1].remote.as_deref(), Some("upstream"));
        assert!(!loaded.repos[1].branch_created);
    }

    #[test]
    fn read_rejects_disposable_entry_that_collides_with_repo() {
        let toml = r#"
name = "test-forest"
created_at = "2026-02-07T14:30:00Z"
mode = "feature"
disposable_root_entries = ["repo-a"]

[[repos]]
name = "repo-a"
source = "/tmp/repo-a"
branch = "user/test-forest"
base_branch = "main"
branch_created = true
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(META_FILENAME);
        std::fs::write(&path, toml).unwrap();

        let error = read_meta(&path).unwrap_err().to_string();

        assert!(error.contains("invalid disposable root entries"));
    }

    #[test]
    fn read_meta_with_all_fields() {
        let toml = r#"
name = "test-forest"
created_at = "2026-02-07T14:30:00Z"
mode = "feature"

[[repos]]
name = "foo-api"
source = "/tmp/src/foo-api"
branch = "user/test-forest"
base_branch = "dev"
branch_created = true

[[repos]]
name = "dev-docs"
source = "/tmp/src/dev-docs"
branch = "user/test-forest"
base_branch = "main"
branch_created = true
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(META_FILENAME);
        std::fs::write(&path, toml).unwrap();

        let meta = read_meta(&path).unwrap();
        assert_eq!(meta.name.as_str(), "test-forest");
        assert_eq!(meta.mode, ForestMode::Feature);
        assert_eq!(meta.repos.len(), 2);
        assert_eq!(
            meta.repos[0].source,
            AbsolutePath::new(PathBuf::from("/tmp/src/foo-api")).unwrap()
        );
        assert_eq!(meta.repos[1].base_branch, "main");
        assert_eq!(meta.repos[0].remote, None);
        assert!(meta.disposable_root_entries.is_empty());
    }

    #[test]
    fn handles_review_mode() {
        let toml = r#"
name = "review-pr"
created_at = "2026-02-07T14:30:00Z"
mode = "review"

[[repos]]
name = "foo"
source = "/tmp/foo"
branch = "forest/review-pr"
base_branch = "dev"
branch_created = true
"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(META_FILENAME);
        std::fs::write(&path, toml).unwrap();

        let meta = read_meta(&path).unwrap();
        assert_eq!(meta.mode, ForestMode::Review);
    }
}
