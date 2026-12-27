//! A transcript owns the accepted bytes of one cut. Logical file names are
//! projections for existing clients, never additional journal authorities.
mod cas;
pub(crate) mod child;
#[cfg(test)]
mod child_tests;
mod compaction;
mod compat_v1;
mod lease;
mod lineage;
mod recovery;
mod segment;
mod store;

use super::{
    CHAT_HISTORY_FILE, ConversationItem, SUMMARY_FILE, SessionUpdate, SessionUpdateEnvelope,
    Summary, UPDATES_FILE,
};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use xai_grok_session_kernel::{
    chain,
    frame::{FactKind, Operation, SegmentCutRef},
};

#[cfg(test)]
pub(crate) use store::force_roll;
pub(crate) use store::{DEFAULT_MAX_CRASH_RESTARTS, Journal, import};

/// Read and fold the Layer 4A step state from disk without acquiring a writer lease.
pub(crate) fn read_step_state(
    root: &Path,
    max_crash_restarts: u8,
) -> io::Result<xai_grok_session_kernel::step_fold::StepFoldState> {
    retry_cut(|| {
        let disk = recovery::scan(root)?;
        let folded = chain::fold(&disk.frames).map_err(invalid)?;
        let owned: Vec<xai_grok_session_kernel::frame::Frame> =
            folded.frames.into_iter().cloned().collect();
        xai_grok_session_kernel::step_fold::fold_step_frames(&owned, max_crash_restarts)
            .map_err(invalid)
    })
}

/// Read an immutable CAS blob by its 32-byte BLAKE3 hash without acquiring a writer lease.
pub(crate) fn read_cas_blob(
    root: &Path,
    hash: &xai_grok_session_kernel::frame::Blake3Hash,
) -> io::Result<Vec<u8>> {
    cas::get_blob(root, hash)
}

type Files = BTreeMap<String, Vec<u8>>;
type Outputs = BTreeMap<String, xai_grok_session_kernel::frame::Payload>;

fn is_output_key(key: &str) -> bool {
    key.strip_prefix("grok-output:").is_some_and(|id| {
        id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn invalid(message: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

fn retry_cut<T>(mut read: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..2 {
        match read() {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            result => return result,
        }
    }
    read()
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}

/// Some legacy IDs include uppercase letters. They may be read for an
/// explicit fork, but must never be case-folded into a v2 writer identity.
pub(crate) fn validate_lookup_id(id: &str) -> io::Result<()> {
    if !(1..=128).contains(&id.len())
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe session id",
        ));
    }
    Ok(())
}

pub(crate) fn validate_id(id: &str) -> io::Result<()> {
    if !(1..=64).contains(&id.len())
        || !id
            .bytes()
            .all(|b| matches!(b,b'a'..=b'z'|b'0'..=b'9'|b'_'|b'-'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "noncanonical session id",
        ));
    }
    Ok(())
}

/// External per-session lock file placed outside `dir` (`<parent>/.lock-<session_id>`)
/// so whole-session TTL expiration and writer acquisition serialize cleanly across processes (B1).
fn external_lock_path(dir: &Path) -> Option<PathBuf> {
    let parent = dir.parent()?;
    let name = dir.file_name()?.to_str()?;
    if name.is_empty() || name.starts_with('.') {
        return None;
    }
    Some(parent.join(format!(".lock-{name}")))
}

fn open_external_lock_file(dir: &Path) -> io::Result<Option<std::fs::File>> {
    let Some(lock_path) = external_lock_path(dir) else {
        return Ok(None);
    };
    if let Some(parent) = lock_path.parent()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    Ok(Some(file))
}

/// Remove the external session lock file after the expired session directory has been
/// renamed away while still holding the lock (B1).
pub(crate) fn cleanup_external_lock(dir: &Path) {
    if let Some(lock_path) = external_lock_path(dir) {
        let _ = std::fs::remove_file(lock_path);
    }
}

/// Acquire the cross-process external session lock (blocking) for writer acquisition (B1).
pub(crate) fn lock_session_dir_for_acquire(dir: &Path) -> io::Result<Option<std::fs::File>> {
    let Some(file) = open_external_lock_file(dir)? else {
        return Ok(None);
    };
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(Some(file))
}

