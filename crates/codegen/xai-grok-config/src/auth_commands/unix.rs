use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

fn child(parent: &File, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
    let name = CString::new(name.as_bytes())?;
    // SAFETY: the parent fd and nul-terminated component are live for openat.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a fresh descriptor owned by this call.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) fn open(home: &Path) -> io::Result<(File, bool)> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    // macOS reports temporary directories through the OS-owned /var alias.
    // Walk the fixed physical path, never a caller-supplied symlink target.
    #[cfg(target_os = "macos")]
    let physical = home
        .strip_prefix("/var/folders")
        .ok()
        .map(|p| Path::new("/private/var/folders").join(p));
    #[cfg(target_os = "macos")]
    let home = physical.as_deref().unwrap_or(home);

    let mut dir = File::open("/")?;
    let mut trusted = true;
    for component in home.components() {
        match component {
            Component::RootDir => continue,
            Component::Normal(name) => dir = child(&dir, name, libc::O_DIRECTORY)?,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
        let meta = dir.metadata()?;
        trusted &= (meta.uid() == uid || meta.uid() == 0)
            && (meta.mode() & 0o022 == 0 || meta.mode() & libc::S_ISVTX as u32 != 0);
    }
    let meta = dir.metadata()?;
    trusted &= meta.uid() == uid && meta.mode() & 0o022 == 0;
    let file = child(&dir, OsStr::new(crate::USER_CONFIG_FILENAME), 0)?;
    let meta = file.metadata()?;
    trusted &= meta.is_file() && meta.uid() == uid && meta.mode() & 0o022 == 0 && meta.nlink() == 1;
    Ok((file, trusted))
}
