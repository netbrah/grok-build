//! Markdown loaded automatically into agent prompts.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::implementations::grok_build::read_file::READ_FILE_MAX_BYTES;

fn resolve_within(canonical_boundary: &Path, path: &Path) -> Option<PathBuf> {
    let canonical = dunce::canonicalize(path).ok()?;
    (canonical_boundary.is_absolute() && canonical.starts_with(canonical_boundary))
        .then_some(canonical)
}

/// Keep the caller's spelling for ignore rules and display. Each candidate
/// still passes through `MarkdownFile::open` before its contents are read.
pub fn markdown_paths(canonical_boundary: &Path, dir: &Path) -> Vec<PathBuf> {
    let Some(entries) = resolve_within(canonical_boundary, dir)
        .and_then(|canonical| std::fs::read_dir(canonical).ok())
    else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| dir.join(entry.file_name()))
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        })
        .collect();
    paths.sort();
    paths
}

/// An open, regular file under a caller-approved canonical directory.
pub struct MarkdownFile {
    pub canonical_path: PathBuf,
    file: File,
}

impl MarkdownFile {
    /// Resolve aliases before opening. Never resolve the approved boundary again,
    /// since it could have been replaced by a link after approval.
    pub fn open(canonical_boundary: &Path, path: &Path) -> Option<Self> {
        let canonical_path = resolve_within(canonical_boundary, path)?;
        let file = open_canonical(&canonical_path)?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        Some(Self {
            canonical_path,
            file,
        })
    }

    /// Never inject a partial set of instructions.
    pub fn read_instructions(self) -> Option<String> {
        let mut text = String::new();
        self.file
            .take(READ_FILE_MAX_BYTES as u64 + 1)
            .read_to_string(&mut text)
            .ok()?;
        (text.len() <= READ_FILE_MAX_BYTES).then_some(text)
    }

    pub fn read_prefix(self, limit: usize) -> Option<String> {
        let mut bytes = Vec::new();
        self.file
            .take((limit as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .ok()?;
        let truncated = bytes.len() > limit;
        bytes.truncate(limit);
        if let Err(error) = std::str::from_utf8(&bytes) {
            if !truncated || error.error_len().is_some() {
                return None;
            }
            bytes.truncate(error.valid_up_to());
        }
        String::from_utf8(bytes).ok()
    }
}

#[cfg(unix)]
fn open_canonical(path: &Path) -> Option<File> {
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::Mode;
    use std::os::unix::fs::MetadataExt;

    let expected = path.symlink_metadata().ok()?;
    if !expected.is_file() {
        return None;
    }
    // Hold each parent until its child is open, including the approved directory.
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    let mut dir = File::open("/").ok()?;
    for component in path.parent()?.strip_prefix("/").ok()?.components() {
        let std::path::Component::Normal(name) = component else {
            return None;
        };
        dir = File::from(openat(&dir, name, flags | OFlag::O_DIRECTORY, Mode::empty()).ok()?);
    }
    let file = File::from(openat(&dir, path.file_name()?, flags, Mode::empty()).ok()?);
    let opened = file.metadata().ok()?;
    (opened.dev() == expected.dev() && opened.ino() == expected.ino()).then_some(file)
}

#[cfg(windows)]
fn open_canonical(path: &Path) -> Option<File> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_NAME_NORMALIZED,
        GetFinalPathNameByHandleW,
    };

    for component in path.ancestors() {
        if component.symlink_metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0
            != 0
        {
            return None;
        }
    }
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .ok()?;
    let mut buffer = vec![0_u16; 32768];
    // SAFETY: the file owns the handle through the call and the slice is writable.
    let written = unsafe {
        GetFinalPathNameByHandleW(
            HANDLE(file.as_raw_handle()),
            Some(&mut buffer),
            FILE_NAME_NORMALIZED,
        )
    } as usize;
    if written == 0 || written >= buffer.len() {
        return None;
    }
    let final_path = PathBuf::from(OsString::from_wide(buffer.get(..written)?));
    (dunce::simplified(&final_path) == path).then_some(file)
}

#[cfg(not(any(unix, windows)))]
fn open_canonical(_path: &Path) -> Option<File> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn swapping_a_directory_cannot_redirect_a_markdown_read() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let rules = root.join("rules");
        let other = root.join("other");
        fs::create_dir(&rules).unwrap();
        fs::create_dir(&other).unwrap();
        let path = rules.join("test.md");
        fs::write(&path, "original").unwrap();
        fs::write(other.join("test.md"), "redirected").unwrap();
        let opened = MarkdownFile::open(&rules, &path).unwrap();
        fs::rename(&rules, root.join("old")).unwrap();
        std::os::unix::fs::symlink(&other, &rules).unwrap();
        assert!(markdown_paths(&rules, &rules).is_empty());
        assert!(open_canonical(&path).is_none());
        assert!(MarkdownFile::open(&rules, &path).is_none());
        assert_eq!(opened.read_instructions().as_deref(), Some("original"));
    }

    #[test]
    fn instructions_must_fit_even_if_the_file_grows_after_open() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let path = root.join("AGENTS.md");
        fs::write(&path, "short").unwrap();
        let opened = MarkdownFile::open(&root, &path).unwrap();
        fs::write(&path, vec![b'x'; READ_FILE_MAX_BYTES + 1]).unwrap();
        assert!(opened.read_instructions().is_none());
    }
}