/// Try to acquire the cross-process external session lock (non-blocking) for TTL expiration (B1).
/// Returns `Ok(None)` if another process is actively acquiring or expiring this session.
pub(crate) fn try_lock_session_dir_for_expiration(dir: &Path) -> io::Result<Option<std::fs::File>> {
    let Some(file) = open_external_lock_file(dir)? else {
        return Ok(None);
    };
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(err) => Err(err),
    }
}

pub(crate) fn has_live_writer(dir: &Path) -> bool {
    store::has_live_writer(dir)
}

/// Legacy v1 `workflows/` directory for an un-imported session under `sessions-v2/` (F19).
pub(crate) fn legacy_workflows_dir(dir: &Path) -> Option<PathBuf> {
    compat_v1::source(dir)
        .filter(|source| source != dir)
        .map(|source| source.join("workflows"))
}

/// A cache timestamp cannot authorize removal of a live writer or
/// resurrection of an older v1 copy. Whole-session expiration is separate
/// from collecting individual CAS objects, which are never swept here.
pub(crate) fn eligible_for_expiration(dir: &Path) -> io::Result<bool> {
    if has_live_writer(dir) {
        return Ok(false);
    }
    if dir
        .parent()
        .and_then(Path::parent)
        .is_some_and(|root| root.ends_with("sessions"))
    {
        return Ok(false);
    }
    if let Some(source) = compat_v1::source(dir)
        && source != dir
        && optional(xai_grok_config::session_io::open(
            &source.join(SUMMARY_FILE),
        ))?
        .is_some()
    {
        return Ok(false);
    }
    let disk = recovery::scan(dir)?;
    Ok(disk.leases.last().is_none_or(|lease| {
        disk.frames.last().is_some_and(|frame| {
            frame.generation() == lease.generation
                && matches!(
                    frame.entry(),
                    xai_grok_session_kernel::frame::JournalEntryKind::LeaseReleased
                )
        })
    }))
}

fn install(files: &mut Files, kind: FactKind, bytes: Vec<u8>) {
    use FactKind::*;
    let (name, append) = match kind {
        ChatAppend => (CHAT_HISTORY_FILE, true),
        ChatSnapshot => (CHAT_HISTORY_FILE, false),
        Update => (UPDATES_FILE, true),
        UpdatesSnapshot => (UPDATES_FILE, false),
        Metadata => (SUMMARY_FILE, false),
        Usage => (super::USAGE_FILE, false),
        Announcement => (super::ANNOUNCEMENT_STATE_FILE, false),
        Rewind => ("rewind_points.jsonl", false),
        RewindPoint => ("rewind_points.jsonl", true),
        Btw => ("btw_history.jsonl", true),
        Event => ("events.jsonl", true),
        Checkpoint(id) => {
            files.insert(
                format!("compaction_checkpoints/{}.json", uuid::Uuid::from_bytes(id)),
                bytes,
            );
            return;
        }
        Edit | Import | Receipt | ChildContract => return,
    };
    if append {
        files.entry(name.to_owned()).or_default().extend(bytes);
    } else {
        files.insert(name.to_owned(), bytes);
    }
}

struct View {
    files: Files,
    outputs: Outputs,
    inherited: Option<Vec<u8>>,
}

