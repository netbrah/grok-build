//! Capped tar.gz archive of a pinned session transcript for a user-consented `/feedback` trace upload.

pub struct ArchiveCaps {
    /// Total packed bytes; packing stops (truncating the archive) once hit.
    pub archive_bytes: u64,
    /// Per-file bytes; larger files are skipped.
    pub file_bytes: u64,
}

pub const FEEDBACK_ARCHIVE_CAPS: ArchiveCaps = ArchiveCaps {
    archive_bytes: 50 * 1024 * 1024,
    file_bytes: 10 * 1024 * 1024,
};

#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    #[error("pack session file: {0}")]
    Pack(#[from] std::io::Error),
    #[error("finalize archive: {0}")]
    Finalize(#[source] std::io::Error),
    #[error("session archive would be empty")]
    Empty,
}

/// Pack the caller's selected transcript columns without reopening a live directory.
pub fn build_session_archive<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    session_id: &str,
) -> Result<Vec<u8>, ArchiveError> {
    build_session_archive_with_caps(files, session_id, &FEEDBACK_ARCHIVE_CAPS)
}

fn build_session_archive_with_caps<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    session_id: &str,
    caps: &ArchiveCaps,
) -> Result<Vec<u8>, ArchiveError> {
    use flate2::Compression;
    use flate2::write::GzEncoder;

    if !valid_component(session_id) {
        return Err(ArchiveError::Empty);
    }
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    let mut remaining = caps.archive_bytes;
    let mut packed = false;
    for (name, bytes) in files {
        if remaining == 0 {
            break;
        }
        if !name.split('/').all(valid_component) {
            continue;
        }
        let size = bytes.len() as u64;
        if size > caps.file_bytes.min(remaining) {
            continue;
        }
        let mut header = tar::Header::new_gnu();
        header.set_size(size);
        header.set_mode(0o600);
        header.set_cksum();
        archive.append_data(&mut header, format!("{session_id}/{name}"), bytes)?;
        packed = true;
        remaining -= size;
    }
    if !packed {
        return Err(ArchiveError::Empty);
    }
    archive
        .into_inner()
        .and_then(|encoder| encoder.finish())
        .map_err(ArchiveError::Finalize)
}

fn valid_component(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\', ':', '\0'])
        && !crate::is_feedback_draft_artifact_name(std::ffi::OsStr::new(name))
}

#[cfg(test)]
#[path = "feedback_archive_tests.rs"]
mod tests;
