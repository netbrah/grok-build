//! Session I/O relative to pinned directory descriptors. Never follow a symlink
//! during traversal, including while creating a missing ancestor.
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
mod platform {
    use super::*;
    use rustix::fs::{self, AtFlags, Mode, OFlags};
    use rustix::io::Errno;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Component;
    use std::sync::atomic::{AtomicU64, Ordering};

    const DIR: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::CLOEXEC)
        .union(OFlags::NOFOLLOW);
    const SAFE: OFlags = OFlags::CLOEXEC
        .union(OFlags::NOFOLLOW)
        .union(OFlags::NONBLOCK);

    fn invalid() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe session path or file type",
        )
    }

    fn directory(path: &Path, create: bool) -> io::Result<File> {
        let mut parts = path.components();
        let mut fd = if path.is_absolute() {
            parts.next();
            // Darwin spells the system temp roots through two fixed aliases.
            // Start at the actual directories without following either alias.
            #[cfg(target_os = "macos")]
            let root = if path.starts_with("/var") || path.starts_with("/tmp") {
                "/private"
            } else {
                "/"
            };
            #[cfg(not(target_os = "macos"))]
            let root = "/";
            File::from(fs::open(root, DIR, Mode::empty())?)
        } else {
            File::from(fs::open(".", DIR, Mode::empty())?)
        };
        for component in parts {
            let name = match component {
                Component::Normal(name) => name,
                Component::CurDir => continue,
                _ => return Err(invalid()),
            };
            let open = || fs::openat(&fd, name, DIR, Mode::empty());
            fd = match open() {
                Err(Errno::NOENT) if create => {
                    match fs::mkdirat(&fd, name, Mode::RWXU) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(e) => return Err(e.into()),
                    }
                    let child = open()?;
                    fd.sync_all()?;
                    File::from(child)
                }
                result => File::from(result?),
            };
        }
        Ok(fd)
    }

    pub fn ensure_dir(path: &Path) -> io::Result<()> {
        let fd = directory(path, true)?;
        if fd.metadata()?.mode() & 0o777 != 0o700 {
            fd.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
        fd.sync_all()?;
        if let Some(parent) = path.parent() {
            sync_dir(parent)?;
        }
        Ok(())
    }

    pub fn sync_dir(path: &Path) -> io::Result<()> {
        directory(path, false)?.sync_all()
    }

    pub fn list(path: &Path) -> io::Result<Vec<PathBuf>> {
        let mut result = Vec::new();
        for entry in fs::Dir::read_from(directory(path, false)?)? {
            let entry = entry?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name != "." && name != ".." {
                result.push(path.join(name));
            }
        }
        result.sort();
        Ok(result)
    }

    fn parent(path: &Path) -> io::Result<(File, &OsStr)> {
        Ok((
            directory(path.parent().ok_or_else(invalid)?, false)?,
            path.file_name().ok_or_else(invalid)?,
        ))
    }

    fn regular(dir: &File, name: &OsStr, flags: OFlags) -> io::Result<File> {
        let file = File::from(fs::openat(
            dir,
            name,
            flags | SAFE,
            Mode::RUSR | Mode::WUSR,
        )?);
        let meta = file.metadata()?;
        if !meta.is_file() || (flags.contains(OFlags::WRONLY) && meta.nlink() != 1) {
            return Err(invalid());
        }
        Ok(file)
    }

    pub fn open(path: &Path) -> io::Result<File> {
        let (dir, name) = parent(path)?;
        regular(&dir, name, OFlags::RDONLY)
    }

    /// Keep a second name for a journal file. Repeated pins must name the
    /// same inode. The caller syncs the destination directory after the batch.
    pub fn pin_file(source: &Path, target: &Path) -> io::Result<()> {
        let (from, name) = parent(source)?;
        let (to, alias) = parent(target)?;
        let original = regular(&from, name, OFlags::RDONLY)?;
        match fs::linkat(&from, name, &to, alias, AtFlags::empty()) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let pinned = regular(&to, alias, OFlags::RDONLY)?.metadata()?;
        let original = original.metadata()?;
        if (original.dev(), original.ino()) != (pinned.dev(), pinned.ino()) {
            return Err(invalid());
        }
        Ok(())
    }

    /// Append diagnostics or history without ever truncating the target.
    /// The regular-file check rejects links before permissions or content change.
    pub fn open_append(path: &Path) -> io::Result<File> {
        let (dir, name) = parent(path)?;
        let file = regular(&dir, name, OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND)?;
        if file.metadata()?.mode() & 0o777 != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(file)
    }

    pub fn create_exclusive(path: &Path) -> io::Result<File> {
        let (dir, name) = parent(path)?;
        regular(
            &dir,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::APPEND,
        )
    }

    pub fn remove(path: &Path) -> io::Result<()> {
        let (dir, name) = parent(path)?;
        regular(&dir, name, OFlags::RDONLY)?;
        fs::unlinkat(&dir, name, AtFlags::empty())?;
        dir.sync_all()
    }

    pub fn publish(path: &Path, bytes: &[u8], replace: bool) -> io::Result<()> {
        publish_with(path, bytes, replace, File::sync_all, File::sync_all)
    }

    fn publish_with(
        path: &Path,
        bytes: &[u8],
        replace: bool,
        sync_file: impl FnOnce(&File) -> io::Result<()>,
        sync_parent: impl FnOnce(&File) -> io::Result<()>,
    ) -> io::Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (dir, name) = parent(path)?;
        match fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) if fs::FileType::from_raw_mode(st.st_mode) != fs::FileType::RegularFile => {
                return Err(invalid());
            }
            Ok(_) if !replace => return Err(io::ErrorKind::AlreadyExists.into()),
            Ok(_) | Err(Errno::NOENT) => {}
            Err(e) => return Err(e.into()),
        }
        let (tmp, mut file) = loop {
            let tmp = format!(
                ".tmp-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            match regular(
                &dir,
                tmp.as_ref(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
            ) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                result => break (tmp, result?),
            }
        };
        let publish = || -> io::Result<()> {
            file.write_all(bytes)?;
            sync_file(&file)?;
            if replace {
                fs::renameat(&dir, tmp.as_str(), &dir, name)?;
            } else {
                fs::linkat(&dir, tmp.as_str(), &dir, name, AtFlags::empty())?;
                fs::unlinkat(&dir, tmp.as_str(), AtFlags::empty())?;
            }
            sync_parent(&dir)
        };
        let result = publish();
        if result.is_err() {
            let _ = fs::unlinkat(&dir, tmp.as_str(), AtFlags::empty());
        }
        result
    }
    #[cfg(test)]
    mod barriers {
        use super::*;

        fn write_bytes_atomic_with(
            path: &Path,
            bytes: &[u8],
            sync_file: impl FnOnce(&File) -> io::Result<()>,
            sync_parent: impl FnOnce() -> io::Result<()>,
        ) -> io::Result<()> {
            publish_with(path, bytes, true, sync_file, |_| sync_parent())
        }
        #[test]
        fn atomic_write_runs_file_sync_barrier_before_rename_replaces_target() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("summary.json");
            std::fs::write(&target, b"old").unwrap();

            let target_bytes_at_sync = std::cell::RefCell::new(Vec::new());
            write_bytes_atomic_with(
                &target,
                b"new",
                |_| {
                    *target_bytes_at_sync.borrow_mut() = std::fs::read(&target).unwrap();
                    Ok(())
                },
                || Ok(()),
            )
            .unwrap();

            assert_eq!(
                target_bytes_at_sync.borrow().as_slice(),
                b"old",
                "the sync barrier must run on the temp file before the rename commits"
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"new");
        }

        #[test]
        fn atomic_write_syncs_parent_directory_after_the_rename_commits_a_create() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("summary.json");

            let events = std::cell::RefCell::new(Vec::new());
            write_bytes_atomic_with(
                &target,
                b"new",
                |_| {
                    events.borrow_mut().push("sync_file");
                    Ok(())
                },
                || {
                    events.borrow_mut().push(
                        if std::fs::read(&target).is_ok_and(|bytes| bytes == b"new") {
                            "sync_parent_after_rename"
                        } else {
                            "sync_parent_before_rename"
                        },
                    );
                    Ok(())
                },
            )
            .unwrap();

            assert_eq!(
                events.borrow().as_slice(),
                ["sync_file", "sync_parent_after_rename"],
                "the parent-directory sync must run after the rename commits the new entry"
            );
        }

        #[test]
        fn atomic_write_syncs_parent_directory_after_rename_even_when_replacing() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("summary.json");
            std::fs::write(&target, b"old").unwrap();

            let parent_syncs = std::cell::Cell::new(0);
            write_bytes_atomic_with(
                &target,
                b"new",
                |_| Ok(()),
                || {
                    parent_syncs.set(parent_syncs.get() + 1);
                    Ok(())
                },
            )
            .unwrap();

            assert_eq!(
                parent_syncs.get(),
                1,
                "a retry after a failed create-barrier would otherwise skip the parent sync"
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"new");
        }

        #[test]
        fn atomic_write_retries_parent_sync_after_a_failed_create_barrier() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("summary.json");

            let first = write_bytes_atomic_with(
                &target,
                b"new",
                |_| Ok(()),
                || Err(io::Error::other("directory barrier failed")),
            );
            assert_eq!(first.unwrap_err().to_string(), "directory barrier failed");
            assert_eq!(std::fs::read(&target).unwrap(), b"new");

            let parent_syncs = std::cell::Cell::new(0);
            write_bytes_atomic_with(
                &target,
                b"newer",
                |_| Ok(()),
                || {
                    parent_syncs.set(parent_syncs.get() + 1);
                    Ok(())
                },
            )
            .unwrap();

            assert_eq!(parent_syncs.get(), 1);
            assert_eq!(std::fs::read(&target).unwrap(), b"newer");
        }

        #[test]
        fn atomic_write_parent_sync_error_propagates_and_keeps_the_committed_rename() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("summary.json");

            let error = write_bytes_atomic_with(
                &target,
                b"new",
                |_| Ok(()),
                || Err(io::Error::other("directory barrier failed")),
            )
            .unwrap_err();

            assert_eq!(error.to_string(), "directory barrier failed");
            assert_eq!(
                std::fs::read(&target).unwrap(),
                b"new",
                "a failed directory barrier reports the error but never unwinds the committed rename"
            );
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }

        #[test]
        fn atomic_write_sync_barrier_error_propagates_keeps_target_and_leaves_no_temp() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("summary.json");
            std::fs::write(&target, b"old").unwrap();

            let error = write_bytes_atomic_with(
                &target,
                b"new",
                |_| Err(io::Error::other("file barrier failed")),
                || Ok(()),
            )
            .unwrap_err();

            assert_eq!(error.to_string(), "file barrier failed");
            assert_eq!(std::fs::read(&target).unwrap(), b"old");
            assert_eq!(
                std::fs::read_dir(dir.path()).unwrap().count(),
                1,
                "a failed sync must remove its temp file"
            );
        }
    }
}