fn project(root: &Path, journal: &chain::Journal<'_>, depth: usize) -> io::Result<View> {
    let mut files = Files::new();
    let mut outputs = Outputs::new();
    let inherited = lineage::inherited(root, journal, depth)?;
    if let Some(prefix) = &inherited {
        files.insert(CHAT_HISTORY_FILE.to_owned(), prefix.clone());
    }
    for frame in &journal.frames {
        if let Some(Operation::V1 {
            facts,
            operation_id,
        }) = frame.operation()
        {
            if is_output_key(operation_id) {
                let [fact] = facts.as_slice() else {
                    return Err(invalid("invalid output receipt"));
                };
                if fact.kind != FactKind::Receipt
                    || !matches!(
                        frame.entry(),
                        xai_grok_session_kernel::frame::JournalEntryKind::Standalone
                    )
                {
                    return Err(invalid("invalid output receipt"));
                }
                outputs.insert(operation_id.clone(), fact.payload.clone());
            }
            let mut changes = facts
                .iter()
                .map(|fact| Ok((fact.kind, cas::resolve(root, &fact.payload)?)))
                .collect::<io::Result<Vec<_>>>()?;
            if let Some(base) = &inherited {
                lineage::restore(base, &mut changes)?;
            }
            if let xai_grok_session_kernel::frame::JournalEntryKind::CompactionCommitted(
                checkpoint,
            ) = frame.entry()
            {
                compaction::verify(checkpoint, &changes)?;
            }
            for (kind, bytes) in changes {
                install(&mut files, kind, bytes);
            }
        }
    }
    Ok(View {
        files,
        outputs,
        inherited,
    })
}

#[derive(Clone, Debug)]
pub struct SessionTranscriptReader {
    outputs: Outputs,
    root: PathBuf,
    files: Files,
    cut: Option<SegmentCutRef>,
    active: Option<PathBuf>,
}

impl SessionTranscriptReader {
    pub fn open_in(home: &Path, cwd: &str, id: &str) -> io::Result<Self> {
        validate_lookup_id(id)?;
        Self::open(&xai_grok_config::sessions_cwd_dir_in(home, cwd).join(id))
    }

    fn check_marker(dir: &Path) -> io::Result<()> {
        if let Some(root) = dir
            .parent()
            .and_then(Path::parent)
            .filter(|r| r.ends_with("sessions-v2"))
            && let (Some(home), Some(id)) =
                (root.parent(), dir.file_name().and_then(|s| s.to_str()))
            && optional(xai_grok_config::session_io::open(
                &crate::session::tombstone::marker_path_in(home, id),
            ))?
            .is_some()
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    }

    pub fn open(dir: &Path) -> io::Result<Self> {
        Self::check_marker(dir)?;
        Self::open_for_delete(dir)
    }

    fn check_identity(dir: &Path, summary: &Summary, published: bool) -> io::Result<()> {
        if dir
            .parent()
            .and_then(Path::parent)
            .is_some_and(|p| p.ends_with("sessions-v2"))
        {
            if published {
                validate_id(&summary.info.id.0)?;
            } else {
                validate_lookup_id(&summary.info.id.0)?;
            }
            if dir.file_name().and_then(|n| n.to_str()) != Some(summary.info.id.0.as_ref()) {
                return Err(invalid("summary identity mismatch"));
            }
        }
        Ok(())
    }

    /// List at the same physical cut as open(), without reading unrelated
    /// sidecars, media, or the history of each legacy session. The flag is
    /// true only when the journal contains a publication, not just a lease.
    pub(crate) fn published_summary(dir: &Path) -> io::Result<(Summary, bool)> {
        Self::check_marker(dir)?;
        Self::summary_with_scan(dir, recovery::scan)
    }

    fn summary_with_scan(
        dir: &Path,
        mut scan: impl FnMut(&Path) -> io::Result<recovery::Disk>,
    ) -> io::Result<(Summary, bool)> {
        let disk = retry_cut(|| scan(dir))?;
        let metadata = disk.frames.iter().rev().find_map(|frame| {
            let Operation::V1 { facts, .. } = frame.operation()?;
            facts
                .iter()
                .rev()
                .find(|fact| fact.kind == FactKind::Metadata)
        });
        let summary = if let Some(fact) = metadata {
            serde_json::from_slice(&cas::resolve(dir, &fact.payload)?).map_err(invalid)?
        } else {
            if disk.frames.iter().any(|frame| {
                matches!(frame.operation(),
                Some(Operation::V1 { operation_id, .. }) if operation_id == child::CONTRACT)
            }) {
                return Err(io::ErrorKind::NotFound.into());
            }
            let source = compat_v1::source(dir).ok_or(io::ErrorKind::NotFound)?;
            compat_v1::summary(&source)?
        };
        Self::check_identity(dir, &summary, metadata.is_some())?;
        Ok((summary, metadata.is_some()))
    }

