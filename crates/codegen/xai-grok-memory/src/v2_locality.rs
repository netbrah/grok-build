//! Memory v2 has one coordination database per scope. A per-host journal
//! would split the publisher lease. Inspect the actual mounts even when WAL
//! was forced, before creating any part of the tree.

use std::io;
use std::path::{Component, Path};

use xai_sqlite_journal::JournalMode;

use crate::v2::{MAX_DIRECTORY_ENTRIES, Result, V2StorageError};

type Probe<'a> = &'a dyn Fn(&Path) -> io::Result<bool>;

fn inspect_error(path: &Path, source: io::Error) -> V2StorageError {
    V2StorageError::Io {
        operation: "verify local memory-v2 storage",
        path: path.to_owned(),
        source,
    }
}

fn unsupported(path: &Path) -> V2StorageError {
    V2StorageError::UnsupportedNetworkFilesystem {
        path: path.to_owned(),
    }
}

fn reject(path: &Path) -> V2StorageError {
    inspect_error(
        path,
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "memory-v2 paths must be absolute, regular and free of traversal and symbolic links",
        ),
    )
}

fn check_mount(path: &Path, probe: Probe<'_>) -> Result<()> {
    match probe(path) {
        Ok(false) => Ok(()),
        Ok(true) => Err(unsupported(path)),
        Err(error) => Err(inspect_error(path, error)),
    }
}

fn check_kind(path: &Path, metadata: &std::fs::Metadata) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(reject(path));
        }
    }
    if !metadata.is_file() && !metadata.is_dir() {
        return Err(reject(path));
    }
    Ok(())
}

/// A missing path inherits the mount of the directory that would create it.
/// Check prefix components individually so a dangling symlink is never
/// mistaken for a missing directory.
fn check_path_with(path: &Path, probe: Probe<'_>) -> Result<Option<std::fs::Metadata>> {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(reject(path));
    }
    let mut nearest = None;
    for prefix in path.ancestors() {
        match std::fs::symlink_metadata(prefix) {
            Ok(metadata) => {
                // These system aliases are components of std::env::temp_dir().
                #[cfg(target_os = "macos")]
                if prefix != path
                    && matches!(prefix.to_str(), Some("/tmp" | "/var"))
                    && metadata.is_symlink()
                    && std::fs::read_link(prefix).is_ok_and(|dest| {
                        dest == Path::new("private").join(prefix.file_name().unwrap_or_default())
                    })
                {
                    continue;
                }
                check_kind(prefix, &metadata)?;
                if prefix != path && !metadata.is_dir() {
                    return Err(reject(prefix));
                }
                if nearest.is_none() {
                    nearest = Some((prefix, metadata));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound && nearest.is_none() => {}
            Err(err) => return Err(inspect_error(prefix, err)),
        }
    }
    let (existing, metadata) = nearest.ok_or_else(|| reject(path))?;
    if let Err(error) = check_mount(existing, probe) {
        // A concurrent close can unlink a SQLite side file after stat.
        // Recheck its parent only if the candidate really disappeared.
        if existing == path
            && metadata.is_file()
            && matches!(&error, V2StorageError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound)
            && matches!(std::fs::symlink_metadata(existing), Err(err) if err.kind() == io::ErrorKind::NotFound)
        {
            let parent = existing.parent().ok_or_else(|| reject(path))?;
            check_mount(parent, probe)?;
            return Ok(None);
        }
        return Err(error);
    }
    Ok((existing == path).then_some(metadata))
}

pub(crate) fn check_path(path: &Path) -> Result<()> {
    check_path_with(path, &xai_sqlite_journal::try_is_network_fs).map(|_| ())
}

/// Also fence SQLite's implicit side files, including a hot rollback journal.
pub(crate) fn check_database(path: &Path) -> Result<()> {
    if JournalMode::for_db_path(path) != JournalMode::Wal {
        return Err(unsupported(path));
    }
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        // SQLite itself classifies a local directory at a database filename
        // as an open failure. Preserve that typed convergence error.
        check_path(Path::new(&name))?;
    }
    Ok(())
}

