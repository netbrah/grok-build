//! Point-in-time candidate view of local session storage.
//!
//! Resolve both roots into logical v2 paths. Directory discovery is read-only.
//! Defer publication checks until lookup so resolving one id does not read every transcript.

use super::Summary;
use super::journal_v2::{SessionTranscriptReader, validate_id, validate_lookup_id};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub(crate) enum RelocationError {
    #[error("invalid relocation {field}: {value:?}")]
    InvalidComponent { field: &'static str, value: String },
    #[error("{operation} {path}: {source}", path = path.display())]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("decode {path}: {source}", path = path.display())]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

pub(crate) type Result<T> = std::result::Result<T, RelocationError>;

fn io_error(operation: &'static str, path: &Path, source: io::Error) -> RelocationError {
    RelocationError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

type SessionCandidates = HashMap<String, Vec<PathBuf>>;

pub(crate) struct RelocationView {
    sessions_root: PathBuf,
    all_candidates: SessionCandidates,
}

impl RelocationView {
    pub(crate) fn load(grok_home: &Path) -> Result<Self> {
        Self::load_for_sessions_root(&grok_home.join("sessions-v2"))
    }

    pub(crate) fn load_for_sessions_root(sessions_root: &Path) -> Result<Self> {
        Ok(Self {
            sessions_root: sessions_root.into(),
            all_candidates: load_candidates(sessions_root, None)?,
        })
    }

    pub(crate) fn session_dirs(&self, cwd: Option<&str>) -> Result<Vec<PathBuf>> {
        let mut paths = self.collect_sessions(cwd, |path, _| path)?;
        paths.sort();
        Ok(paths)
    }

    /// Return the metadata that established publication. Reopening here
    /// would scan the same segment twice and could select a different cut.
    pub(crate) fn session_summaries(&self, cwd: Option<&str>) -> Result<Vec<Summary>> {
        self.collect_sessions(cwd, |_, summary| summary)
    }

    fn collect_sessions<T>(
        &self,
        cwd: Option<&str>,
        project: impl Fn(PathBuf, Summary) -> T,
    ) -> Result<Vec<T>> {
        let requested = cwd.map(|cwd| {
            self.sessions_root
                .join(xai_grok_config::encode_cwd_dirname(cwd))
        });
        let mut result = Vec::new();
        for (id, paths) in &self.all_candidates {
            if let Some(requested) = &requested
                && !paths
                    .iter()
                    .any(|p| p.parent() == Some(requested.as_path()))
            {
                continue;
            }
            if let Some((path, summary)) = published_for_list(id, paths)?
                && requested
                    .as_deref()
                    .is_none_or(|cwd| path.parent() == Some(cwd))
            {
                result.push(project(path, summary));
            }
        }
        Ok(result)
    }

    /// Rank cheap metadata before opening journals. Summary timestamps are
    /// hints only. A missing v2 cache still participates via the journal.
    pub(crate) fn recent_summaries(&self, maximum: usize) -> Result<Vec<Summary>> {
        let mut ranked = Vec::new();
        for (id, paths) in &self.all_candidates {
            let modified = paths
                .iter()
                .filter_map(|path| modified_hint(path, &self.sessions_root))
                .max();
            if let Some(modified) = modified {
                ranked.push((std::cmp::Reverse(modified), id));
            }
        }
        ranked.sort_unstable();
        let mut selected = Vec::new();
        for (_, id) in ranked.into_iter().take(maximum) {
            if let Some(paths) = self.all_candidates.get(id)
                && let Some((_, summary)) = published_for_list(id, paths)?
            {
                selected.push(summary);
            }
        }
        Ok(selected)
    }

    /// Tombstones survive failed remote deletions. A retry still needs the
    /// exact local directory, without making it discoverable to other reads.
    pub(crate) fn find_for_delete(grok_home: &Path, id: &str) -> Result<Option<PathBuf>> {
        validate_session_id(id)?;
        let candidates = load_candidates(&grok_home.join("sessions-v2"), Some(id))?;
        let paths = candidates.get(id).map(Vec::as_slice).unwrap_or_default();
        published(paths, |path| {
            SessionTranscriptReader::open_for_delete(path)
                .map(|reader| ((), reader.accepted_cut().is_some()))
        })
        .map(|entry| entry.map(|(dir, ())| dir))
    }

    pub(crate) fn find_persisted_session_dir(&self, session_id: &str) -> Result<Option<PathBuf>> {
        published_path(self.paths(session_id)?)
    }

    pub(crate) fn find_any_session_dir(&self, session_id: &str) -> Result<Option<PathBuf>> {
        let paths = self.paths(session_id)?;
        match paths {
            [path] => Ok(Some(path.clone())),
            _ => published_path(paths),
        }
    }

    fn paths(&self, session_id: &str) -> Result<&[PathBuf]> {
        validate_session_id(session_id)?;
        Ok(self
            .all_candidates
            .get(session_id)
            .map(Vec::as_slice)
            .unwrap_or_default())
    }
}

fn validate_session_id(id: &str) -> Result<()> {
    validate_lookup_id(id).map_err(|_| RelocationError::InvalidComponent {
        field: "session id",
        value: id.into(),
    })
}

fn modified_hint(path: &Path, root: &Path) -> Option<std::time::SystemTime> {
    fn summary_mtime(path: &Path) -> Option<std::time::SystemTime> {
        xai_grok_config::session_io::open(&path.join(super::SUMMARY_FILE))
            .ok()?
            .metadata()
            .ok()?
            .modified()
            .ok()
    }
    summary_mtime(path)
        .or_else(|| {
            if !root.ends_with("sessions-v2") {
                return None;
            }
            let legacy = root
                .with_file_name("sessions")
                .join(path.strip_prefix(root).ok()?);
            summary_mtime(&legacy)
        })
        .or_else(|| {
            let metadata = fs::symlink_metadata(path.join("journal")).ok()?;
            if !metadata.is_dir() {
                return None;
            }
            metadata.modified().ok()
        })
}

fn published_path(paths: &[PathBuf]) -> Result<Option<PathBuf>> {
    published(paths, SessionTranscriptReader::published_summary)
        .map(|entry| entry.map(|(dir, _)| dir))
}

fn published_for_list(id: &str, paths: &[PathBuf]) -> Result<Option<(PathBuf, Summary)>> {
    match published(paths, SessionTranscriptReader::published_summary) {
        Err(RelocationError::Io { source, .. }) if source.kind() == io::ErrorKind::InvalidData => {
            tracing::warn!(%id, %source, "skipping unreadable session");
            Ok(None)
        }
        result => result,
    }
}

/// A journal takes precedence over a legacy copy, including when the cwd
/// changed. Two publications of the same kind are ambiguous.
fn published<T>(
    paths: &[PathBuf],
    probe: impl Fn(&Path) -> io::Result<(T, bool)>,
) -> Result<Option<(PathBuf, T)>> {
    let mut selected = None;
    let mut best_kind = None;
    for path in paths {
        let (value, is_v2) = match probe(path) {
            Ok(entry) => entry,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io_error("open session", path, e)),
        };
        match (best_kind, is_v2) {
            (None, _) | (Some(false), true) => {
                selected = Some((path.clone(), value));
                best_kind = Some(is_v2);
            }
            (Some(true), false) => {}
            _ => selected = None,
        }
    }
    Ok(selected)
}

fn entries(path: &Path) -> Result<Vec<PathBuf>> {
    match xai_grok_config::session_io::list(path) {
        Ok(entries) => Ok(entries),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(io_error("read", path, error)),
    }
}

fn is_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error("inspect", path, error)),
    }
}

