//! Shared read preflight, separate from acquisition and model read tracking.

use std::path::{Path, PathBuf};

use crate::types::resources::{GitignoreFilter, RespectGitignore, SharedResources};

pub async fn resolve_read_path(logical: &Path) -> (PathBuf, Option<String>) {
    match crate::util::fs::try_canonicalize(logical).await {
        Ok(path) => (path, None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match crate::util::try_resolve_unicode_filename(logical).await {
                Some(found) => (found.resolved_path, Some(found.note)),
                None => (logical.to_path_buf(), None),
            }
        }
        Err(_) => (logical.to_path_buf(), None),
    }
}

#[derive(Debug)]
pub(crate) enum ReadPathDenial {
    Ignored,
    Other(String),
}

pub(crate) struct ReadPathFacts {
    pub in_memory: bool,
}

pub(crate) fn ignored_message(display: &Path) -> String {
    format!(
        "Error: {} is ignored by .gitignore and cannot be read.",
        display.display()
    )
}

/// A journal blob name is not a model read capability.
pub(crate) fn session_blob(path: &Path) -> bool {
    path.parent()
        .is_some_and(|parent| parent.ends_with("blobs"))
        && path.extension().is_some_and(|ext| ext == "bin")
        && path
            .file_stem()
            .and_then(|name| name.to_str())
            .is_some_and(|stem| stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit()))
        && path.ancestors().any(|dir| dir.ends_with("sessions-v2"))
}

/// Same checks as [`validate_read_paths`], plus whether the path is in memory.
pub(crate) async fn inspect_read_paths(
    resources: &SharedResources,
    logical: &Path,
    physical: &Path,
    ignored_display: Option<&Path>,
) -> Result<ReadPathFacts, ReadPathDenial> {
    if session_blob(logical) || session_blob(physical) {
        return Err(ReadPathDenial::Other(
            "Use an accepted output reference.".to_owned(),
        ));
    }
    let mut in_memory =
        match crate::types::memory_v2::validate_memory_v2_read(resources, logical).await {
            Ok(flag) => flag,
            Err(error) => return Err(ReadPathDenial::Other(error)),
        };
    if physical != logical {
        match crate::types::memory_v2::validate_memory_v2_read(resources, physical).await {
            Ok(flag) => in_memory |= flag,
            Err(error) => return Err(ReadPathDenial::Other(error)),
        }
    }
    if let Some(_display) = ignored_display {
        let filter = {
            let resources = resources.lock().await;
            if resources
                .get::<RespectGitignore>()
                .is_some_and(|respect| respect.0)
            {
                resources.get::<GitignoreFilter>().cloned()
            } else {
                None
            }
        };
        if let Some(filter) = filter {
            let logical = logical.to_path_buf();
            let physical = physical.to_path_buf();
            let ignored =
                tokio_util::task::AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
                    filter.is_logical_path_ignored(&logical) || filter.is_ignored(&physical)
                }))
                .await
                .map_err(|_| ReadPathDenial::Other("Read policy worker failed".to_owned()))?;
            if ignored {
                return Err(ReadPathDenial::Ignored);
            }
        }
    }
    Ok(ReadPathFacts { in_memory })
}

/// Apply memory and opted-in ignored-file policy without recording a model read.
///
/// # Errors
/// Returns the existing memory-policy or ignored-file denial message.
pub async fn validate_read_paths(
    resources: &SharedResources,
    logical: &Path,
    physical: &Path,
    ignored_display: Option<&Path>,
) -> Result<(), String> {
    inspect_read_paths(resources, logical, physical, ignored_display)
        .await
        .map(|_| ())
        .map_err(|denial| match denial {
            ReadPathDenial::Ignored => match ignored_display {
                Some(display) => ignored_message(display),
                None => "Error: path is ignored by .gitignore and cannot be read.".to_owned(),
            },
            ReadPathDenial::Other(error) => error,
        })
}

#[test]
fn spill_direct_blob_names_cannot_bypass_the_store() {
    let blob = format!("{}.bin", "e".repeat(64));
    assert!(session_blob(
        &Path::new("data/sessions-v2/session/blobs").join(&blob)
    ));
    assert!(!session_blob(&Path::new("data/session/blobs").join(&blob)));
    assert!(!session_blob(Path::new(
        "data/sessions-v2/session/blobs/example.bin"
    )));
}