pub(crate) fn preflight_pair(global: &Path, workspace: &Path) -> Result<()> {
    preflight_with(&[global, workspace], &xai_sqlite_journal::try_is_network_fs)
}

pub(crate) fn preflight_scope(scope: &Path) -> Result<()> {
    preflight_with(&[scope], &xai_sqlite_journal::try_is_network_fs)
}

pub(crate) fn preflight_with(scopes: &[&Path], probe: Probe<'_>) -> Result<()> {
    for &scope in scopes {
        let metadata = check_path_with(scope, probe)?;
        if JournalMode::for_db_path(&scope.join("memory_state.sqlite")) != JournalMode::Wal {
            return Err(unsupported(scope));
        }
        let Some(metadata) = metadata else { continue };
        if !metadata.is_dir() {
            return Err(reject(scope));
        }
        let mut pending = vec![scope.to_owned()];
        let mut remaining = MAX_DIRECTORY_ENTRIES;
        while let Some(dir) = pending.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                // A concurrent scope clear can remove a directory after the mount probe.
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(inspect_error(&dir, err)),
            };
            for entry in entries {
                remaining =
                    remaining
                        .checked_sub(1)
                        .ok_or_else(|| V2StorageError::TooManyEntries {
                            path: scope.to_owned(),
                            limit: MAX_DIRECTORY_ENTRIES,
                        })?;
                let path = entry.map_err(|err| inspect_error(&dir, err))?.path();
                let metadata = match std::fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata,
                    // Atomic publication and SQLite cleanup can remove an entry
                    // between readdir and stat. Its parent was already checked.
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(inspect_error(&path, err)),
                };
                check_kind(&path, &metadata)?;
                if let Err(error) = check_mount(&path, probe) {
                    if matches!(&error, V2StorageError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound)
                        && matches!(std::fs::symlink_metadata(&path), Err(err) if err.kind() == io::ErrorKind::NotFound)
                    {
                        continue;
                    }
                    return Err(error);
                }
                if metadata.is_dir() {
                    pending.push(path);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_both_mounts_and_missing_components_before_creating_anything() {
        let temp = tempfile::tempdir().unwrap();
        let global = temp.path().join("global");
        let projects = temp.path().join("workspaces");
        std::fs::create_dir(&projects).unwrap();
        let workspace = projects.join("project");
        for remote in [temp.path(), &projects] {
            let probe = |path: &Path| Ok(path == remote);
            assert!(matches!(
                preflight_with(&[&global, &workspace], &probe),
                Err(V2StorageError::UnsupportedNetworkFilesystem { .. })
            ));
        }
        assert!(
            preflight_with(&[&global, &workspace], &|_| Err(
                io::ErrorKind::PermissionDenied.into()
            ))
            .is_err()
        );
        assert!(!global.exists());
        assert!(!workspace.exists());
    }

    #[test]
    fn concurrent_clear_after_mount_probe_does_not_disable_memory() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("topics");
        std::fs::create_dir(&nested).unwrap();
        preflight_with(&[temp.path()], &|path| {
            if path == nested {
                std::fs::remove_dir(path)?;
            }
            Ok(false)
        })
        .unwrap();
        assert!(!nested.exists());
    }

    #[test]
    fn nested_mount_and_individual_side_file_are_checked() {
        let temp = tempfile::tempdir().unwrap();
        let global = temp.path().join("global");
        let workspace = temp.path().join("workspaces/project");
        for path in ["topics", "archive/old", "observations/_inbox"] {
            let nested = workspace.join(path);
            std::fs::create_dir_all(&nested).unwrap();
            assert!(preflight_with(&[&global, &workspace], &|path| Ok(path == nested)).is_err());
        }
        let sidecar = workspace.join("index.sqlite-shm");
        std::fs::write(&sidecar, []).unwrap();
        assert!(preflight_with(&[&global, &workspace], &|path| Ok(path == sidecar)).is_err());
        assert!(!global.exists());
        assert!(!workspace.join("memory_state.sqlite").exists());
    }
}