    pub(crate) fn open_for_delete(dir: &Path) -> io::Result<Self> {
        let reader = retry_cut(|| Self::read(dir))?;
        Self::check_identity(dir, &reader.summary()?, reader.cut.is_some())?;
        Ok(reader)
    }

    fn read(dir: &Path) -> io::Result<Self> {
        let root = dir.to_owned();
        let disk = recovery::scan(dir)?;
        let journal = chain::fold(&disk.frames).map_err(invalid)?;
        let View {
            mut files, outputs, ..
        } = project(dir, &journal, 0)?;
        if !files.contains_key(SUMMARY_FILE) {
            if journal.operations.contains_key(child::CONTRACT) {
                return Err(io::ErrorKind::NotFound.into());
            }
            let source = compat_v1::source(dir).ok_or(io::ErrorKind::NotFound)?;
            let files = compat_v1::read(&source)?;
            return Ok(Self {
                root,
                files,
                outputs: Outputs::new(),
                cut: None,
                active: None,
            });
        }
        compat_v1::sidecars(dir, &mut files)?;
        Ok(Self {
            root,
            files,
            outputs,
            cut: journal.tail,
            active: disk.active,
        })
    }

    /// The accepted receipt grants access. Never use model text as a path or digest.
    pub(crate) fn read_spill(&self, reference: &str) -> io::Result<Vec<u8>> {
        let payload = self
            .outputs
            .get(reference)
            .ok_or(io::ErrorKind::PermissionDenied)?;
        cas::resolve(&self.root, payload)
    }

    pub fn accepted_cut(&self) -> Option<SegmentCutRef> {
        self.cut
    }
    pub fn active_segment(&self) -> Option<&Path> {
        self.active.as_deref()
    }
    pub fn is_current(&self) -> io::Result<bool> {
        let now = Self::open(&self.root)?;
        Ok(self.cut == now.cut && (self.cut.is_some() || self.files == now.files))
    }
    pub fn bytes(&self, name: &str) -> Option<&[u8]> {
        self.files.get(name).map(Vec::as_slice)
    }
    pub fn files(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.files
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
    }
    pub fn summary(&self) -> io::Result<Summary> {
        serde_json::from_slice(self.bytes(SUMMARY_FILE).ok_or(io::ErrorKind::NotFound)?)
            .map_err(invalid)
    }
    pub fn updates(&self) -> io::Result<Vec<SessionUpdate>> {
        decode_updates(self.bytes(UPDATES_FILE).unwrap_or_default())
    }
    pub fn chat_history(&self) -> io::Result<Vec<ConversationItem>> {
        decode_lines(self.bytes(CHAT_HISTORY_FILE).unwrap_or_default())
    }
}

pub(super) fn decode_updates(bytes: &[u8]) -> io::Result<Vec<SessionUpdate>> {
    std::str::from_utf8(bytes)
        .map_err(invalid)?
        .lines()
        .filter(|s| !s.trim().is_empty())
        .map(|line| SessionUpdateEnvelope::from_str(line).map_err(invalid))
        .collect()
}

pub(super) fn decode_lines<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> io::Result<Vec<T>> {
    bytes
        .split(|&b| b == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
        .map(|line| serde_json::from_slice(line).map_err(invalid))
        .collect()
}

#[cfg(test)]
#[test]
fn published_summary_retries_only_unstable_cuts() {
    let root = tempfile::tempdir().unwrap();
    for (error, expected) in [
        (io::ErrorKind::WouldBlock, 3),
        (io::ErrorKind::InvalidData, 1),
    ] {
        let mut calls = 0;
        let result = SessionTranscriptReader::summary_with_scan(root.path(), |_| {
            calls += 1;
            Err(error.into())
        });
        assert_eq!(calls, expected);
        assert_eq!(result.err().unwrap().kind(), error);
    }
    let mut calls = 0;
    assert_eq!(
        retry_cut(|| {
            calls += 1;
            if calls == 3 {
                Ok(42)
            } else {
                Err(io::ErrorKind::WouldBlock.into())
            }
        })
        .unwrap(),
        42
    );
}