#[cfg(not(unix))]
mod platform {
    use super::*;
    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "durable no-follow session I/O unavailable",
        ))
    }
    pub fn ensure_dir(_: &Path) -> io::Result<()> {
        unsupported()
    }
    pub fn sync_dir(_: &Path) -> io::Result<()> {
        unsupported()
    }
    pub fn list(_: &Path) -> io::Result<Vec<PathBuf>> {
        unsupported()
    }
    pub fn open(_: &Path) -> io::Result<File> {
        unsupported()
    }
    pub fn pin_file(_: &Path, _: &Path) -> io::Result<()> {
        unsupported()
    }
    pub fn open_append(_: &Path) -> io::Result<File> {
        unsupported()
    }
    pub fn create_exclusive(_: &Path) -> io::Result<File> {
        unsupported()
    }
    pub fn remove(_: &Path) -> io::Result<()> {
        unsupported()
    }
    pub fn publish(_: &Path, _: &[u8], _: bool) -> io::Result<()> {
        unsupported()
    }
}

pub use platform::{
    create_exclusive, ensure_dir, list, open, open_append, pin_file, publish, remove, sync_dir,
};

pub fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = open(path)?;
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session file too large",
        ));
    }
    Ok(bytes)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn pins_reject_symlinked_paths_and_never_replace_an_older_target() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let target = dir.path().join("pin");
        publish(&source, b"old", false).unwrap();
        let alias = dir.path().join("alias");
        symlink(dir.path(), &alias).unwrap();
        assert!(pin_file(&source, &alias.join("pin")).is_err());
        assert!(pin_file(&alias.join("source"), &target).is_err());
        assert!(!target.exists());
        pin_file(&source, &target).unwrap();
        pin_file(&source, &target).unwrap();
        publish(&source, b"new", true).unwrap();
        assert!(pin_file(&source, &target).is_err());
        assert_eq!(read(&target, 3).unwrap(), b"old");
    }

    #[test]
    fn append_is_private_and_rejects_symlinks_and_hardlinks() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("data");
        open_append(&path).unwrap().write_all(b"first").unwrap();
        open_append(&path).unwrap().write_all(b"second").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let alias = root.path().join("alias");
        symlink(&path, &alias).unwrap();
        assert!(open_append(&alias).is_err());
        std::fs::remove_file(&alias).unwrap();
        std::fs::hard_link(&path, &alias).unwrap();
        assert!(open_append(&alias).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"firstsecond");
    }

    #[test]
    fn private_publication_rejects_aliases_and_special_files() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("a/b");
        ensure_dir(&dir).unwrap();
        let path = dir.join("data");
        publish(&path, b"one", false).unwrap();
        assert_eq!(
            publish(&path, b"two", false).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(read(&path, 3).unwrap(), b"one");
        assert!(read(&path, 2).is_err());
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        symlink(&dir, t.path().join("alias")).unwrap();
        symlink(&path, dir.join("file")).unwrap();
        for bad in [
            t.path().join("alias/data"),
            dir.join("file"),
            dir.clone(),
            dir.join("../escape"),
            PathBuf::from("/dev/null"),
        ] {
            assert!(publish(&bad, b"oops", true).is_err());
            assert!(open(&bad).is_err());
        }
        assert_eq!(read(&path, 3).unwrap(), b"one");
        publish(&path, b"two", true).unwrap();
        assert_eq!(read(&path, 3).unwrap(), b"two");
    }
}