fn load_candidates(sessions_root: &Path, deleting: Option<&str>) -> Result<SessionCandidates> {
    let legacy = sessions_root
        .ends_with("sessions-v2")
        .then(|| sessions_root.with_file_name("sessions"));
    let mut unique = BTreeSet::new();
    for root in std::iter::once(sessions_root).chain(legacy.as_deref()) {
        for cwd in entries(root)? {
            if !is_directory(&cwd)? {
                continue;
            }
            let Some(bucket) = cwd.file_name() else {
                continue;
            };
            for session in entries(&cwd)? {
                let Some(id) = session.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                let validation = if root.ends_with("sessions-v2") {
                    validate_id(id)
                } else {
                    validate_lookup_id(id)
                };
                if validation.is_err() || !is_directory(&session)? {
                    continue;
                }
                if let Some(target) = deleting {
                    if target != id {
                        continue;
                    }
                } else if let Some(home) = sessions_root.parent()
                    && sessions_root
                        .file_name()
                        .is_some_and(|name| name == "sessions-v2" || name == "sessions")
                {
                    let marker = crate::session::tombstone::marker_path_in(home, id);
                    match fs::symlink_metadata(&marker) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Ok(_) => continue,
                        Err(error) => return Err(io_error("inspect tombstone", &marker, error)),
                    }
                }
                unique.insert((id.to_owned(), sessions_root.join(bucket).join(id)));
            }
        }
    }
    let mut all = SessionCandidates::new();
    for (id, path) in unique {
        all.entry(id).or_default().push(path);
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn discovery_is_read_only_and_prefers_one_published_session() {
        use crate::session::storage::{journal_v2::Journal, search_content::write_test_summary};
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cwd = "/repo";
        let bucket = xai_grok_config::encode_cwd_dirname(cwd);
        let legacy = home.join("sessions").join(&bucket).join("sid");
        let logical = home.join("sessions-v2").join(&bucket).join("sid");
        fs::create_dir_all(&legacy).unwrap();
        write_test_summary(&legacy, "sid", cwd);
        let source = fs::read(legacy.join("summary.json")).unwrap();
        let view = RelocationView::load(home).unwrap();
        assert_eq!(
            view.session_dirs(None).unwrap(),
            std::slice::from_ref(&logical)
        );
        assert!(!home.join("sessions-v2").exists());

        // An interrupted import can leave a cache and a directory. Neither
        // should replace the legacy publication or create a second row.
        fs::create_dir_all(&logical).unwrap();
        fs::write(logical.join("summary.json"), b"discard").unwrap();
        let stub = logical.with_file_name("stub");
        fs::create_dir_all(&stub).unwrap();
        // Even a real lease header does not publish a session.
        let _lease = Journal::acquire(&stub).unwrap();
        write_test_summary(&stub, "stub", cwd);
        let view = RelocationView::load(home).unwrap();
        assert_eq!(
            view.session_dirs(Some(cwd)).unwrap(),
            std::slice::from_ref(&logical)
        );
        assert_eq!(view.find_persisted_session_dir("stub").unwrap(), None);
        assert!(view.find_persisted_session_dir("../sid").is_err());
        assert!(
            SessionTranscriptReader::open(&logical)
                .unwrap()
                .accepted_cut()
                .is_none()
        );

        // The first writable open imports the legacy view. Removing caches
        // must not hide the completed publication.
        drop(Journal::acquire(&logical).unwrap());
        fs::remove_file(logical.join("summary.json")).unwrap();
        let view = RelocationView::load(home).unwrap();
        assert_eq!(
            view.session_dirs(None).unwrap(),
            std::slice::from_ref(&logical)
        );
        assert_eq!(
            view.find_persisted_session_dir("sid").unwrap(),
            Some(logical.clone())
        );
        assert!(
            SessionTranscriptReader::open(&logical)
                .unwrap()
                .accepted_cut()
                .is_some()
        );
        assert_eq!(fs::read(legacy.join("summary.json")).unwrap(), source);
    }

    #[test]
    fn legacy_ids_remain_discoverable_without_relaxing_v2_names() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let id = format!("Archived_{}", "t".repeat(63));
        let source = home.join("sessions").join("%2Fwork").join(&id);
        fs::create_dir_all(&source).unwrap();
        crate::session::storage::search_content::write_test_summary(&source, &id, "/work");
        let logical = home.join("sessions-v2").join("%2Fwork").join(&id);
        fs::create_dir_all(logical.with_file_name("Uppercase")).unwrap();

        let view = RelocationView::load(home).unwrap();
        assert_eq!(
            view.find_persisted_session_dir(&id).unwrap(),
            Some(logical.clone())
        );
        assert_eq!(view.session_dirs(None).unwrap(), [logical]);
        assert_eq!(view.find_any_session_dir("Uppercase").unwrap(), None);
        assert!(view.find_any_session_dir("../escaped").is_err());
        assert!(view.find_any_session_dir(&"A".repeat(129)).is_err());
    }

    #[test]
    fn tombstoned_sessions_are_visible_only_to_delete_retries() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let source = home.join("sessions").join("%2Fwork").join("sid");
        std::fs::create_dir_all(&source).unwrap();
        crate::session::storage::search_content::write_test_summary(&source, "sid", "/work");
        let logical = home.join("sessions-v2").join("%2Fwork").join("sid");
        let view = RelocationView::load(home).unwrap();
        assert!(view.recent_summaries(0).unwrap().is_empty());
        let recents = view.recent_summaries(1).unwrap();
        assert_eq!(recents.len(), 1);
        assert_eq!(recents[0].info.id.0.as_ref(), "sid");
        let marker = crate::session::tombstone::marker_path_in(home, "sid");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(marker, b"").unwrap();
        let view = RelocationView::load(home).unwrap();
        assert!(view.session_dirs(None).unwrap().is_empty());
        assert!(view.recent_summaries(1).unwrap().is_empty());
        assert!(view.find_any_session_dir("sid").unwrap().is_none());
        assert_eq!(
            RelocationView::find_for_delete(home, "sid").unwrap(),
            Some(logical)
        );
    }

    #[test]
    fn ambiguous_legacy_ids_do_not_pick_an_arbitrary_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        for cwd in ["/alpha", "/beta"] {
            let path = tmp
                .path()
                .join("sessions")
                .join(xai_grok_config::encode_cwd_dirname(cwd))
                .join("id");
            fs::create_dir_all(&path).unwrap();
            crate::session::storage::search_content::write_test_summary(&path, "id", cwd);
        }
        let view = RelocationView::load(tmp.path()).unwrap();
        assert!(view.session_dirs(None).unwrap().is_empty());
        assert!(view.session_dirs(Some("/alpha")).unwrap().is_empty());
        assert_eq!(view.find_persisted_session_dir("id").unwrap(), None);
        assert!(view.session_summaries(None).unwrap().is_empty());
        assert!(view.recent_summaries(1).unwrap().is_empty());

        let publish = |cwd: &str| {
            let dir = xai_grok_config::sessions_cwd_dir_in(tmp.path(), cwd).join("id");
            drop(crate::session::storage::journal_v2::Journal::acquire(&dir).unwrap());
        };
        publish("/beta");
        let view = RelocationView::load(tmp.path()).unwrap();
        assert!(view.session_summaries(Some("/alpha")).unwrap().is_empty());
        for rows in [
            view.session_summaries(None).unwrap(),
            view.recent_summaries(1).unwrap(),
        ] {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].info.cwd, "/beta");
        }
        publish("/alpha");
        let view = RelocationView::load(tmp.path()).unwrap();
        assert!(view.session_summaries(None).unwrap().is_empty());
        assert!(view.recent_summaries(1).unwrap().is_empty());
    }

    #[test]
    fn load_skips_cwd_bucket_that_vanishes_during_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().to_path_buf();
        fs::create_dir_all(&sessions).unwrap();
        for i in 0..32 {
            let _ = fs::create_dir_all(sessions.join(format!("%2Fstable{i}")).join("sid"));
        }

        let stop = Arc::new(AtomicBool::new(false));
        let writer_root = sessions.clone();
        let writer_stop = Arc::clone(&stop);
        let writer = std::thread::spawn(move || {
            let bucket = writer_root.join("%2Ftmp%2F.tmprace%2Frepo");
            while !writer_stop.load(Ordering::Relaxed) {
                let sid = bucket.join("sid");
                let _ = fs::create_dir_all(&sid);
                let _ = fs::write(sid.join("summary.json"), b"{}");
                let _ = fs::remove_dir_all(&bucket);
            }
        });

        for _ in 0..200 {
            RelocationView::load_for_sessions_root(&sessions)
                .expect("a cwd bucket deleted mid-scan must not fail listing");
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().expect("writer thread");
    }
}
