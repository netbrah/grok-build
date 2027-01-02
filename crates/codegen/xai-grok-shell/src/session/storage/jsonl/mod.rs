use super::{PersistedData, SessionUpdateEnvelope, StorageAdapter};
use crate::sampling::types::ChatRequestMessage;
use crate::sampling::{ContentPart, ConversationItem};
use crate::session::info::Info;
use crate::session::persistence::{CHAT_FORMAT_VERSION, Summary};
use crate::tools::todo::TodoState;
use agent_client_protocol as acp;
use async_trait::async_trait;
use fs2::FileExt;
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use xai_chat_state::StrictAppendAck;
use xai_grok_workspace::session::file_state::RewindPoint;
mod copy;
#[derive(Clone)]
enum SessionDirMode {
    FromRoot(PathBuf),
    Explicit(PathBuf),
}
#[derive(Clone, Copy)]
pub(crate) enum AppendDurability {
    Buffered,
    Durable,
}
/// JSONL storage under `{root}/sessions/{url_encoded_cwd}/{session_id}/`.
#[derive(Clone)]
pub struct JsonlStorageAdapter {
    dir_mode: SessionDirMode,
    #[cfg(test)]
    update_append_probe: Option<std::sync::Arc<AppendProbe>>,
    #[cfg(test)]
    session_sync_probe: Option<std::sync::Arc<SessionSyncProbe>>,
    #[cfg(test)]
    file_sync_probe: Option<std::sync::Arc<FileSyncProbe>>,
    #[cfg(test)]
    parent_sync_probe: Option<std::sync::Arc<ParentSyncProbe>>,
    #[cfg(test)]
    native_projection_probe:
        Option<std::sync::Arc<dyn Fn(&'static str) -> io::Result<()> + Send + Sync>>,
    #[cfg(test)]
    native_durability_log: Option<std::sync::Arc<NativeDurabilityLog>>,
    #[cfg(test)]
    native_form_latch_write_probe: Option<std::sync::Arc<LatchWriteProbe>>,
}
#[cfg(test)]
type LatchWriteProbe = dyn Fn() -> io::Result<()> + Send + Sync;
#[cfg(test)]
type NativeDurabilityLog = dyn Fn(&'static str, &Path) + Send + Sync;
#[cfg(test)]
type AppendProbe = dyn Fn(AppendDurability) -> io::Result<()> + Send + Sync;
#[cfg(test)]
type SessionSyncProbe = dyn Fn(super::SessionFileSet) -> io::Result<()> + Send + Sync;
#[cfg(test)]
type FileSyncProbe = dyn Fn() -> io::Result<()> + Send + Sync;
#[cfg(test)]
type ParentSyncProbe = dyn Fn() -> io::Result<()> + Send + Sync;
/// `Committed` means `write_all` succeeded: the record is in the file (at least the page cache) and a later fsync can still make it durable.
#[derive(Debug)]
enum AppendLineError {
    NotCommitted(io::Error),
    Committed(io::Error),
}
impl AppendLineError {
    fn into_io_error(self) -> io::Error {
        match self {
            Self::NotCommitted(error) | Self::Committed(error) => error,
        }
    }
    fn into_update_error(self) -> super::AppendUpdateError {
        match self {
            Self::NotCommitted(error) => super::AppendUpdateError::NotCommitted(error),
            Self::Committed(error) => super::AppendUpdateError::Committed(error),
        }
    }
}
impl std::fmt::Display for AppendLineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotCommitted(error) | Self::Committed(error) => error.fmt(formatter),
        }
    }
}
impl Default for JsonlStorageAdapter {
    fn default() -> Self {
        Self::new()
    }
}
impl JsonlStorageAdapter {
    fn replace_chat_history_for_strip_sync_with(
        &self,
        info: &Info,
        bytes: &[u8],
        count: usize,
        write_chat: impl FnOnce(&Path, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let chat = self.chat_file(info);
        let _locks = HistoryIoLocks::acquire(&chat, "ordinary", None)?;
        let original = match std::fs::read(&chat) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let backup = chat.with_extension("jsonl.pre-strip");
        if original.is_some() && !backup.exists() {
            let staging = chat.with_extension("jsonl.pre-strip.tmp");
            std::fs::copy(&chat, &staging)?;
            let file = OpenOptions::new().write(true).open(&staging)?;
            super::sync_file_durable(&file)?;
            std::fs::rename(&staging, &backup)?;
            super::sync_parent_dir_durable(&backup)?;
        }
        // The summary lock is last; rollback cannot discard another writer's fields.
        let summary_path = self.summary_file(info);
        let summary_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.summary_lock_file(info))?;
        summary_lock.lock_exclusive()?;
        let original_summary = std::fs::read(&summary_path)?;
        let mut summary: Summary = serde_json::from_slice(&original_summary)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        summary.apply_patch(
            &super::summary_write::SummaryPatch {
                chat_messages: Some(super::summary_write::CounterOp::Set(count)),
                chat_format_version: Some(CHAT_FORMAT_VERSION),
                ..Default::default()
            },
            chrono::Utc::now(),
        );
        let summary_bytes = serde_json::to_vec_pretty(&summary)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let result = super::write_bytes_atomic(&summary_path, &summary_bytes)
            .and_then(|()| write_chat(&chat, bytes));
        if let Err(error) = result {
            // A failed directory barrier can follow a successful rename.
            let restored = (|| -> io::Result<()> {
                match &original {
                    Some(original) => {
                        if std::fs::read(&chat).ok().as_deref() != Some(original.as_slice()) {
                            super::write_bytes_atomic(&chat, original)?;
                        }
                    }
                    None => match std::fs::remove_file(&chat) {
                        Ok(()) => super::sync_parent_dir_durable(&chat)?,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    },
                }
                if std::fs::read(&summary_path).ok().as_deref() != Some(original_summary.as_slice())
                {
                    super::write_bytes_atomic(&summary_path, &original_summary)?;
                }
                Ok(())
            })();
            return match restored {
                Ok(()) => Err(error),
                Err(restore_error) => Err(io::Error::other(format!(
                    "strip failed ({error}); rollback failed ({restore_error})"
                ))),
            };
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn with_native_projection_probe(
        mut self,
        probe: impl Fn(&'static str) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.native_projection_probe = Some(std::sync::Arc::new(probe));
        self
    }
    /// Records each completed barrier of a native dependency file: `file_synced` after its bytes
    /// and `parent_synced` after its directory entry. Crash tests replay this log to decide which
    /// files a power loss could have dropped.
    #[cfg(test)]
    pub(crate) fn with_native_durability_log(
        mut self,
        log: impl Fn(&'static str, &Path) + Send + Sync + 'static,
    ) -> Self {
        self.native_durability_log = Some(std::sync::Arc::new(log));
        self
    }
    /// Test double for a failing summary write: the probe runs before every native-form-latch patch, and an Err fails that write.
    #[cfg(test)]
    pub(crate) fn with_native_form_latch_write_probe(
        mut self,
        probe: impl Fn() -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.native_form_latch_write_probe = Some(std::sync::Arc::new(probe));
        self
    }
    pub fn new() -> Self {
        Self {
            dir_mode: SessionDirMode::FromRoot(crate::util::grok_home::grok_home()),
            #[cfg(test)]
            update_append_probe: None,
            #[cfg(test)]
            session_sync_probe: None,
            #[cfg(test)]
            file_sync_probe: None,
            #[cfg(test)]
            parent_sync_probe: None,
            #[cfg(test)]
            native_projection_probe: None,
            #[cfg(test)]
            native_durability_log: None,
            #[cfg(test)]
            native_form_latch_write_probe: None,
        }
    }
    pub fn with_root(root_dir: PathBuf) -> Self {
        Self {
            dir_mode: SessionDirMode::FromRoot(root_dir),
            #[cfg(test)]
            update_append_probe: None,
            #[cfg(test)]
            session_sync_probe: None,
            #[cfg(test)]
            file_sync_probe: None,
            #[cfg(test)]
            parent_sync_probe: None,
            #[cfg(test)]
            native_projection_probe: None,
            #[cfg(test)]
            native_durability_log: None,
            #[cfg(test)]
            native_form_latch_write_probe: None,
        }
    }
    /// Create an adapter that writes directly to `session_dir`, bypassing the `{root}/sessions/{cwd}/{id}/` path computation.
    /// Subagent child sessions use this (top-level dirs; only their metadata nests under the parent's session dir).
    pub fn with_explicit_session_dir(session_dir: PathBuf) -> Self {
        Self {
            dir_mode: SessionDirMode::Explicit(session_dir),
            #[cfg(test)]
            update_append_probe: None,
            #[cfg(test)]
            session_sync_probe: None,
            #[cfg(test)]
            file_sync_probe: None,
            #[cfg(test)]
            parent_sync_probe: None,
            #[cfg(test)]
            native_projection_probe: None,
            #[cfg(test)]
            native_durability_log: None,
            #[cfg(test)]
            native_form_latch_write_probe: None,
        }
    }
    #[cfg(test)]
    pub(crate) fn with_update_append_probe(
        session_dir: PathBuf,
        append_probe: impl Fn(AppendDurability) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            dir_mode: SessionDirMode::Explicit(session_dir),
            update_append_probe: Some(std::sync::Arc::new(append_probe)),
            session_sync_probe: None,
            file_sync_probe: None,
            parent_sync_probe: None,
            #[cfg(test)]
            native_projection_probe: None,
            #[cfg(test)]
            native_durability_log: None,
            #[cfg(test)]
            native_form_latch_write_probe: None,
        }
    }
    /// [`Self::with_update_append_probe`] plus a probe observing (and able to fail) every [`StorageAdapter::sync_session_files_selected`] barrier.
    /// That probe receives the file set the barrier flushes.
    #[cfg(test)]
    pub(crate) fn with_probes(
        session_dir: PathBuf,
        append_probe: impl Fn(AppendDurability) -> io::Result<()> + Send + Sync + 'static,
        session_sync_probe: impl Fn(super::SessionFileSet) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            dir_mode: SessionDirMode::Explicit(session_dir),
            update_append_probe: Some(std::sync::Arc::new(append_probe)),
            session_sync_probe: Some(std::sync::Arc::new(session_sync_probe)),
            file_sync_probe: None,
            parent_sync_probe: None,
            #[cfg(test)]
            native_projection_probe: None,
            #[cfg(test)]
            native_durability_log: None,
            #[cfg(test)]
            native_form_latch_write_probe: None,
        }
    }
    /// Fail (or observe) the per-append file barrier after `write_all`.
    #[cfg(test)]
    pub(crate) fn with_file_sync_probe(
        mut self,
        file_sync_probe: impl Fn() -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.file_sync_probe = Some(std::sync::Arc::new(file_sync_probe));
        self
    }
    /// Fail (or observe) the first-create `summary.json` parent-directory sync.
    #[cfg(test)]
    pub(crate) fn with_parent_sync_probe(
        mut self,
        parent_sync_probe: impl Fn() -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.parent_sync_probe = Some(std::sync::Arc::new(parent_sync_probe));
        self
    }
    /// Fork bootstrap uses this to load the copied parent conversation.
    pub fn load_chat_history_from_dir(
        &self,
        dir: &std::path::Path,
    ) -> std::io::Result<Vec<ConversationItem>> {
        let chat_file = dir.join(super::CHAT_HISTORY_FILE);
        self.read_chat_history_sync(chat_file, CHAT_FORMAT_VERSION)
    }
    /// Read a durable transcript snapshot while enforcing caller-owned input caps.
    pub(crate) fn load_chat_history_bounded_from_dir(
        &self,
        dir: &std::path::Path,
        max_bytes: usize,
        max_items: usize,
    ) -> std::io::Result<Vec<ConversationItem>> {
        let chat_file = dir.join(super::CHAT_HISTORY_FILE);
        self.read_chat_history_sync_bounded(chat_file, CHAT_FORMAT_VERSION, max_bytes, max_items)
    }
    /// Call when a session is opened: no file under it counts as synced by this process until this
    /// process syncs it again, because another writer may have changed it while it was closed.
    pub(crate) fn forget_native_durable_on_open(&self, info: &Info) {
        native_durable::forget_under(&self.session_dir(info));
    }

    /// Open-time durability gate. Forgets every flag under the session (rule 2), then re-earns
    /// them for the dependencies the visible authority names: each one is read back and compared,
    /// gets its file barrier, then each of their directories gets one barrier, and only then is
    /// each file flagged with the stamp of the fd that was synced. The open waits for this, so the
    /// first commit after a resume finds the retained dependencies durable and syncs only its new
    /// ones inside its acknowledgement window. The step stops at [`NATIVE_REOPEN_BUDGET`]; what it
    /// has not re-established by then stays unflagged and the commit syncs it as before. Any
    /// error leaves the files it had not finished unflagged.
    pub(crate) async fn reopen_native_durable(&self, info: &Info) {
        self.reopen_native_durable_with(info, NATIVE_REOPEN_BUDGET).await;
    }

    /// `budget` is a hard bound on how long the open waits: the wait itself is cut at the
    /// deadline, so a read or fsync stuck on a stalled disk cannot hold the open. A blocking call
    /// cannot be cancelled, so the task is detached and left to finish that one call; it checks
    /// the same deadline before every further read, barrier and flag and so does nothing else.
    /// It cannot race the first commit either: it holds the native disk locks until it returns,
    /// so the commit waits for them (or is refused `native_lock_busy` and fails closed), and by
    /// then the task has flagged nothing and has stopped.
    async fn reopen_native_durable_with(&self, info: &Info, budget: std::time::Duration) {
        self.forget_native_durable_on_open(info);
        let deadline = std::time::Instant::now() + budget;
        let adapter = self.clone();
        let info = info.clone();
        let task = tokio::task::spawn_blocking(move || adapter.s3_reestablish_until(&info, deadline));
        let _ = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), task).await;
    }
    fn session_dir(&self, info: &Info) -> PathBuf {
        match &self.dir_mode {
            SessionDirMode::FromRoot(root) => {
                crate::util::grok_home::sessions_cwd_dir_in(root, &info.cwd)
                    .join(info.id.to_string())
            }
            SessionDirMode::Explicit(dir) => dir.clone(),
        }
    }
    /// Create `info`'s session dir owner-only and durable.
    /// `FromRoot` also makes the `<encoded-cwd>` dir and the sessions root owner-only; `Explicit` parents are caller-owned.
    fn create_session_dir_owner_only(&self, info: &Info) -> io::Result<PathBuf> {
        let dir = self.session_dir(info);
        super::create_dir_all_durable(&dir, |dir| match &self.dir_mode {
            SessionDirMode::FromRoot(root) => {
                if let Ok(cwd_dir) =
                    crate::util::grok_home::ensure_sessions_cwd_dir_in(root, &info.cwd)
                {
                    super::sync_cwd_marker_if_present(&cwd_dir)?;
                }
                crate::util::grok_home::create_dir_all_owner_only(dir)
            }
            SessionDirMode::Explicit(_) => crate::util::grok_home::create_dir_all_owner_only(dir),
        })?;
        Ok(dir)
    }
    pub(super) fn updates_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::UPDATES_FILE)
    }
    /// Refuse (an `InvalidData` error) when the session has native history authority: a plain
    /// rewrite of its chat file would leave the native files describing the old history.
    pub(crate) fn refuse_plain_rewrite_under_native_authority(&self, info: &Info) -> io::Result<()> {
        guard_non_native_history_target(&self.chat_file(info)).map(drop)
    }

    fn chat_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::CHAT_HISTORY_FILE)
    }
    fn ensure_chat_history(&self, info: &Info, chat_format_version: u8) -> io::Result<()> {
        if chat_format_version != crate::session::persistence::CHAT_FORMAT_VERSION {
            return Ok(());
        }
        let chat_file = self.chat_file(info);
        if std::fs::metadata(&chat_file).map(|m| m.len()).unwrap_or(0) == 0 {
            let native = self.session_dir(info).join("native_history");
            let compound = crate::session::workflow::store::read_bounded_nofollow(
                &native.join("authority.json"),
                xai_grok_sampling_types::conversation::native_search_history::NATIVE_CONTROL_BYTES,
            )
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|head| head.get("record_kind").is_some());
            if compound {
                let _locks = HistoryIoLocks::acquire(
                    &chat_file,
                    "read",
                    Some(std::time::Instant::now() + std::time::Duration::from_millis(1000)),
                )?;
                if std::fs::metadata(&chat_file).is_ok_and(|metadata| metadata.is_file()) {
                    return Ok(());
                }
            }
            if !matches!(Self::native_generation_sync(&native), Ok(None)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "required native history cannot be rebuilt from ACP updates",
                ));
            }
            super::chat_rebuild::rebuild_chat_history(&self.session_dir(info))?;
        }
        Ok(())
    }
    fn summary_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::SUMMARY_FILE)
    }
    fn summary_lock_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info)
            .join(format!("{}.lock", super::SUMMARY_FILE))
    }
    fn plan_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::PLAN_FILE)
    }
    fn plan_mode_state_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::PLAN_MODE_FILE)
    }
    fn signals_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::SIGNALS_FILE)
    }
    fn usage_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::USAGE_FILE)
    }
    fn announcement_state_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::ANNOUNCEMENT_STATE_FILE)
    }
    fn goal_mode_state_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::GOAL_STATE_FILE)
    }
    fn workflows_dir(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join("workflows")
    }
    fn workflow_run_dir(&self, info: &Info, run_id: &str) -> io::Result<PathBuf> {
        crate::session::workflow::store::validate_run_id(run_id)?;
        Ok(self.workflows_dir(info).join(run_id))
    }
    fn workflow_run_state_file(&self, info: &Info, run_id: &str) -> io::Result<PathBuf> {
        Ok(self.workflow_run_dir(info, run_id)?.join("state.json"))
    }
    fn rewind_points_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join("rewind_points.jsonl")
    }
    fn feedback_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join("feedback.jsonl")
    }
    fn btw_history_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join("btw_history.jsonl")
    }
    /// Both `list_sessions` (full scan) and `list_sessions_recent` (mtime-based tail) share this.
    fn scan_session_dirs(&self, cwd: Option<&str>) -> io::Result<Vec<PathBuf>> {
        let root_dir = match &self.dir_mode {
            SessionDirMode::FromRoot(root) => root,
            SessionDirMode::Explicit(_) => return Ok(Vec::new()),
        };
        crate::session::storage::relocation::RelocationView::load(root_dir)
            .and_then(|view| view.session_dirs(cwd))
            .map_err(io::Error::other)
    }
    fn list_sessions_sync(&self, cwd: Option<&str>) -> io::Result<Vec<Summary>> {
        let session_dirs = self.scan_session_dirs(cwd)?;
        let mut summaries = Vec::new();
        for session_dir in session_dirs {
            let summary_path = session_dir.join(super::SUMMARY_FILE);
            match std::fs::read(&summary_path) {
                Ok(bytes) => {
                    if let Ok(mut summary) = serde_json::from_slice::<Summary>(&bytes)
                        && !summary.is_hidden()
                    {
                        super::summary_write::repair_untagged_worktree_summary(
                            &mut summary,
                            &summary_path,
                            &session_dir.join(format!("{}.lock", super::SUMMARY_FILE)),
                        );
                        summaries.push(summary);
                    }
                }
                Err(_) => continue,
            }
        }
        summaries.sort_by_cached_key(|s| {
            (
                std::cmp::Reverse(s.last_active_at.unwrap_or(s.updated_at)),
                s.info.id.0.to_string(),
            )
        });
        Ok(summaries)
    }
    /// Extra `summary.json` reads allowed past `limit` while skipping hidden/headless rows.
    /// The slack lets a mixed store still fill a page without scanning a headless-dominated tree.
    const RECENT_LIST_READ_SLACK: usize = 8;
    /// Instead of reading every `summary.json` (expensive at scale, ~12K files), this stats each file to get its mtime.
    /// On a machine with ~12K sessions this reduces cold-boot `workspace_list` from ~3s to ~200ms.
    /// Final order among candidates uses `last_active_at` else `updated_at`.
    pub async fn list_sessions_recent(&self, limit: usize) -> io::Result<Vec<Summary>> {
        let adapter = self.clone();
        tokio::task::spawn_blocking(move || adapter.list_sessions_recent_sync(limit))
            .await
            .map_err(io::Error::other)?
    }
    fn list_sessions_recent_sync(&self, limit: usize) -> io::Result<Vec<Summary>> {
        let session_dirs = self.scan_session_dirs(None)?;
        let mut candidates: Vec<(PathBuf, std::time::SystemTime)> =
            Vec::with_capacity(session_dirs.len());
        for session_dir in session_dirs {
            let summary_path = session_dir.join(super::SUMMARY_FILE);
            if let Ok(meta) = std::fs::metadata(&summary_path)
                && let Ok(mtime) = meta.modified()
            {
                candidates.push((summary_path, mtime));
            }
        }
        candidates.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        let max_reads = limit
            .saturating_mul(Self::RECENT_LIST_READ_SLACK)
            .max(limit);
        let mut summaries = Vec::with_capacity(limit.min(candidates.len()));
        for (reads, (summary_path, _)) in candidates.into_iter().enumerate() {
            if summaries.len() == limit || reads >= max_reads {
                break;
            }
            match std::fs::read(&summary_path) {
                Ok(bytes) => {
                    if let Ok(mut summary) = serde_json::from_slice::<Summary>(&bytes)
                        && !summary.is_hidden()
                        && !summary.is_headless()
                    {
                        let lock_path =
                            summary_path.with_file_name(format!("{}.lock", super::SUMMARY_FILE));
                        super::summary_write::repair_untagged_worktree_summary(
                            &mut summary,
                            &summary_path,
                            &lock_path,
                        );
                        if !summary.is_unused_optimistic_husk() {
                            summaries.push(summary);
                        }
                    }
                }
                Err(_) => continue,
            }
        }
        summaries.sort_by_cached_key(|s| {
            (
                std::cmp::Reverse(s.last_active_at.unwrap_or(s.updated_at)),
                s.info.id.0.to_string(),
            )
        });
        Ok(summaries)
    }
    async fn append_jsonl<T: serde::Serialize>(&self, path: PathBuf, data: &T) -> io::Result<()> {
        self.append_jsonl_with_durability(path, data, AppendDurability::Buffered)
            .await
    }
    async fn append_jsonl_with_durability<T: serde::Serialize>(
        &self,
        path: PathBuf,
        data: &T,
        durability: AppendDurability,
    ) -> io::Result<()> {
        let mut line =
            serde_json::to_vec(data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        line.push(b'\n');
        Self::append_jsonl_line_blocking(path, line, durability).await
    }
    async fn append_jsonl_line_blocking(
        path: PathBuf,
        line: Vec<u8>,
        durability: AppendDurability,
    ) -> io::Result<()> {
        tokio::task::spawn_blocking(move || Self::append_jsonl_line_sync(&path, line, durability))
            .await
            .map_err(io::Error::other)?
    }
    async fn sync_file_path_durable(path: PathBuf) -> io::Result<()> {
        tokio::task::spawn_blocking(move || {
            let file = OpenOptions::new().write(true).open(&path)?;
            Self::sync_file_durable(&file)
        })
        .await
        .map_err(io::Error::other)?
    }
    /// Append one JSONL record, healing a torn tail before writing.
    /// Appends are not crash-atomic: a process kill / `ENOSPC` mid-`write_all` leaves the file ending in a *partial* record with no trailing newline.
    /// Before writing, check the last byte: if it isn't `\n`, prepend one so the torn record is terminated as its own (single) corrupt line.
    fn append_jsonl_line_sync(
        path: &Path,
        line: Vec<u8>,
        durability: AppendDurability,
    ) -> io::Result<()> {
        Self::append_jsonl_line_sync_with(path, line, durability, Self::sync_file_durable, || {
            Self::sync_parent_directory(path)
        })
        .map_err(AppendLineError::into_io_error)
    }
    fn append_jsonl_line_sync_with(
        path: &Path,
        mut line: Vec<u8>,
        durability: AppendDurability,
        mut sync_file: impl FnMut(&std::fs::File) -> io::Result<()>,
        mut sync_parent: impl FnMut() -> io::Result<()>,
    ) -> Result<(), AppendLineError> {
        debug_assert!(line.ends_with(b"\n"), "JSONL record must end with \\n");
        let lock = Self::lock_append(path).map_err(AppendLineError::NotCommitted)?;
        let result = (|| {
            let mut file = OpenOptions::new()
                .read(true)
                .create(true)
                .append(true)
                .open(path)
                .map_err(AppendLineError::NotCommitted)?;
            let len = file
                .metadata()
                .map_err(AppendLineError::NotCommitted)?
                .len();
            if len > 0 {
                file.seek(io::SeekFrom::Start(len - 1))
                    .map_err(AppendLineError::NotCommitted)?;
                let mut last = [0u8; 1];
                file.read_exact(&mut last)
                    .map_err(AppendLineError::NotCommitted)?;
                if last[0] != b'\n' {
                    tracing::warn!(
                        path = %path.display(),
                        "jsonl file has a torn trailing line (previous append crashed mid-write?); terminating it before appending"
                    );
                    line.insert(0, b'\n');
                }
            }
            file.write_all(&line)
                .map_err(AppendLineError::NotCommitted)?;
            file.flush().map_err(AppendLineError::Committed)?;
            if matches!(durability, AppendDurability::Durable) {
                sync_file(&file).map_err(AppendLineError::Committed)?;
                drop(file);
                sync_parent().map_err(AppendLineError::Committed)?;
            } else {
                drop(file);
            }
            Ok(())
        })();
        let _ = lock.unlock();
        result
    }
    async fn append_cwd_switch_with_bookkeeping(
        &self,
        info: &Info,
        message: &ConversationItem,
    ) -> Result<StrictAppendAck, super::AppendCwdSwitchError> {
        let path = self.chat_file(info);
        let mut line = serde_json::to_vec(message).map_err(|error| {
            super::AppendCwdSwitchError::NotCommitted(io::Error::new(
                io::ErrorKind::InvalidData,
                error,
            ))
        })?;
        line.push(b'\n');
        let generation = message
            .working_directory_switch_generation()
            .filter(|generation| *generation > 0)
            .ok_or_else(|| {
                super::AppendCwdSwitchError::NotCommitted(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "working-directory switch item must carry a nonzero generation",
                ))
            })?;
        let disposition = tokio::task::spawn_blocking(move || {
            Self::append_cwd_switch_line_sync_with(
                &path,
                line,
                generation,
                Self::sync_file_durable,
                || Self::sync_parent_directory(&path),
            )
        })
        .await
        .map_err(|error| super::AppendCwdSwitchError::NotCommitted(io::Error::other(error)))??;
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                record_activity: matches!(&disposition, StrictAppendAck::Appended),
                chat_messages: matches!(&disposition, StrictAppendAck::Appended)
                    .then_some(super::summary_write::CounterOp::Increment(1)),
                chat_format_version: Some(CHAT_FORMAT_VERSION),
                cwd_switch_bookkeeping_generation: Some(generation),
                ..Default::default()
            },
        )
        .await
        .map_err(|source| super::AppendCwdSwitchError::Committed {
            acknowledgement: disposition.clone(),
            source,
        })?;
        Self::sync_file_path_durable(self.summary_file(info))
            .await
            .map_err(|source| super::AppendCwdSwitchError::Committed {
                acknowledgement: disposition.clone(),
                source,
            })?;
        Ok(disposition)
    }
    fn find_cwd_switch_generation(
        path: &Path,
        generation: u64,
    ) -> io::Result<Option<ConversationItem>> {
        let contents = match std::fs::read(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(contents.split(|byte| *byte == b'\n').find_map(|line| {
            let item = serde_json::from_slice::<ConversationItem>(line).ok()?;
            (item.working_directory_switch_generation() == Some(generation)).then_some(item)
        }))
    }
    pub(crate) fn append_cwd_switch_line_sync_with(
        path: &Path,
        mut line: Vec<u8>,
        generation: u64,
        mut sync_file: impl FnMut(&std::fs::File) -> io::Result<()>,
        mut sync_parent: impl FnMut() -> io::Result<()>,
    ) -> Result<StrictAppendAck, super::AppendCwdSwitchError> {
        let lock = Self::lock_append(path).map_err(super::AppendCwdSwitchError::NotCommitted)?;
        let result = (|| {
            if let Some(authoritative) = Self::find_cwd_switch_generation(path, generation)
                .map_err(super::AppendCwdSwitchError::NotCommitted)?
            {
                return Ok(StrictAppendAck::AlreadyPresent(authoritative));
            }
            let mut file = OpenOptions::new()
                .read(true)
                .create(true)
                .append(true)
                .open(path)
                .map_err(super::AppendCwdSwitchError::NotCommitted)?;
            let len = file
                .metadata()
                .map_err(super::AppendCwdSwitchError::NotCommitted)?
                .len();
            if len > 0 {
                file.seek(io::SeekFrom::Start(len - 1))
                    .map_err(super::AppendCwdSwitchError::NotCommitted)?;
                let mut last = [0u8; 1];
                file.read_exact(&mut last)
                    .map_err(super::AppendCwdSwitchError::NotCommitted)?;
                if last[0] != b'\n' {
                    line.insert(0, b'\n');
                }
            }
            file.write_all(&line)
                .map_err(super::AppendCwdSwitchError::NotCommitted)?;
            file.flush()
                .map_err(|source| super::AppendCwdSwitchError::Committed {
                    acknowledgement: StrictAppendAck::Appended,
                    source,
                })?;
            sync_file(&file).map_err(|source| super::AppendCwdSwitchError::Committed {
                acknowledgement: StrictAppendAck::Appended,
                source,
            })?;
            drop(file);
            sync_parent().map_err(|source| super::AppendCwdSwitchError::Committed {
                acknowledgement: StrictAppendAck::Appended,
                source,
            })?;
            Ok(StrictAppendAck::Appended)
        })();
        let _ = lock.unlock();
        result
    }
    /// Lock tail healing, append, and barriers through `<target>.jsonl.lock`.
    /// Full-file [`Self::write_jsonl`] atomic-rename rewrites bypass this append-only lock.
    fn lock_append(path: &Path) -> io::Result<HistoryIoLocks> {
        HistoryIoLocks::acquire(path, "ordinary", None)
    }
    fn sync_file_durable(file: &std::fs::File) -> io::Result<()> {
        super::sync_file_durable(file)
    }
    fn sync_parent_directory(path: &Path) -> io::Result<()> {
        super::sync_parent_dir_durable(path)
    }
    /// Write a full JSONL file (rewriting all items), crash-atomically: serialize to a temp file then rename over the target.
    /// A crash / `ENOSPC` mid-write therefore can't truncate the existing file (e.g. lose `rewind_points.jsonl` history).
    async fn write_jsonl<T: serde::Serialize>(&self, path: PathBuf, items: &[T]) -> io::Result<()> {
        if path.file_name().and_then(|name| name.to_str()) != Some("chat_history.jsonl") {
            return super::write_jsonl_atomic_async(&path, items).await;
        }
        let mut bytes = Vec::new();
        for item in items {
            serde_json::to_writer(&mut bytes, item).map_err(io::Error::other)?;
            bytes.push(b'\n');
        }
        tokio::task::spawn_blocking(move || {
            let _locks = HistoryIoLocks::acquire(&path, "ordinary", None)?;
            super::write_bytes_atomic(&path, &bytes)
        })
        .await
        .map_err(io::Error::other)?
    }
    fn read_jsonl<T: serde::de::DeserializeOwned>(&self, path: PathBuf) -> io::Result<Vec<T>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let mut file = OpenOptions::new().read(true).open(&path)?;
        let mut contents = String::new();
        file.read_to_string(&mut contents)?;
        let mut items = Vec::new();
        for line in contents.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let item: T = serde_json::from_str(line)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            items.push(item);
        }
        Ok(items)
    }
    /// Append a session update to the updates.jsonl file, wrapping it in an envelope with timestamp.
    pub(super) async fn append_update_to_file(
        &self,
        path: PathBuf,
        update: &super::SessionUpdate,
        durability: AppendDurability,
    ) -> Result<(), super::AppendUpdateError> {
        #[cfg(test)]
        if let Some(append_probe) = &self.update_append_probe {
            append_probe(durability).map_err(super::AppendUpdateError::NotCommitted)?;
        }
        let envelope = SessionUpdateEnvelope::from_update(update).map_err(|e| {
            super::AppendUpdateError::NotCommitted(io::Error::new(io::ErrorKind::InvalidData, e))
        })?;
        let mut line = serde_json::to_vec(&envelope).map_err(|e| {
            super::AppendUpdateError::NotCommitted(io::Error::new(io::ErrorKind::InvalidData, e))
        })?;
        line.push(b'\n');
        #[cfg(test)]
        let file_sync_probe = self.file_sync_probe.clone();
        tokio::task::spawn_blocking(move || {
            Self::append_jsonl_line_sync_with(
                &path,
                line,
                durability,
                |file| {
                    #[cfg(test)]
                    if let Some(probe) = &file_sync_probe {
                        probe()?;
                    }
                    Self::sync_file_durable(file)
                },
                || Self::sync_parent_directory(&path),
            )
            .map_err(AppendLineError::into_update_error)
        })
        .await
        .map_err(|error| super::AppendUpdateError::NotCommitted(io::Error::other(error)))?
    }
    async fn append_update_with_bookkeeping(
        &self,
        info: &Info,
        update: &super::SessionUpdate,
        durability: AppendDurability,
    ) -> Result<(), super::AppendUpdateError> {
        self.append_update_to_file(self.updates_file(info), update, durability)
            .await?;
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                record_activity: true,
                messages: Some(super::summary_write::CounterOp::Increment(1)),
                ..Default::default()
            },
        )
        .await
        .map_err(super::AppendUpdateError::Committed)
    }
    /// The borrowing envelope and `&RawValue` avoid an intermediate `Value` allocation.
    /// Corruption-tolerant like [`Self::read_chat_history_sync`]: a torn line (crashed or racing append) is skipped with a warning.
    /// Updates are display/replay data appended non-atomically, so skipping beats failing the session load.
    fn read_updates_jsonl(&self, path: PathBuf) -> io::Result<Vec<super::SessionUpdate>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let contents = std::fs::read(&path)?;
        let mut skipped_lines: usize = 0;
        let mut updates = Vec::new();
        for line in contents.split(|b| *b == b'\n') {
            let line = line.trim_ascii();
            if line.is_empty() {
                continue;
            }
            let parsed = std::str::from_utf8(line)
                .map_err(|e| e.to_string())
                .and_then(|s| SessionUpdateEnvelope::from_str(s).map_err(|e| e.to_string()));
            match parsed {
                Ok(update) => updates.push(update),
                Err(error) => {
                    skipped_lines += 1;
                    if skipped_lines == 1 {
                        tracing::warn!(
                            error = %error,
                            path = %path.display(),
                            "skipping unparseable updates.jsonl line (torn append?)"
                        );
                    }
                }
            }
        }
        if skipped_lines > 0 {
            tracing::warn!(
                skipped = skipped_lines,
                loaded = updates.len(),
                path = %path.display(),
                "skipped unparseable session update lines"
            );
        }
        Ok(updates)
    }
    /// A first `summary.json` create that renamed then failed its parent-dir sync leaves the file in place.
    /// Retrying `init_session` would otherwise load it as an existing session and never re-run that sync.
    /// Occupied dirs (chat/updates) already paid later parent syncs; skip them so a normal resume does not fsync (network home / macOS F_FULLFSYNC).
    fn sync_parent_if_first_create_summary(
        &self,
        info: &Info,
        summary_path: &Path,
    ) -> io::Result<()> {
        let lock_name = format!("{}.lock", super::SUMMARY_FILE);
        let only_first_create = std::fs::read_dir(self.session_dir(info))
            .map(|entries| {
                entries.flatten().all(|entry| {
                    matches!(
                        entry.file_name().to_str(),
                        Some(name) if name == super::SUMMARY_FILE || name == lock_name
                    )
                })
            })
            .unwrap_or(false);
        if !only_first_create {
            return Ok(());
        }
        #[cfg(test)]
        if let Some(probe) = &self.parent_sync_probe {
            probe()?;
        }
        super::sync_parent_dir_durable(summary_path)
    }
    /// A plain `std::fs::write` truncates before writing, so a concurrent reader may see an empty file.
    /// Writing a temp file then renaming avoids this.
    /// Crate-visible so `new_with_explicit_dir` can stamp session kind before identity.
    pub(crate) fn write_summary_sync(&self, info: &Info, summary: &Summary) -> io::Result<()> {
        let summary_path = self.summary_file(info);
        let bytes = serde_json::to_vec_pretty(summary)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic(&summary_path, &bytes)
    }
    fn read_summary_sync(&self, info: &Info) -> io::Result<Summary> {
        let path = self.summary_file(info);
        let bytes = std::fs::read(&path)?;
        if bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("summary.json is empty (0 bytes): {}", path.display()),
            ));
        }
        serde_json::from_slice::<Summary>(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
    fn read_optional_json_sync<T: serde::de::DeserializeOwned>(
        &self,
        path: &Path,
    ) -> io::Result<Option<T>> {
        if !path.exists() {
            return Ok(None);
        }
        match std::fs::read_to_string(path) {
            Ok(s) if s.trim().is_empty() => Ok(None),
            Ok(s) => match serde_json::from_str::<T>(&s) {
                Ok(v) => Ok(Some(v)),
                Err(e) => {
                    tracing::warn!(?e, "failed parsing json; returning None");
                    Ok(None)
                }
            },
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(?e, "failed reading json; returning None");
                }
                Ok(None)
            }
        }
    }
    fn load_workflow_runs_sync(
        &self,
        info: &Info,
    ) -> io::Result<Vec<crate::session::workflow::store::RestoredWorkflowRun>> {
        use crate::session::workflow::store::{
            MAX_RESTORED_WORKFLOW_RUNS, MAX_WORKFLOW_ARGS_BYTES, MAX_WORKFLOW_MANIFEST_BYTES,
            read_bounded_nofollow,
        };
        let workflows_dir = self.workflows_dir(info);
        match std::fs::symlink_metadata(&workflows_dir) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Ok(Vec::new());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(error) => return Err(error),
        };
        let mut entries: Vec<_> = std::fs::read_dir(&workflows_dir)?
            .filter_map(Result::ok)
            .take(MAX_RESTORED_WORKFLOW_RUNS.saturating_add(1))
            .collect();
        let entries_truncated = entries.len() > MAX_RESTORED_WORKFLOW_RUNS;
        entries.sort_by_key(|entry| entry.file_name());
        entries.truncate(MAX_RESTORED_WORKFLOW_RUNS);
        if entries_truncated {
            tracing::warn!(
                path = %workflows_dir.display(),
                limit = MAX_RESTORED_WORKFLOW_RUNS,
                "workflow restore run-count cap reached; ignoring remaining entries"
            );
        }
        let mut restored = Vec::new();
        for entry in entries {
            let run_dir = entry.path();
            let Ok(run_meta) = std::fs::symlink_metadata(&run_dir) else {
                continue;
            };
            if run_meta.file_type().is_symlink() || !run_meta.is_dir() {
                continue;
            }
            if std::fs::symlink_metadata(run_dir.join("cleared"))
                .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
            {
                continue;
            }
            let manifest_path = run_dir.join("state.json");
            let manifest = match read_bounded_nofollow(&manifest_path, MAX_WORKFLOW_MANIFEST_BYTES)
                .and_then(|bytes| {
                    serde_json::from_slice::<crate::session::workflow::store::WorkflowRunManifest>(
                        &bytes,
                    )
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
                }) {
                Ok(manifest) => manifest,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(path = %manifest_path.display(), %error, "skipping invalid workflow manifest");
                    continue;
                }
            };
            if !matches!(
                manifest.version,
                1..=crate::session::workflow::store::WORKFLOW_RUN_MANIFEST_VERSION
            ) || crate::session::workflow::store::validate_run_id(&manifest.state.run_id)
                .is_err()
                || run_dir.file_name().and_then(|name| name.to_str())
                    != Some(manifest.state.run_id.as_str())
            {
                tracing::warn!(path = %manifest_path.display(), "skipping unsupported or mismatched workflow manifest");
                continue;
            }
            let script_path = crate::session::workflow::store::script_revision_path(
                &run_dir,
                manifest.script_revision,
            );
            let script = match read_bounded_nofollow(
                &script_path,
                crate::session::workflow::registry::MAX_WORKFLOW_SOURCE_BYTES,
            )
            .and_then(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
            }) {
                Ok(script) => script,
                Err(error) => {
                    tracing::warn!(path = %script_path.display(), %error, "skipping workflow with missing immutable script");
                    continue;
                }
            };
            let args_path = run_dir.join("args.json");
            let args = match read_bounded_nofollow(&args_path, MAX_WORKFLOW_ARGS_BYTES).and_then(
                |bytes| {
                    serde_json::from_slice(&bytes)
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
                },
            ) {
                Ok(args) => args,
                Err(error) => {
                    tracing::warn!(path = %args_path.display(), %error, "skipping workflow with missing immutable args");
                    continue;
                }
            };
            let effort_path = run_dir.join("effort");
            let effort = match read_bounded_nofollow(
                &effort_path,
                crate::session::workflow::store::MAX_WORKFLOW_EFFORT_BYTES,
            ) {
                Ok(bytes) => {
                    match String::from_utf8(bytes)
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
                        .and_then(|effort| {
                            let parsed = effort
                                .parse::<xai_grok_sampling_types::ReasoningEffort>()
                                .map_err(|error| {
                                    io::Error::new(io::ErrorKind::InvalidData, error)
                                })?;
                            if effort != parsed.as_ref() {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "workflow effort is not canonical",
                                ));
                            }
                            Ok(parsed)
                        }) {
                        Ok(effort) => Some(effort),
                        Err(error) => {
                            tracing::warn!(path = %effort_path.display(), %error, "skipping workflow with invalid immutable effort");
                            continue;
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => {
                    tracing::warn!(path = %effort_path.display(), %error, "skipping workflow with invalid immutable effort");
                    continue;
                }
            };
            restored.push(crate::session::workflow::store::RestoredWorkflowRun {
                manifest,
                script,
                args,
                effort,
            });
        }
        Ok(restored)
    }
    /// Load `chat_history.jsonl` across legacy and current item formats; skip unparseable lines instead of failing the whole session.
    /// Appends are not crash-atomic, so one torn or raced line must not brick the load; the raw file is quarantined once as `chat_history.jsonl.corrupt`.
    /// Legacy inline `reasoning` / `raw_output` is upgraded in memory to sibling items before the assistant; disk is not rewritten, and a skipped corrupt line emits no siblings.
    fn read_chat_history_sync(
        &self,
        path: PathBuf,
        chat_format_version: u8,
    ) -> io::Result<Vec<ConversationItem>> {
        self.read_chat_history_sync_bounded(path, chat_format_version, usize::MAX, usize::MAX)
    }
    fn read_chat_history_sync_bounded(
        &self,
        path: PathBuf,
        chat_format_version: u8,
        max_bytes: usize,
        max_items: usize,
    ) -> io::Result<Vec<ConversationItem>> {
        self.read_chat_history_sync_pinned(path, chat_format_version, max_bytes, max_items)
            .map(|(items, _)| items)
    }
    /// The load, plus the pin of the raw bytes it read under its lock (kp-wedge item 1, c_raw).
    /// No pin when a lossy load's quarantine copy could not be made durable: a rewrite over
    /// such a load must not run.
    fn read_chat_history_sync_pinned(
        &self,
        path: PathBuf,
        chat_format_version: u8,
        max_bytes: usize,
        max_items: usize,
    ) -> io::Result<(Vec<ConversationItem>, Option<xai_chat_state::persistence::native::LoadedHistoryPin>)> {
        let _locks = HistoryIoLocks::acquire(
            &path,
            "read",
            Some(std::time::Instant::now() + std::time::Duration::from_millis(1000)),
        )?;
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "required native generation is unavailable",
            )
        };
        let native = path
            .parent()
            .map(|parent| Self::native_generation_sync(&parent.join("native_history")))
            .transpose()
            .map_err(|_| invalid())?
            .flatten();
        if !path.exists() {
            return if native.is_some() {
                Err(invalid())
            } else {
                Ok((Vec::new(), None))
            };
        }
        // merge: size and symlink caps around the extracted parser
        let metadata = std::fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_file()
            || metadata.len() > u64::try_from(max_bytes).unwrap_or(u64::MAX)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("chat history is not a regular file within the {max_bytes}-byte limit"),
            ));
        }
        let read_limit = u64::try_from(max_bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let mut contents = Vec::with_capacity(metadata.len() as usize);
        std::fs::File::open(&path)?
            .take(read_limit)
            .read_to_end(&mut contents)?;
        if contents.len() > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("chat history exceeds the {max_bytes}-byte read limit"),
            ));
        }
        let load = parse_chat_history_lines(&contents, chat_format_version);
        if let Some((_, checkpoint)) = native
            && let Err(reason) = checkpoint.matches_history(&load.items)
        {
            if reason != xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::StaleHistory {
                return Err(invalid());
            }
            // Ordinary rewrites do not update the separate native checkpoint.
            // The native reader still rejects these stale coordinates.
            tracing::debug!(
                "native history coordinates unavailable after ordinary history rewrite"
            );
        }
        if load.items.len() > max_items {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("chat history exceeds the {max_items}-item limit"),
            ));
        }
        let ChatHistoryLoad {
            items,
            upgraded_reasoning_count,
            upgraded_btc_count,
            skipped_lines,
            dropped_discovery_lines,
            stripped,
            first_skipped,
        } = load;
        let mut quarantine_durable = true;
        if first_skipped.is_some() || stripped > 0 {
            // kp-wedge item 1 (c_raw): a rewrite may later replace these bytes, so the copy of
            // exactly these bytes must be durable first (file and directory synced).
            if let Err(e) = durable_quarantine(&path, &contents) {
                quarantine_durable = false;
                tracing::warn!(
                    error = %e,
                    path = %path.display(),
                    "failed to write a durable chat history quarantine copy; rewrites stay refused"
                );
            }
        }
        if let Some((first_line, first_error)) = first_skipped {
            tracing::warn!(
                skipped = skipped_lines,
                dropped_discovery_lines,
                loaded = items.len(),
                first_line,
                first_error = %first_error,
                path = %path.display(),
                "skipped unparseable chat history lines (torn or interleaved \
                 append — crashed mid-write or concurrent writer?); loading \
                 the session without them, original preserved as *.corrupt"
            );
        }
        if stripped > 0 {
            tracing::warn!(
                count = stripped,
                path = %path.display(),
                "stripped invalid images from loaded chat history, original \
                 preserved as *.corrupt"
            );
        }
        if upgraded_reasoning_count > 0 || upgraded_btc_count > 0 {
            tracing::info!(
                upgraded_reasoning = upgraded_reasoning_count,
                upgraded_backend_tool_calls = upgraded_btc_count,
                "reconstructed legacy reasoning siblings from pre-sibling-split session"
            );
        }
        let pin = quarantine_durable
            .then(|| xai_chat_state::persistence::native::LoadedHistoryPin::new(&contents, &items))
            .flatten();
        Ok((items, pin))
    }
    /// Apply a typed [`SummaryPatch`](super::summary_write::SummaryPatch) to this session's `summary.json` under an exclusive sidecar lock.
    /// The read-modify-write thus serializes against every other writer (including a second persistence actor on reconnect, or another process).
    /// This is the only path live sessions use to mutate the summary.
    pub(crate) async fn apply_summary_patch(
        &self,
        info: &Info,
        patch: super::summary_write::SummaryPatch,
    ) -> io::Result<()> {
        self.apply_summary_patch_reporting(info, patch).await?;
        Ok(())
    }
    pub(crate) async fn stamp_session_identity_if_absent(
        &self,
        info: &Info,
        required_agent_id: Option<String>,
        mint: impl FnOnce(Option<&str>) -> crate::session::persistence::SessionIdentity + Send + 'static,
    ) -> io::Result<crate::session::persistence::SessionIdentity> {
        let summary_path = self.summary_file(info);
        let lock_path = self.summary_lock_file(info);
        tokio::task::spawn_blocking(move || {
            super::summary_write::stamp_session_identity_if_absent(
                &summary_path,
                &lock_path,
                required_agent_id.as_deref(),
                mint,
            )
        })
        .await
        .map_err(io::Error::other)?
    }
    /// Like [`Self::apply_summary_patch`], but returns whether a `generated_title_if_absent` was applied or a manual pin was cleared.
    /// (`reset_title_to_auto` clears the pin; see [`Summary::apply_patch`].)
    async fn apply_summary_patch_reporting(
        &self,
        info: &Info,
        patch: super::summary_write::SummaryPatch,
    ) -> io::Result<bool> {
        let summary_path = self.summary_file(info);
        let lock_path = self.summary_lock_file(info);
        tokio::task::spawn_blocking(move || {
            super::summary_write::apply_patch_locked(&summary_path, &lock_path, &patch)
        })
        .await
        .map_err(io::Error::other)?
    }
}
fn transform_session_id_in_update(
    update: super::SessionUpdate,
    new_id: &acp::SessionId,
) -> super::SessionUpdate {
    match update {
        super::SessionUpdate::Acp(mut notification) => {
            notification.session_id = new_id.clone();
            super::SessionUpdate::Acp(notification)
        }
        super::SessionUpdate::Xai(mut notification) => {
            notification.session_id = new_id.clone();
            super::SessionUpdate::Xai(notification)
        }
    }
}
/// Next `segment_NNN` index in `compaction_dir`: one past the highest existing segment, or 0 when none exist.
/// Resume-safe: the index is derived from disk, not memory.
async fn next_compaction_segment_index(compaction_dir: &std::path::Path) -> u64 {
    let Ok(mut entries) = tokio::fs::read_dir(compaction_dir).await else {
        return 0;
    };
    let mut next = 0u64;
    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Some(n) = entry
            .file_name()
            .to_str()
            .and_then(xai_compaction_transcript::parse_segment_index)
        {
            next = next.max(n + 1);
        }
    }
    next
}
#[async_trait]
impl StorageAdapter for JsonlStorageAdapter {
    async fn init_session(&self, info: &Info, model_id: acp::ModelId) -> io::Result<Summary> {
        self.create_session_dir_owner_only(info)?;
        let summary_path = self.summary_file(info);
        if Path::new(&summary_path).exists() {
            self.sync_parent_if_first_create_summary(info, &summary_path)?;
            tracing::info!("Loading existing session from JSONL");
            let bytes = tokio::fs::read(&summary_path).await?;
            let mut summary = serde_json::from_slice::<Summary>(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if summary.session_kind.is_none() || summary.worktree_label.is_none() {
                let lock_path = self.summary_lock_file(info);
                summary = tokio::task::spawn_blocking(move || {
                    super::summary_write::repair_untagged_worktree_summary(
                        &mut summary,
                        &summary_path,
                        &lock_path,
                    );
                    summary
                })
                .await
                .map_err(io::Error::other)?;
            }
            Ok(summary)
        } else {
            tracing::info!("Creating new session in JSONL");
            let mut summary = Summary::new(info, model_id)?;
            summary.sandbox_profile = xai_grok_sandbox::configured_profile_name().map(String::from);
            self.write_summary_sync(info, &summary)?;
            Ok(summary)
        }
    }
    async fn update_session_title(&self, info: &Info, session_title: String) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                generated_title: Some(session_title),
                ..Default::default()
            },
        )
        .await
    }
    async fn stamp_session_identity(
        &self,
        info: &Info,
        identity: crate::session::persistence::SessionIdentity,
    ) -> io::Result<crate::session::persistence::SessionIdentity> {
        let required_agent_id = identity.agent_id.clone();
        self.stamp_session_identity_if_absent(info, Some(required_agent_id), move |_| identity)
            .await
    }
    async fn set_session_kind_if_absent(&self, info: &Info, kind: String) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                session_kind_if_absent: Some(kind),
                ..Default::default()
            },
        )
        .await
    }
    async fn set_generated_title_if_absent(
        &self,
        info: &Info,
        session_title: String,
    ) -> io::Result<bool> {
        self.apply_summary_patch_reporting(
            info,
            super::summary_write::SummaryPatch {
                generated_title_if_absent: Some(session_title),
                ..Default::default()
            },
        )
        .await
    }
    async fn regenerate_generated_title(
        &self,
        info: &Info,
        session_title: String,
    ) -> io::Result<bool> {
        self.apply_summary_patch_reporting(
            info,
            super::summary_write::SummaryPatch {
                generated_title_regenerate: Some(session_title),
                ..Default::default()
            },
        )
        .await
    }
    async fn reset_title_to_auto(&self, info: &Info) -> io::Result<bool> {
        self.apply_summary_patch_reporting(
            info,
            super::summary_write::SummaryPatch {
                reset_title_to_auto: true,
                ..Default::default()
            },
        )
        .await
    }
    async fn set_last_recap(&self, info: &Info, recap: Option<String>) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                last_recap: Some(recap),
                ..Default::default()
            },
        )
        .await
    }
    async fn set_last_turn_summary(
        &self,
        info: &Info,
        summary: Option<(String, String)>,
    ) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                last_turn_summary: Some(summary),
                ..Default::default()
            },
        )
        .await
    }
    async fn append_update(&self, info: &Info, update: &super::SessionUpdate) -> io::Result<()> {
        self.append_update_commit_aware(info, update)
            .await
            .map_err(super::AppendUpdateError::into_io_error)
    }
    async fn append_update_commit_aware(
        &self,
        info: &Info,
        update: &super::SessionUpdate,
    ) -> Result<(), super::AppendUpdateError> {
        self.append_update_with_bookkeeping(info, update, AppendDurability::Buffered)
            .await
    }
    async fn append_update_durable_commit_aware(
        &self,
        info: &Info,
        update: &super::SessionUpdate,
    ) -> Result<(), super::AppendUpdateError> {
        self.append_update_with_bookkeeping(info, update, AppendDurability::Durable)
            .await
    }
    async fn append_chat_message(&self, info: &Info, message: &ConversationItem) -> io::Result<()> {
        self.append_chat_message_commit_aware(info, message)
            .await
            .map_err(super::AppendChatError::into_io_error)
    }
    async fn append_chat_message_commit_aware(
        &self,
        info: &Info,
        message: &ConversationItem,
    ) -> Result<(), super::AppendChatError> {
        self.append_jsonl(self.chat_file(info), message)
            .await
            .map_err(super::AppendChatError::NotCommitted)?;
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                record_activity: true,
                chat_messages: Some(super::summary_write::CounterOp::Increment(1)),
                chat_format_version: Some(CHAT_FORMAT_VERSION),
                ..Default::default()
            },
        )
        .await
        .map_err(super::AppendChatError::Committed)
    }
    async fn append_cwd_switch_commit_aware(
        &self,
        info: &Info,
        message: &ConversationItem,
    ) -> Result<StrictAppendAck, super::AppendCwdSwitchError> {
        self.append_cwd_switch_with_bookkeeping(info, message).await
    }
    async fn update_current_model_and_agent(
        &self,
        info: &Info,
        model_id: &acp::ModelId,
        agent: Option<&crate::session::persistence::PersistedAgent>,
        reasoning_effort: Option<Option<xai_grok_sampling_types::ReasoningEffort>>,
        context_window: Option<Option<std::num::NonZeroU64>>,
    ) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                model: Some(super::summary_write::ModelPatch {
                    model_id: model_id.clone(),
                    reasoning_effort,
                    context_window,
                }),
                agent: agent.cloned(),
                ..Default::default()
            },
        )
        .await
    }
    async fn update_collection_id(&self, info: &Info, collection_id: &str) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                collection_id: Some(collection_id.to_string()),
                ..Default::default()
            },
        )
        .await
    }
    async fn update_git_head(
        &self,
        info: &Info,
        commit: Option<String>,
        branch: Option<String>,
    ) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                git_head: Some(super::summary_write::GitHeadPatch { commit, branch }),
                ..Default::default()
            },
        )
        .await
    }
    async fn update_next_trace_turn(
        &self,
        info: &Info,
        next_trace_turn: u64,
        request_id: Option<&str>,
    ) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                trace_turn: Some(super::summary_write::TraceTurnPatch {
                    next_trace_turn,
                    request_id: request_id.map(String::from),
                }),
                ..Default::default()
            },
        )
        .await
    }
    async fn update_wake_start(
        &self,
        info: &Info,
        start: crate::session::persistence::WakeStart,
        abort: tokio_util::sync::CancellationToken,
    ) -> io::Result<()> {
        let summary_path = self.summary_file(info);
        let lock_path = self.summary_lock_file(info);
        tokio::task::spawn_blocking(move || {
            super::summary_write::update_wake_start_locked(&summary_path, &lock_path, start, &abort)
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn restore_wake_summary(
        &self,
        info: &Info,
        prior: crate::session::persistence::WakeSummaryState,
    ) -> io::Result<()> {
        let summary_path = self.summary_file(info);
        let lock_path = self.summary_lock_file(info);
        tokio::task::spawn_blocking(move || {
            super::summary_write::restore_wake_summary_locked(&summary_path, &lock_path, prior)
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn write_plan_state(&self, info: &Info, state: &TodoState) -> io::Result<()> {
        let state_json = serde_json::to_vec_pretty(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_async(&self.plan_file(info), state_json).await
    }
    async fn write_plan_mode_state(
        &self,
        info: &Info,
        state: &crate::session::plan_mode::PlanModeSnapshot,
    ) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_async(&self.plan_mode_state_file(info), json).await
    }
    async fn update_native_form_latch(
        &self,
        info: &Info,
        latch: crate::session::persistence::NativeFormLatch,
    ) -> io::Result<()> {
        #[cfg(test)]
        if let Some(probe) = &self.native_form_latch_write_probe {
            probe()?;
        }
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                native_form_latch: Some(latch),
                ..Default::default()
            },
        )
        .await
    }
    async fn update_search_route(
        &self,
        info: &Info,
        route: crate::session::persistence::PersistedSearchRoute,
    ) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                search_route: Some(route),
                ..Default::default()
            },
        )
        .await
    }
    async fn write_signals(
        &self,
        info: &Info,
        signals: &crate::session::signals::SessionSignals,
    ) -> io::Result<()> {
        let signals_json = serde_json::to_vec(signals)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_async(&self.signals_file(info), signals_json).await
    }
    async fn read_usage(
        &self,
        info: &Info,
    ) -> io::Result<Option<crate::session::usage_file::SessionUsageFile>> {
        let path = self.usage_file(info);
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if data.iter().all(u8::is_ascii_whitespace) {
            return Ok(None);
        }
        serde_json::from_slice(&data)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
    async fn write_usage(
        &self,
        info: &Info,
        usage: &crate::session::usage_file::SessionUsageFile,
    ) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(usage)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_async(&self.usage_file(info), json).await
    }
    async fn write_announcement_state(
        &self,
        info: &Info,
        state: &crate::session::announcement_state::AnnouncementState,
    ) -> io::Result<()> {
        let json =
            serde_json::to_vec(state).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_async(&self.announcement_state_file(info), json).await
    }
    async fn write_goal_mode_state(
        &self,
        info: &Info,
        state: &crate::session::goal_tracker::GoalOrchestration,
    ) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let target = self.goal_mode_state_file(info);
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        super::write_bytes_atomic_async(&target, json).await
    }
    async fn delete_goal_mode_state(&self, info: &Info) -> io::Result<()> {
        match tokio::fs::remove_file(self.goal_mode_state_file(info)).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
    async fn write_workflow_run_state(
        &self,
        info: &Info,
        manifest: &crate::session::workflow::store::WorkflowRunManifest,
    ) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(manifest)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let target = self.workflow_run_state_file(info, &manifest.state.run_id)?;
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent).await?;
            if parent.join("cleared").is_file() {
                return Ok(());
            }
        }
        if target.is_file()
            && let Ok(existing) = tokio::fs::read(&target).await
            && let Ok(on_disk) = serde_json::from_slice::<
                crate::session::workflow::store::WorkflowRunManifest,
            >(&existing)
            && on_disk.state.run_id == manifest.state.run_id
            && on_disk.state.revision > manifest.state.revision
        {
            tracing::debug!(
                run_id = %manifest.state.run_id,
                on_disk_revision = on_disk.state.revision,
                incoming_revision = manifest.state.revision,
                "skipping stale workflow manifest write"
            );
            return Ok(());
        }
        let tmp = target.with_extension(format!(
            "json.{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        ));
        tokio::fs::write(&tmp, json).await?;
        #[cfg(windows)]
        match tokio::fs::remove_file(&target).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(error);
            }
        }
        if let Err(error) = tokio::fs::rename(&tmp, &target).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(error);
        }
        Ok(())
    }
    async fn delete_workflow_run_state(&self, info: &Info, run_id: &str) -> io::Result<()> {
        let target = self.workflow_run_state_file(info, run_id)?;
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent).await?;
            let cleared = parent.join("cleared");
            if !cleared.exists() {
                tokio::fs::write(cleared, []).await?;
            }
        }
        match tokio::fs::remove_file(target).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
    async fn load_session(&self, info: &Info) -> io::Result<PersistedData> {
        let summary = self.read_summary_sync(info)?;
        let chat_file = self.chat_file(info);
        self.ensure_chat_history(info, summary.chat_format_version)?;
        let (chat_history, chat_pin) =
            self.read_chat_history_sync_pinned(chat_file, summary.chat_format_version, usize::MAX, usize::MAX)?;
        let updates = self.read_updates_jsonl(self.updates_file(info))?;
        let plan_state = self.read_optional_json_sync::<TodoState>(&self.plan_file(info))?;
        let plan_mode_state = self
            .read_optional_json_sync::<crate::session::plan_mode::PlanModeSnapshot>(
                &self.plan_mode_state_file(info),
            )?;
        let signals = self.read_optional_json_sync::<crate::session::signals::SessionSignals>(
            &self.signals_file(info),
        )?;
        let announcement_state = self
            .read_optional_json_sync::<crate::session::announcement_state::AnnouncementState>(
                &self.announcement_state_file(info),
            )?;
        let goal_mode_state = self
            .read_optional_json_sync::<crate::session::goal_tracker::GoalOrchestration>(
                &self.goal_mode_state_file(info),
            )?;
        let workflow_runs = self.load_workflow_runs_sync(info)?;
        let rewind_points = self.read_jsonl::<RewindPoint>(self.rewind_points_file(info))?;
        let result = PersistedData {
            summary,
            chat_history,
            chat_pin,
            updates,
            plan_state,
            plan_mode_state,
            rewind_points,
            signals,
            announcement_state,
            goal_mode_state,
            workflow_runs,
        };
        tracing::info!(
            session_id = %info.id,
            num_chat_messages = result.chat_history.len(),
            num_updates = result.updates.len(),
            has_plan = result.plan_state.is_some(),
            has_signals = result.signals.is_some(),
            num_rewind_points = result.rewind_points.len(),
            chat_format_version = result.summary.chat_format_version,
            "Session data loaded successfully from JSONL"
        );
        Ok(result)
    }
    /// Resume path: loads everything except updates and rewind points.
    /// Rewind points can be huge (full file-content snapshots) and are needed only on an actual rewind.
    /// So they're deferred and loaded lazily by `FileStateTracker`.
    async fn load_session_without_updates(
        &self,
        info: &Info,
    ) -> io::Result<super::PersistedDataLight> {
        tracing::info!("Loading session data (without updates) from JSONL");
        let summary = self.read_summary_sync(info)?;
        let chat_file = self.chat_file(info);
        self.ensure_chat_history(info, summary.chat_format_version)?;
        let (chat_history, chat_pin) =
            self.read_chat_history_sync_pinned(chat_file, summary.chat_format_version, usize::MAX, usize::MAX)?;
        let plan_state = self.read_optional_json_sync::<TodoState>(&self.plan_file(info))?;
        let plan_mode_state = self
            .read_optional_json_sync::<crate::session::plan_mode::PlanModeSnapshot>(
                &self.plan_mode_state_file(info),
            )?;
        let signals = self.read_optional_json_sync::<crate::session::signals::SessionSignals>(
            &self.signals_file(info),
        )?;
        let announcement_state = self
            .read_optional_json_sync::<crate::session::announcement_state::AnnouncementState>(
                &self.announcement_state_file(info),
            )?;
        let goal_mode_state = self
            .read_optional_json_sync::<crate::session::goal_tracker::GoalOrchestration>(
                &self.goal_mode_state_file(info),
            )?;
        let workflow_runs = self.load_workflow_runs_sync(info)?;
        let result = super::PersistedDataLight {
            summary,
            chat_history,
            chat_pin,
            plan_state,
            plan_mode_state,
            signals,
            announcement_state,
            goal_mode_state,
            workflow_runs,
        };
        tracing::info!(
            session_id = %info.id,
            num_chat_messages = result.chat_history.len(),
            has_plan = result.plan_state.is_some(),
            has_signals = result.signals.is_some(),
            chat_format_version = result.summary.chat_format_version,
            "Session data loaded (without updates, rewind points deferred) from JSONL"
        );
        Ok(result)
    }
    async fn load_summary(&self, info: &Info) -> io::Result<Summary> {
        let info_clone = info.clone();
        let summary_handle = {
            let info = info_clone.clone();
            let adapter_clone = self.clone();
            tokio::task::spawn_blocking(move || {
                let adapter = adapter_clone;
                adapter.read_summary_sync(&info)
            })
        };
        let summary = summary_handle.await.map_err(io::Error::other)??;
        Ok(summary)
    }
    async fn list_sessions(&self, cwd: Option<&str>) -> io::Result<Vec<Summary>> {
        let adapter = self.clone();
        let cwd = cwd.map(str::to_owned);
        tokio::task::spawn_blocking(move || adapter.list_sessions_sync(cwd.as_deref()))
            .await
            .map_err(io::Error::other)?
    }
    async fn delete_session(&self, info: &Info) -> io::Result<()> {
        let dir = self.session_dir(info);
        native_durable::forget_under(&dir);
        match tokio::fs::remove_dir_all(&dir).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
    async fn append_rewind_point(&self, info: &Info, point: &RewindPoint) -> io::Result<()> {
        self.append_jsonl(self.rewind_points_file(info), point)
            .await
    }
    async fn load_rewind_points(&self, info: &Info) -> io::Result<Vec<RewindPoint>> {
        let info_clone = info.clone();
        let adapter_clone = self.clone();
        tokio::task::spawn_blocking(move || {
            let adapter = adapter_clone;
            let path = adapter.rewind_points_file(&info_clone);
            adapter.read_jsonl::<RewindPoint>(path)
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn truncate_rewind_points_from(&self, info: &Info, from_index: usize) -> io::Result<()> {
        let points = self.load_rewind_points(info).await?;
        let filtered: Vec<RewindPoint> = points
            .into_iter()
            .filter(|p| p.prompt_index < from_index)
            .collect();
        self.write_jsonl(self.rewind_points_file(info), &filtered)
            .await
    }
    async fn merge_rewind_points_from(&self, info: &Info, target_index: usize) -> io::Result<()> {
        let points = self.load_rewind_points(info).await?;
        let merged =
            xai_grok_workspace::session::file_state::merge_rewind_points_from(points, target_index);
        self.write_jsonl(self.rewind_points_file(info), &merged)
            .await
    }
    async fn sync_session_files_selected(
        &self,
        info: &Info,
        files: super::SessionFileSet,
    ) -> io::Result<()> {
        let info_clone = info.clone();
        let adapter_clone = self.clone();
        tokio::task::spawn_blocking(move || -> io::Result<()> {
            use std::fs::OpenOptions;
            let adapter = adapter_clone;
            #[cfg(test)]
            if let Some(session_sync_probe) = &adapter.session_sync_probe {
                session_sync_probe(files)?;
            }
            let files_to_sync = [
                (files.updates, adapter.updates_file(&info_clone)),
                (files.chat, adapter.chat_file(&info_clone)),
                (files.summary, adapter.summary_file(&info_clone)),
                (files.plan, adapter.plan_file(&info_clone)),
                (files.rewind_points, adapter.rewind_points_file(&info_clone)),
            ];
            for (selected, file_path) in &files_to_sync {
                if !selected {
                    continue;
                }
                match OpenOptions::new().write(true).open(file_path) {
                    Ok(file) => super::sync_file_durable(&file)?,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            match super::sync_dir_durable(&adapter.session_dir(&info_clone)) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn read_native_history(
        &self,
        info: &Info,
    ) -> Result<
        xai_chat_state::persistence::native::NativeRead,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let adapter = self.clone();
        let info = info.clone();
        tokio::task::spawn_blocking(move || {
            let lineage = info.id.to_string();
            let chat = adapter.chat_file(&info);
            let _locks = HistoryIoLocks::acquire(
                &chat,
                "read",
                Some(std::time::Instant::now() + std::time::Duration::from_millis(1000)),
            )
            .map_err(native_io_error)?;
            let checkpoint =
                Self::native_generation_sync(&adapter.session_dir(&info).join("native_history"))?;
            if let Some((_, checkpoint)) = checkpoint {
                if checkpoint.record.lineage.id != lineage {
                    return Err(NativeUnavailable::StaleHistory);
                }
                let bytes = std::fs::read(&chat).map_err(|_| NativeUnavailable::StaleHistory)?;
                // kp-wedge item 1 (c_raw): the history the load makes of these bytes.
                let history = normalized_history(&adapter, &info, &bytes);
                checkpoint.matches_history(&history)?;
                Ok(xai_chat_state::persistence::native::NativeRead {
                    lineage,
                    checkpoint: Some(std::sync::Arc::new(checkpoint)),
                })
            } else {
                Ok(xai_chat_state::persistence::native::NativeRead {
                    lineage,
                    checkpoint: None,
                })
            }
        })
        .await
        .map_err(native_storage_join("read_native_history"))?
    }

    async fn read_native_content_latch(
        &self,
        info: &Info,
    ) -> Result<
        Option<xai_chat_state::persistence::native::NativePersistedContentLatch>,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let adapter = self.clone();
        let info = info.clone();
        tokio::task::spawn_blocking(move || {
            let session = adapter.session_dir(&info);
            match std::fs::symlink_metadata(&session) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                Ok(_) => return Err(NativeUnavailable::InvalidReference),
                Err(error) => return Err(native_io_error(error)),
            }
            let chat = adapter.chat_file(&info);
            let _locks = HistoryIoLocks::acquire(
                &chat,
                "read",
                Some(std::time::Instant::now() + std::time::Duration::from_millis(1000)),
            )
            .map_err(native_io_error)?;
            let path = session.join("native_content_latch.json");
            match std::fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
                Ok(_) => return Err(NativeUnavailable::InvalidReference),
                Err(error) => return Err(native_io_error(error)),
            }
            let bytes = crate::session::workflow::store::read_bounded_nofollow(
                &path,
                NATIVE_CONTROL_BYTES,
            )
            .map_err(|_| NativeUnavailable::InvalidReference)?;
            let latch: xai_chat_state::persistence::native::NativePersistedContentLatch =
                serde_json::from_slice(&bytes).map_err(|_| NativeUnavailable::InvalidReference)?;
            Ok(Some(latch))
        })
        .await
        .map_err(native_storage_join("read_native_content_latch"))?
    }

    async fn persist_native_content_latch(
        &self,
        info: &Info,
        latch: Option<xai_chat_state::persistence::native::NativePersistedContentLatch>,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let adapter = self.clone();
        let info = info.clone();
        tokio::task::spawn_blocking(move || {
            let session = adapter.session_dir(&info);
            let chat = adapter.chat_file(&info);
            if latch.is_some() {
                super::create_dir_all_durable(&session, |dir| {
                    std::fs::create_dir_all(dir)
                })
                .map_err(native_io_error)?;
            } else if !session.exists() {
                return Ok(());
            }
            let _locks = HistoryIoLocks::acquire(
                &chat,
                "write",
                Some(std::time::Instant::now() + std::time::Duration::from_millis(1000)),
            )
            .map_err(native_io_error)?;
            let path = session.join("native_content_latch.json");
            match std::fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {}
                Ok(_) => return Err(NativeUnavailable::InvalidReference),
                Err(error) => return Err(native_io_error(error)),
            }
            match latch {
                Some(latch) => {
                    let bytes = serde_json::to_vec(&latch)
                        .map_err(|_| NativeUnavailable::InvalidReference)?;
                    if bytes.len() as u64 > NATIVE_CONTROL_BYTES {
                        return Err(NativeUnavailable::Capacity);
                    }
                    let tmp = session.join(format!(
                        ".native-content-latch-{}.tmp",
                        uuid::Uuid::new_v4().simple()
                    ));
                    let write_result = (|| -> io::Result<()> {
                        let mut options = OpenOptions::new();
                        options.write(true).create_new(true);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::OpenOptionsExt;
                            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
                        }
                        let mut file = options.open(&tmp)?;
                        file.write_all(&bytes)?;
                        super::sync_file_durable(&file)?;
                        std::fs::rename(&tmp, &path)?;
                        super::sync_dir_durable(&session)
                    })();
                    if let Err(error) = write_result {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(native_io_error(error));
                    }
                    Ok(())
                }
                None => {
                    match std::fs::remove_file(&path) {
                        Ok(()) => super::sync_dir_durable(&session).map_err(native_io_error),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                        Err(error) => Err(native_io_error(error)),
                    }
                }
            }
        })
        .await
        .map_err(native_storage_join("persist_native_content_latch"))?
    }

    async fn persist_native_projection_and_ack(
        &self,
        info: &Info,
        write: xai_chat_state::persistence::native::NativeProjectionWrite,
    ) -> Result<
        xai_grok_sampling_types::conversation::native_search_history::NativeCompoundAck,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_chat_state::persistence::native::{digest, strict_history_jsonl, history_boundary};
        use xai_grok_sampling_types::conversation::native_search_history::*;
        write.validate()?;
        let adapter = self.clone();
        let info = info.clone();
        tokio::task::spawn_blocking(move || {
            let session = adapter
                .create_session_dir_owner_only(&info)
                .map_err(native_io_error)?;
            let native = session.join("native_history");
            let chat = adapter.chat_file(&info);
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1000);
            let _locks = NativeDiskLocks::acquire(&native, &chat, "projection", Some(deadline))
                .map_err(native_io_error)?;
            let current_bytes = match crate::session::workflow::store::read_bounded_nofollow(
                &native.join("authority.json"),
                NATIVE_CONTROL_BYTES,
            ) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(_) => return Err(NativeUnavailable::InvalidReference),
            };
            if let Some(bytes) = &current_bytes {
                if let Ok(commit) = serde_json::from_slice::<NativeCompoundCommit>(bytes) {
                    if commit.transaction == write.commit.transaction {
                        if bytes.as_slice() != write.authority_bytes.as_ref() {
                            return Err(NativeUnavailable::InvalidReference);
                        }
                        let mut barriers = NativeParentBarriers::default();
                        for (hash, bytes) in write.checkpoint.blobs.iter().chain(std::iter::once((
                            &write.commit.checkpoint.digest,
                            &write.checkpoint.bytes,
                        ))) {
                            adapter
                                .s3_write_file_deferred(
                                    &native.join("blobs").join(format!("{hash}.json")),
                                    bytes,
                                    "checkpoint",
                                    true,
                                    &mut barriers,
                                )
                                .map_err(native_io_error)?;
                        }
                        adapter
                            .s3_write_file_deferred(
                                &native.join("blobs").join(format!(
                                    "{}.json",
                                    write
                                        .commit
                                        .projection
                                        .as_ref()
                                        .ok_or(NativeUnavailable::InvalidReference)?
                                        .digest
                                )),
                                &write.metadata_bytes,
                                "metadata",
                                true,
                                &mut barriers,
                            )
                            .map_err(native_io_error)?;
                        adapter
                            .s3_write_file_deferred(
                                &native.join("history").join(format!(
                                    "{}.jsonl",
                                    write
                                        .commit
                                        .after_image
                                        .as_ref()
                                        .ok_or(NativeUnavailable::InvalidReference)?
                                        .blob
                                        .digest
                                )),
                                &write.image_bytes,
                                "image",
                                true,
                                &mut barriers,
                            )
                            .map_err(native_io_error)?;
                        adapter
                            .s3_write_file_deferred(
                                &native
                                    .join("blobs")
                                    .join(format!("{}.json", digest(&write.authority_bytes))),
                                &write.authority_bytes,
                                "commit",
                                true,
                                &mut barriers,
                            )
                            .map_err(native_io_error)?;
                        adapter.s3_sync_parents(barriers).map_err(native_io_error)?;
                        super::sync_dir_durable(&native).map_err(native_io_error)?;
                        adapter.s3_recover_selected(&native, &chat)?;
                        return NativeCompoundAck::from_commit(&commit, bytes);
                    }
                }
            }
            if current_bytes.as_ref().map(|bytes| digest(bytes))
                != write.commit.previous_authority_digest
            {
                return Err(NativeUnavailable::StaleHistory);
            }
            adapter.s3_recover_selected(&native, &chat)?;
            let previous = Self::native_generation_sync(&native)?;
            if let Some((authority, previous)) = &previous {
                if authority.high_water != write.commit.previous_generation {
                    return Err(NativeUnavailable::StaleHistory);
                }
                write.checkpoint.extends(previous)?;
            } else if write.commit.previous_generation != 0 {
                return Err(NativeUnavailable::StaleHistory);
            }
            adapter
                .native_phase("before_history_file_sync")
                .map_err(native_io_error)?;
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            let mirror = options.open(&chat).map_err(native_io_error)?;
            super::sync_file_durable(&mirror).map_err(native_io_error)?;
            adapter
                .native_phase("before_history_directory_sync")
                .map_err(native_io_error)?;
            super::sync_parent_dir_durable(&chat).map_err(native_io_error)?;
            let bytes = crate::session::workflow::store::read_bounded_nofollow(
                &chat,
                write.commit.before.byte_len,
            )
            .map_err(|_| NativeUnavailable::StaleHistory)?;
            if bytes.len() as u64 != write.commit.before.byte_len
                || digest(&bytes) != write.commit.before.raw_digest
                || history_boundary(&strict_history_jsonl(&bytes)?)? != write.commit.before.boundary
            {
                return Err(NativeUnavailable::StaleHistory);
            }
            adapter.s3_cleanup(&native, Some(&write.pending))?;
            Self::s3_reserve(
                &native,
                &write.checkpoint,
                Some(&write.metadata_bytes),
                Some(&write.image_bytes),
                &write.authority_bytes,
            )?;
            if let Some((_, checkpoint)) = &previous {
                adapter.native_phase("backup").map_err(native_io_error)?;
                adapter
                    .s3_write_file(
                        &native.join("backup.json"),
                        &checkpoint.bytes,
                        "backup",
                        false,
                    )
                    .map_err(native_io_error)?;
            }
            let mut barriers = NativeParentBarriers::default();
            for (hash, bytes) in &write.checkpoint.blobs {
                let kind = match write.checkpoint.blob_kinds.get(hash).map(String::as_str) {
                    Some(
                        "raw_block" | "partial_input_json" | "producing_binding"
                        | "eligible_schema" | "eligible_snapshot" | "source",
                    ) => "source",
                    Some("active") => "active",
                    Some("ledger") => "ledger",
                    Some("snapshot" | "snapshot_body") => "snapshot",
                    Some("checkpoint") => "checkpoint",
                    _ => return Err(NativeUnavailable::InvalidReference),
                };
                adapter
                    .s3_write_file_deferred(
                        &native.join("blobs").join(format!("{hash}.json")),
                        bytes,
                        kind,
                        true,
                        &mut barriers,
                    )
                    .map_err(native_io_error)?;
            }
            adapter
                .s3_write_file_deferred(
                    &native
                        .join("blobs")
                        .join(format!("{}.json", write.commit.checkpoint.digest)),
                    &write.checkpoint.bytes,
                    "checkpoint",
                    true,
                    &mut barriers,
                )
                .map_err(native_io_error)?;
            adapter
                .s3_write_file_deferred(
                    &native.join("blobs").join(format!(
                        "{}.json",
                        write
                            .commit
                            .projection
                            .as_ref()
                            .ok_or(NativeUnavailable::InvalidReference)?
                            .digest
                    )),
                    &write.metadata_bytes,
                    "metadata",
                    true,
                    &mut barriers,
                )
                .map_err(native_io_error)?;
            adapter
                .s3_write_file_deferred(
                    &native.join("history").join(format!(
                        "{}.jsonl",
                        write
                            .commit
                            .after_image
                            .as_ref()
                            .ok_or(NativeUnavailable::InvalidReference)?
                            .blob
                            .digest
                    )),
                    &write.image_bytes,
                    "image",
                    true,
                    &mut barriers,
                )
                .map_err(native_io_error)?;
            adapter
                .s3_write_file_deferred(
                    &native
                        .join("blobs")
                        .join(format!("{}.json", digest(&write.authority_bytes))),
                    &write.authority_bytes,
                    "commit",
                    true,
                    &mut barriers,
                )
                .map_err(native_io_error)?;
            adapter.s3_sync_parents(barriers).map_err(native_io_error)?;
            adapter.native_phase("staging").map_err(native_io_error)?;
            adapter
                .s3_write_file(
                    &native.join("staging.json"),
                    &write.checkpoint.bytes,
                    "staging",
                    false,
                )
                .map_err(native_io_error)?;
            let current = crate::session::workflow::store::read_bounded_nofollow(
                &native.join("authority.json"),
                NATIVE_CONTROL_BYTES,
            )
            .ok()
            .map(|bytes| digest(&bytes));
            let before = crate::session::workflow::store::read_bounded_nofollow(
                &chat,
                write.commit.before.byte_len,
            )
            .map_err(|_| NativeUnavailable::StaleHistory)?;
            if current != write.commit.previous_authority_digest
                || digest(&before) != write.commit.before.raw_digest
            {
                return Err(NativeUnavailable::StaleHistory);
            }
            adapter
                .native_phase("authority_rename")
                .map_err(native_io_error)?;
            adapter
                .s3_authority_rename(&native, &write.authority_bytes)
                .map_err(native_storage_io("projection_authority_rename"))?;
            adapter
                .native_phase("head_parent_sync")
                .map_err(native_storage_io("projection_head_parent_sync"))?;
            super::sync_dir_durable(&native)
                .map_err(native_storage_io("projection_native_dir_sync"))?;
            adapter
                .s3_recover_selected(&native, &chat)
                .map_err(post_publish_unknown_outcome)?;
            adapter
                .native_phase("acknowledgement")
                .map_err(native_storage_io("projection_acknowledgement_phase"))?;
            NativeCompoundAck::from_commit(&write.commit, &write.authority_bytes)
        })
        .await
        .map_err(native_storage_join("persist_native_projection"))?
    }

    async fn read_native_reconcile(
        &self,
        info: &Info,
    ) -> Result<
        xai_chat_state::persistence::native::NativeReconcileRead,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let adapter = self.clone();
        let info = info.clone();
        tokio::task::spawn_blocking(move || {
            let chat = adapter.chat_file(&info);
            let _locks = HistoryIoLocks::acquire(
                &chat,
                "read",
                Some(std::time::Instant::now() + std::time::Duration::from_millis(1000)),
            )
            .map_err(native_io_error)?;
            let authority = match crate::session::workflow::store::read_bounded_nofollow(
                &adapter.session_dir(&info).join("native_history").join("authority.json"),
                NATIVE_CONTROL_BYTES,
            ) {
                Ok(bytes) => Some(bytes.into()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(_) => return Err(NativeUnavailable::InvalidReference),
            };
            let chat = match std::fs::read(&chat) {
                Ok(bytes) => bytes.into(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new().into(),
                Err(_) => return Err(NativeUnavailable::Persistence),
            };
            Ok(xai_chat_state::persistence::native::NativeReconcileRead { authority, chat })
        })
        .await
        .map_err(|_| NativeUnavailable::Indeterminate)?
    }

    /// n15 (RECON=split): commit a prefix rewrite. With a checkpoint write this is one native
    /// `Rewrite` compound: CAS on the authority and the chat file it was built on, the writer
    /// re-derives the rewritten checkpoint from the disk one, then blobs, after image, staging,
    /// the authority rename (the commit point) and materialization of the chat file. Without one
    /// the chat file is replaced only while no compound authority exists (`native_compound_commit`)
    /// and it holds `before`.
    async fn persist_native_rewrite_and_ack(
        &self,
        info: &Info,
        rewrite: xai_chat_state::persistence::native::NativeHistoryRewrite,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_chat_state::persistence::native::{digest, history_boundary, strict_history_jsonl};
        use xai_grok_sampling_types::conversation::native_search_history::*;
        if let Some(write) = &rewrite.write {
            write.validate()?;
            if write.image_bytes != rewrite.image_bytes || write.commit.before != rewrite.before {
                return Err(NativeUnavailable::InvalidReference);
            }
        }
        let image = strict_history_jsonl(&rewrite.image_bytes)?;
        let adapter = self.clone();
        let info = info.clone();
        tokio::task::spawn_blocking(move || {
            let session = adapter
                .create_session_dir_owner_only(&info)
                .map_err(native_io_error)?;
            let native = session.join("native_history");
            let chat = adapter.chat_file(&info);
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1000);
            let read_before = || {
                crate::session::workflow::store::read_bounded_nofollow(
                    &chat,
                    rewrite.before.byte_len,
                )
                .map_err(|_| NativeUnavailable::StaleHistory)
                .and_then(|bytes| {
                    if bytes.len() as u64 != rewrite.before.byte_len
                        || digest(&bytes) != rewrite.before.raw_digest
                    {
                        Err(NativeUnavailable::StaleHistory)
                    } else {
                        Ok(bytes)
                    }
                })
            };
            let Some(write) = rewrite.write else {
                let _locks = HistoryIoLocks::acquire(&chat, "rewrite", Some(deadline))
                    .map_err(native_io_error)?;
                // The guarded replace of the plain path: the ordinary replace, refused when the
                // chat file is not `before`, and refused under a real compound authority
                // (`record_kind == native_compound_commit`), which memory may never have read (a
                // failed or timed-out bootstrap leaves it with no checkpoint, so it routes the
                // rewrite as plain). `authority.required` is not a compound marker: every v3
                // authority publication writes it, compound or not.
                //
                // kp-wedge item 2 (formal ruling lab 677c222, AnchorRoute `stalehead`): under a
                // legacy head the storage decides, from the disk and under the history lock: R
                // beside a head that still describes the chat file wedges native at the next
                // open, so it is refused; beside a head that already does not describe it (an
                // earlier plain write, or a session an older binary wedged) the plain write is
                // safe and must land. An undecodable or indeterminate head refuses.
                let compound = match crate::session::workflow::store::read_bounded_nofollow(
                    &native.join("authority.json"),
                    NATIVE_CONTROL_BYTES,
                ) {
                    Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                        Err(_) => true,
                        Ok(header)
                            if header.get("record_kind").and_then(serde_json::Value::as_str)
                                == Some("native_compound_commit") =>
                        {
                            true
                        }
                        Ok(_) => legacy_head_describes_chat(&adapter, &info, &native, &chat),
                    },
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        // A missing authority.json beside other native control files is a partial
                        // retire, not a session without native authority (as
                        // native_generation_sync treats it).
                        NATIVE_PUBLISHED_FILES
                            .into_iter()
                            .any(|name| native_control_file_present(&native.join(name)))
                    }
                    Err(_) => true,
                };
                if compound {
                    return Err(NativeUnavailable::StaleHistory);
                }
                // A fresh session has no chat file yet (the spawn install,
                // spawn.rs `install_spawned_conversation`): with an empty `before` a missing
                // file is the empty history. Anything else still goes through `read_before`.
                let missing_and_empty = rewrite.before.byte_len == 0
                    && rewrite.before.raw_digest == digest(b"")
                    && matches!(
                        std::fs::symlink_metadata(&chat),
                        Err(error) if error.kind() == io::ErrorKind::NotFound
                    );
                let before = if missing_and_empty { Vec::new() } else { read_before()? };
                if rewrite.pre_strip_backup {
                    durable_pre_strip_backup(&chat, &before).map_err(pre_strip_backup_error)?;
                }
                super::write_bytes_atomic(&chat, &rewrite.image_bytes).map_err(native_io_error)?;
                let cwd_switch_bookkeeping_generation = image
                    .iter()
                    .filter_map(ConversationItem::working_directory_switch_generation)
                    .max()
                    .unwrap_or(0);
                super::summary_write::apply_patch_locked(
                    &adapter.summary_file(&info),
                    &adapter.summary_lock_file(&info),
                    &super::summary_write::SummaryPatch {
                        chat_messages: Some(super::summary_write::CounterOp::Set(image.len())),
                        chat_format_version: Some(CHAT_FORMAT_VERSION),
                        cwd_switch_bookkeeping_generation: Some(cwd_switch_bookkeeping_generation),
                        ..Default::default()
                    },
                )
                .map_err(native_storage_io("plain_rewrite_summary_patch"))?;
                return Ok(());
            };
            let _locks = NativeDiskLocks::acquire(&native, &chat, "rewrite", Some(deadline))
                .map_err(native_io_error)?;
            let current = match crate::session::workflow::store::read_bounded_nofollow(
                &native.join("authority.json"),
                NATIVE_CONTROL_BYTES,
            ) {
                Ok(bytes) => Some(digest(&bytes)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(_) => return Err(NativeUnavailable::InvalidReference),
            };
            if current != write.commit.previous_authority_digest {
                return Err(NativeUnavailable::StaleHistory);
            }
            adapter.s3_recover_selected(&native, &chat)?;
            let (authority, previous) =
                Self::native_generation_sync(&native)?.ok_or(NativeUnavailable::StaleHistory)?;
            if authority.high_water != write.commit.previous_generation {
                return Err(NativeUnavailable::StaleHistory);
            }
            let before = read_before()?;
            // kp-wedge item 1 (c_raw): `before` may be the raw bytes a load normalized; parse
            // them as the load did, and bind exactly those bytes.
            let before_items = normalized_history(&adapter, &info, &before);
            let before_boundary = history_boundary(&before_items)?;
            if before_boundary != write.commit.before.boundary {
                return Err(NativeUnavailable::StaleHistory);
            }
            let derived = previous.prepare_rewrite_from(
                xai_grok_sampling_types::conversation::native_search_history::NativeHistoryBefore {
                    boundary: before_boundary,
                    byte_len: before.len() as u64,
                    raw_digest: digest(&before),
                },
                &before_items,
                &image,
            )?;
            if derived.authority_bytes != write.authority_bytes
                || derived.checkpoint.bytes != write.checkpoint.bytes
            {
                return Err(NativeUnavailable::InvalidReference);
            }
            if rewrite.pre_strip_backup {
                // Ruling A: before any native file, the durable pre-strip copy of the verified
                // pre-strip bytes; a copy that cannot be made durable refuses the rewrite.
                durable_pre_strip_backup(&chat, &before).map_err(pre_strip_backup_error)?;
            }
            adapter
                .native_phase("before_history_file_sync")
                .map_err(native_io_error)?;
            let mirror = OpenOptions::new()
                .read(true)
                .open(&chat)
                .map_err(native_io_error)?;
            super::sync_file_durable(&mirror).map_err(native_io_error)?;
            super::sync_parent_dir_durable(&chat).map_err(native_io_error)?;
            adapter.s3_cleanup_with_previous(
                &native,
                Some(&write.pending),
                Some((&previous, current.as_deref())),
            )?;
            Self::s3_reserve(
                &native,
                &write.checkpoint,
                None,
                Some(&write.image_bytes),
                &write.authority_bytes,
            )?;
            adapter.native_phase("backup").map_err(native_io_error)?;
            adapter
                .s3_write_file(&native.join("backup.json"), &previous.bytes, "backup", false)
                .map_err(native_io_error)?;
            let mut barriers = NativeParentBarriers::default();
            for (hash, bytes) in &write.checkpoint.blobs {
                let kind = match write.checkpoint.blob_kinds.get(hash).map(String::as_str) {
                    Some(
                        "raw_block" | "partial_input_json" | "producing_binding"
                        | "eligible_schema" | "eligible_snapshot" | "source",
                    ) => "source",
                    Some("active") => "active",
                    Some("ledger") => "ledger",
                    Some("snapshot" | "snapshot_body") => "snapshot",
                    Some("checkpoint") => "checkpoint",
                    _ => return Err(NativeUnavailable::InvalidReference),
                };
                adapter
                    .s3_write_file_deferred(
                        &native.join("blobs").join(format!("{hash}.json")),
                        bytes,
                        kind,
                        true,
                        &mut barriers,
                    )
                    .map_err(native_io_error)?;
            }
            adapter
                .s3_write_file_deferred(
                    &native
                        .join("blobs")
                        .join(format!("{}.json", write.commit.checkpoint.digest)),
                    &write.checkpoint.bytes,
                    "checkpoint",
                    true,
                    &mut barriers,
                )
                .map_err(native_io_error)?;
            let after = write
                .commit
                .after_image
                .as_ref()
                .ok_or(NativeUnavailable::InvalidReference)?;
            adapter
                .s3_write_file_deferred(
                    &native.join("history").join(format!("{}.jsonl", after.blob.digest)),
                    &write.image_bytes,
                    "image",
                    true,
                    &mut barriers,
                )
                .map_err(native_io_error)?;
            adapter
                .s3_write_file_deferred(
                    &native
                        .join("blobs")
                        .join(format!("{}.json", digest(&write.authority_bytes))),
                    &write.authority_bytes,
                    "commit",
                    true,
                    &mut barriers,
                )
                .map_err(native_io_error)?;
            adapter.s3_sync_parents(barriers).map_err(native_io_error)?;
            adapter.native_phase("staging").map_err(native_io_error)?;
            adapter
                .s3_write_file(&native.join("staging.json"), &write.checkpoint.bytes, "staging", false)
                .map_err(native_io_error)?;
            let current = crate::session::workflow::store::read_bounded_nofollow(
                &native.join("authority.json"),
                NATIVE_CONTROL_BYTES,
            )
            .ok()
            .map(|bytes| digest(&bytes));
            if current != write.commit.previous_authority_digest {
                return Err(NativeUnavailable::StaleHistory);
            }
            read_before()?;
            adapter
                .native_phase("authority_rename")
                .map_err(native_io_error)?;
            adapter
                .s3_authority_rename(&native, &write.authority_bytes)
                .map_err(|_| NativeUnavailable::Indeterminate)?;
            adapter
                .native_phase("head_parent_sync")
                .map_err(|_| NativeUnavailable::Indeterminate)?;
            super::sync_dir_durable(&native).map_err(|_| NativeUnavailable::Indeterminate)?;
            adapter
                .s3_recover_selected(&native, &chat)
                .map_err(post_publish_unknown_outcome)?;
            adapter
                .native_phase("acknowledgement")
                .map_err(|_| NativeUnavailable::Indeterminate)?;
            Ok(())
        })
        .await
        .map_err(|_| NativeUnavailable::Indeterminate)?
    }

    async fn retire_native_projection_recovery(
        &self,
        info: &Info,
        pending: xai_chat_state::persistence::native::NativePendingProtection,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let adapter = self.clone();
        let info = info.clone();
        tokio::task::spawn_blocking(move || {
            let native = adapter.session_dir(&info).join("native_history");
            let _locks = NativeDiskLocks::acquire(
                &native,
                &adapter.chat_file(&info),
                "projection",
                Some(std::time::Instant::now() + std::time::Duration::from_millis(1000)),
            )
            .map_err(native_io_error)?;
            adapter
                .native_phase("retirement")
                .map_err(native_io_error)?;
            adapter.s3_cleanup(&native, Some(&pending))
        })
        .await
        .map_err(native_storage_join("retire_native_projection_recovery"))?
    }

    async fn persist_native_checkpoint_and_ack(
        &self,
        info: &Info,
        write: xai_chat_state::persistence::native::NativeWrite,
        pending: Option<xai_chat_state::persistence::native::NativePendingProtection>,
    ) -> Result<
        xai_chat_state::persistence::native::NativeAppendAck,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_chat_state::persistence::native::{
            NativeAppendAck, digest, strict_history_jsonl, history_boundary,
        };
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let native = self.session_dir(info).join("native_history");
        let header = crate::session::workflow::store::read_bounded_nofollow(
            &native.join("authority.json"),
            NATIVE_CONTROL_BYTES,
        )
        .ok();
        if !header
            .as_ref()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
            .is_some_and(|header| header.get("record_kind").is_some())
        {
            return self.persist_native_generation_and_ack(info, write).await;
        }
        let pending = pending.ok_or(NativeUnavailable::Incomplete)?;
        let adapter = self.clone();
        let info = info.clone();
        tokio::task::spawn_blocking(move || {
            let native = adapter.session_dir(&info).join("native_history");
            let chat = adapter.chat_file(&info);
            let _locks = NativeDiskLocks::acquire(
                &native,
                &chat,
                "native_checkpoint",
                Some(std::time::Instant::now() + std::time::Duration::from_millis(1000)),
            )
            .map_err(native_io_error)?;
            write.checkpoint.validate()?;
            let authority_bytes = crate::session::workflow::store::read_bounded_nofollow(
                &native.join("authority.json"),
                NATIVE_CONTROL_BYTES,
            )
            .map_err(|_| NativeUnavailable::InvalidReference)?;
            let current: NativeCompoundCommit = serde_json::from_slice(&authority_bytes)
                .map_err(|_| NativeUnavailable::InvalidReference)?;
            current.validate()?;
            let candidate_digest = digest(&write.checkpoint.bytes);
            let matching_current_checkpoint_retry = current.operation
                == NativeCompoundOperation::NativeCheckpoint
                && current.transaction == write.transaction
                && current.previous_generation == write.previous_generation
                && current.checkpoint.digest == candidate_digest;
            if matching_current_checkpoint_retry {
                Self::s3_generation_sync(&native, &authority_bytes)?;
                let mut barriers = NativeParentBarriers::default();
                for (hash, bytes) in &write.checkpoint.blobs {
                    adapter
                        .s3_write_file_deferred(
                            &native.join("blobs").join(format!("{hash}.json")),
                            bytes,
                            "source",
                            true,
                            &mut barriers,
                        )
                        .map_err(native_io_error)?;
                }
                adapter
                    .s3_write_file_deferred(
                        &native
                            .join("blobs")
                            .join(format!("{candidate_digest}.json")),
                        &write.checkpoint.bytes,
                        "checkpoint",
                        true,
                        &mut barriers,
                    )
                    .map_err(native_io_error)?;
                adapter
                    .s3_write_file_deferred(
                        &native
                            .join("blobs")
                            .join(format!("{}.json", digest(&authority_bytes))),
                        &authority_bytes,
                        "commit",
                        true,
                        &mut barriers,
                    )
                    .map_err(native_io_error)?;
                adapter.s3_sync_parents(barriers).map_err(native_io_error)?;
                super::sync_dir_durable(&native).map_err(native_io_error)?;
                adapter.s3_recover_selected(&native, &chat)?;
                return Ok(NativeAppendAck::Applied {
                    generation: current.high_water,
                    digest: candidate_digest,
                });
            }
            if current.high_water != write.previous_generation
                || current.transaction == write.transaction
            {
                return Err(NativeUnavailable::StaleHistory);
            }
            adapter.s3_recover_selected(&native, &chat)?;
            let (_, previous) = Self::s3_generation_sync(&native, &authority_bytes)?;
            write.checkpoint.extends(&previous)?;
            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW);
            }
            let file = options.open(&chat).map_err(native_io_error)?;
            adapter
                .native_phase("before_history_file_sync")
                .map_err(native_io_error)?;
            super::sync_file_durable(&file).map_err(native_io_error)?;
            adapter
                .native_phase("before_history_directory_sync")
                .map_err(native_io_error)?;
            super::sync_parent_dir_durable(&chat).map_err(native_io_error)?;
            let mirror = crate::session::workflow::store::read_bounded_nofollow(&chat, u64::MAX)
                .map_err(native_io_error)?;
            let history = strict_history_jsonl(&mirror)?;
            write.checkpoint.matches_pending_history(&history)?;
            let commit = NativeCompoundCommit {
                record_kind: "native_compound_commit".into(),
                schema_version: 3,
                policy_revision: 1,
                reader_floor: 3,
                limits_revision: 2,
                lineage: info.id.to_string(),
                high_water: write.checkpoint.record.high_water,
                checkpoint: NativeBlobRef {
                    kind: "checkpoint".into(),
                    byte_len: write.checkpoint.bytes.len() as u64,
                    digest: candidate_digest.clone(),
                },
                transaction: write.transaction.clone(),
                operation: NativeCompoundOperation::NativeCheckpoint,
                previous_generation: write.previous_generation,
                previous_checkpoint: write.checkpoint.record.previous_checkpoint.clone(),
                previous_authority_digest: Some(digest(&authority_bytes)),
                before: NativeHistoryBefore {
                    boundary: history_boundary(&history)?,
                    byte_len: mirror.len() as u64,
                    raw_digest: digest(&mirror),
                },
                after_image: None,
                projection: None,
            };
            commit.validate()?;
            let bytes = encode_native(&commit, NATIVE_CONTROL_BYTES)?;
            adapter.s3_cleanup_with_compound(
                &native,
                Some(&pending),
                &current,
                &authority_bytes,
                &previous,
            )?;
            Self::s3_reserve(&native, &write.checkpoint, None, None, &bytes)?;
            adapter
                .s3_write_file(
                    &native.join("backup.json"),
                    &previous.bytes,
                    "backup",
                    false,
                )
                .map_err(native_io_error)?;
            let mut barriers = NativeParentBarriers::default();
            for (hash, bytes) in &write.checkpoint.blobs {
                adapter
                    .s3_write_file_deferred(
                        &native.join("blobs").join(format!("{hash}.json")),
                        bytes,
                        "source",
                        true,
                        &mut barriers,
                    )
                    .map_err(native_io_error)?;
            }
            adapter
                .s3_write_file_deferred(
                    &native
                        .join("blobs")
                        .join(format!("{candidate_digest}.json")),
                    &write.checkpoint.bytes,
                    "checkpoint",
                    true,
                    &mut barriers,
                )
                .map_err(native_io_error)?;
            adapter
                .s3_write_file(
                    &native.join("staging.json"),
                    &write.checkpoint.bytes,
                    "staging",
                    false,
                )
                .map_err(native_io_error)?;
            adapter
                .s3_write_file_deferred(
                    &native
                        .join("blobs")
                        .join(format!("{}.json", digest(&bytes))),
                    &bytes,
                    "commit",
                    true,
                    &mut barriers,
                )
                .map_err(native_io_error)?;
            adapter.s3_sync_parents(barriers).map_err(native_io_error)?;
            adapter
                .s3_authority_rename(&native, &bytes)
                .map_err(native_storage_io("checkpoint_authority_rename"))?;
            super::sync_dir_durable(&native)
                .map_err(native_storage_io("checkpoint_native_dir_sync"))?;
            adapter
                .s3_recover_selected(&native, &chat)
                .map_err(post_publish_unknown_outcome)?;
            Ok(NativeAppendAck::Applied {
                generation: commit.high_water,
                digest: candidate_digest,
            })
        })
        .await
        .map_err(native_storage_join("persist_native_checkpoint"))?
    }

    async fn persist_native_generation_and_ack(
        &self,
        info: &Info,
        write: xai_chat_state::persistence::native::NativeWrite,
    ) -> Result<
        xai_chat_state::persistence::native::NativeAppendAck,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let adapter = self.clone();
        let info = info.clone();
        tokio::task::spawn_blocking(move || {
            use xai_chat_state::persistence::native::{NativeAppendAck, digest};
            struct NativeTransactionLock(std::fs::File);

            impl Drop for NativeTransactionLock {
                fn drop(&mut self) {
                    // Close alone leaves the lock held by a child between fork and exec.
                    if let Err(error) = fs2::FileExt::unlock(&self.0) {
                        tracing::warn!(%error, "failed to release native history transaction lock");
                    }
                }
            }

            let checkpoint = &write.checkpoint;
            checkpoint.validate()?;
            if checkpoint.record.lineage.id != info.id.to_string() || write.transaction.is_empty() {
                return Err(NativeUnavailable::StaleHistory);
            }
            let session = adapter
                .create_session_dir_owner_only(&info)
                .map_err(|_| NativeUnavailable::Persistence)?;
            let directory = session.join("native_history");
            super::create_dir_all_durable(
                &directory,
                crate::util::grok_home::create_dir_all_owner_only,
            )
            .map_err(|_| NativeUnavailable::Persistence)?;
            let _lock = NativeDiskLocks::acquire(
                &directory,
                &adapter.chat_file(&info),
                "native_checkpoint",
                Some(std::time::Instant::now() + std::time::Duration::from_millis(1000)),
            )
            .map_err(native_io_error)?;
            let authority_path = directory.join("authority.json");
            let previous = Self::native_generation_sync(&directory)?;
            let candidate_digest = digest(&checkpoint.bytes);
            if let Some((authority, stored)) = &previous {
                if authority.transaction == write.transaction
                    && authority.checkpoint.digest == candidate_digest
                {
                    let file = std::fs::File::open(&authority_path)
                        .map_err(native_storage_io("generation_authority_reopen"))?;
                    super::sync_file_durable(&file)
                        .and_then(|()| super::sync_dir_durable(&directory))
                        .map_err(native_storage_io("generation_authority_resync"))?;
                    Self::reserve_native_disk(
                        &directory,
                        checkpoint,
                        encode_native(authority, NATIVE_CONTROL_BYTES)?.len() as u64,
                    )?;
                    Self::ensure_native_authority_marker(&directory)?;
                    super::write_bytes_atomic(&directory.join("current.json"), &checkpoint.bytes)
                        .map_err(native_storage_io("generation_current_mirror_rewrite"))?;
                    return Ok(NativeAppendAck::Applied {
                        generation: authority.high_water,
                        digest: candidate_digest,
                    });
                }
                if authority.high_water != write.previous_generation {
                    return Err(NativeUnavailable::StaleHistory);
                }
                checkpoint.extends(stored)?;
            } else if write.previous_generation != 0 || checkpoint.record.generation != 1 {
                return Err(NativeUnavailable::StaleHistory);
            }
            let validate_history = || -> Result<(), NativeUnavailable> {
                let path = adapter.chat_file(&info);
                let contents = match std::fs::read(path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
                    Err(_) => return Err(NativeUnavailable::StaleHistory),
                };
                let history = parse_chat_history_lines(&contents, CHAT_FORMAT_VERSION);
                if history.first_skipped.is_some() || history.stripped > 0 {
                    return Err(NativeUnavailable::StaleHistory);
                }
                checkpoint.matches_pending_history(&history.items)
            };
            validate_history()?;
            let authority = NativeGenerationAuthority {
                schema_version: checkpoint.record.schema_version,
                lineage: info.id.to_string(),
                high_water: checkpoint.record.high_water,
                checkpoint: NativeBlobRef {
                    kind: "checkpoint".into(),
                    byte_len: checkpoint.bytes.len() as u64,
                    digest: candidate_digest.clone(),
                },
                transaction: write.transaction,
            };
            let authority_bytes = encode_native(&authority, NATIVE_CONTROL_BYTES)?;
            Self::reserve_native_disk(&directory, checkpoint, authority_bytes.len() as u64)?;
            let blobs = directory.join("blobs");
            super::create_dir_all_durable(
                &blobs,
                crate::util::grok_home::create_dir_all_owner_only,
            )
            .map_err(|_| NativeUnavailable::Persistence)?;
            let write_durable = |path: &Path, bytes: &[u8]| {
                super::write_bytes_atomic_with(
                    path,
                    bytes,
                    |file| {
                        #[cfg(test)]
                        if let Some(probe) = &adapter.file_sync_probe {
                            probe()?;
                        }
                        super::sync_file_durable(file)
                    },
                    || {
                        #[cfg(test)]
                        if let Some(probe) = &adapter.parent_sync_probe {
                            probe()?;
                        }
                        super::sync_parent_dir_durable(path)
                    },
                )
            };
            if let Some((_, previous)) = &previous {
                write_durable(&directory.join("backup.json"), &previous.bytes)
                    .map_err(|_| NativeUnavailable::Persistence)?;
            }
            let map_blob_error = |error: io::Error| {
                if error.kind() == io::ErrorKind::InvalidData {
                    NativeUnavailable::InvalidReference
                } else {
                    NativeUnavailable::Persistence
                }
            };
            let mut barriers = NativeParentBarriers::default();
            for (hash, bytes) in checkpoint
                .blobs
                .iter()
                .map(|(hash, bytes)| (hash.as_str(), bytes.as_ref()))
                .chain(std::iter::once((
                    candidate_digest.as_str(),
                    checkpoint.bytes.as_ref(),
                )))
            {
                let path = blobs.join(format!("{hash}.json"));
                adapter
                    .s3_write_file_deferred(&path, bytes, "blob", true, &mut barriers)
                    .map_err(map_blob_error)?;
            }
            adapter.s3_sync_parents(barriers).map_err(map_blob_error)?;
            write_durable(&directory.join("staging.json"), &checkpoint.bytes)
                .map_err(|_| NativeUnavailable::Persistence)?;
            validate_history()?;
            // Only the authority publishes a generation; current and backup are recoverable mirrors.
            write_durable(&authority_path, &authority_bytes)
                .map_err(native_storage_io("generation_authority_write"))?;
            Self::ensure_native_authority_marker(&directory)?;
            write_durable(&directory.join("current.json"), &checkpoint.bytes)
                .map_err(native_storage_io("generation_current_write"))?;
            Ok(NativeAppendAck::Applied {
                generation: checkpoint.record.generation,
                digest: candidate_digest,
            })
        })
        .await
        .map_err(native_storage_join("persist_native_generation"))?
    }
    async fn guarded_legacy_replace(
        &self,
        info: &Info,
        history: &[ConversationItem],
    ) -> io::Result<()> {
        let adapter = self.clone();
        let info = info.clone();
        let bytes =
            xai_chat_state::persistence::native::history_jsonl(history).map_err(|reason| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("legacy history encode refused: {reason:?}"),
                )
            })?;
        let count = history.len();
        tokio::task::spawn_blocking(move || {
            let session = adapter.create_session_dir_owner_only(&info)?;
            let chat = adapter.chat_file(&info);
            let _locks = HistoryIoLocks::acquire(&chat, "ordinary", None)?;
            let native = session.join("native_history");
            for name in std::iter::once("authority.json").chain(NATIVE_PUBLISHED_FILES) {
                if native_control_file_present(&native.join(name)) {
                    return Ok(());
                }
            }
            super::write_bytes_atomic(&chat, &bytes)?;
            super::summary_write::apply_patch_locked(
                &adapter.summary_file(&info),
                &adapter.summary_lock_file(&info),
                &super::summary_write::SummaryPatch {
                    chat_messages: Some(super::summary_write::CounterOp::Set(count)),
                    chat_format_version: Some(CHAT_FORMAT_VERSION),
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn replace_chat_history_for_strip(
        &self,
        info: &Info,
        history: &[ConversationItem],
    ) -> io::Result<()> {
        let adapter = self.clone();
        let info = info.clone();
        let bytes =
            xai_chat_state::persistence::native::history_jsonl(history).map_err(|reason| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("strip history encode refused: {reason:?}"),
                )
            })?;
        let count = history.len();
        tokio::task::spawn_blocking(move || {
            adapter.replace_chat_history_for_strip_sync_with(
                &info,
                &bytes,
                count,
                super::write_bytes_atomic,
            )
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn backup_chat_history_before_strip(&self, info: &Info) -> io::Result<()> {
        let path = self.chat_file(info);
        let backup = path.with_extension("jsonl.pre-strip");
        if !tokio::fs::try_exists(&path).await? || tokio::fs::try_exists(&backup).await? {
            return Ok(());
        }
        let staging = path.with_extension("jsonl.pre-strip.tmp");
        tokio::fs::copy(&path, &staging).await?;
        tokio::fs::rename(&staging, &backup).await?;
        Ok(())
    }
    async fn replace_chat_history(
        &self,
        info: &Info,
        messages: &[ConversationItem],
    ) -> io::Result<()> {
        self.write_jsonl(self.chat_file(info), messages).await?;
        let new_count = messages.len();
        let cwd_switch_bookkeeping_generation = messages
            .iter()
            .filter_map(ConversationItem::working_directory_switch_generation)
            .max()
            .unwrap_or(0);
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                chat_messages: Some(super::summary_write::CounterOp::Set(new_count)),
                chat_format_version: Some(CHAT_FORMAT_VERSION),
                cwd_switch_bookkeeping_generation: Some(cwd_switch_bookkeeping_generation),
                ..Default::default()
            },
        )
        .await
    }
    async fn copy_session_data(
        &self,
        source_info: &Info,
        target_info: &Info,
        options: super::CopySessionOptions,
    ) -> io::Result<super::CopySessionResult> {
        let storage = self.clone();
        let source = source_info.clone();
        let target = target_info.clone();
        tokio::task::spawn_blocking(move || {
            storage.copy_session_data_sync(&source, &target, options)
        })
        .await
        .map_err(|e| io::Error::other(format!("spawn_blocking panicked: {e}")))?
    }
    async fn load_prompts_only(&self, info: &Info) -> io::Result<Vec<String>> {
        let updates_path = self.updates_file(info);
        if !updates_path.exists() {
            return Ok(Vec::new());
        }
        tokio::task::spawn_blocking(move || {
            let Some(iter) = super::PromptExtractIterator::open(&updates_path)? else {
                return Ok(Vec::new());
            };
            Ok(super::collect_prompts_from_events(iter))
        })
        .await
        .map_err(io::Error::other)?
    }
    #[tracing::instrument(skip_all, fields(session_id = %info.id))]
    async fn load_assistant_text(&self, info: &Info) -> io::Result<Vec<String>> {
        let updates_path = self.updates_file(info);
        if !updates_path.exists() {
            return Ok(Vec::new());
        }
        tokio::task::spawn_blocking(move || {
            let Some(iter) = super::UpdatesIterator::open(&updates_path)? else {
                return Ok(Vec::new());
            };
            Ok(super::collect_assistant_text(iter))
        })
        .await
        .map_err(io::Error::other)?
    }
    #[tracing::instrument(skip_all, fields(session_id = %info.id))]
    async fn load_tool_metadata(&self, info: &Info) -> io::Result<Vec<String>> {
        let updates_path = self.updates_file(info);
        if !updates_path.exists() {
            return Ok(Vec::new());
        }
        tokio::task::spawn_blocking(move || {
            let Some(iter) = super::UpdatesIterator::open(&updates_path)? else {
                return Ok(Vec::new());
            };
            Ok(super::collect_tool_metadata(iter))
        })
        .await
        .map_err(io::Error::other)?
    }
    fn updates_file_path(&self, info: &Info) -> Option<std::path::PathBuf> {
        Some(self.updates_file(info))
    }
    fn rewind_points_file_path(&self, info: &Info) -> Option<std::path::PathBuf> {
        Some(self.rewind_points_file(info))
    }
    async fn append_feedback(
        &self,
        info: &Info,
        entry: &crate::session::persistence::LocalFeedbackEntry,
    ) -> io::Result<()> {
        let path = self.feedback_file(info);
        self.append_jsonl(path, entry).await
    }
    async fn append_btw(
        &self,
        info: &Info,
        entry: &crate::session::persistence::BtwEntry,
    ) -> io::Result<()> {
        let path = self.btw_history_file(info);
        self.append_jsonl(path, entry).await
    }
    async fn write_compaction_checkpoint(
        &self,
        info: &Info,
        checkpoint: &crate::extensions::notification::CompactionCheckpointFile,
    ) -> io::Result<()> {
        let dir = self.session_dir(info).join("compaction_checkpoints");
        tokio::fs::create_dir_all(&dir).await?;
        let path = dir.join(format!("{}.json", checkpoint.checkpoint_id));
        let bytes = serde_json::to_vec_pretty(checkpoint)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_async(&path, bytes).await
    }
    async fn write_compaction_request(
        &self,
        info: &Info,
        request: &crate::extensions::notification::CompactionRequestFile,
    ) -> io::Result<()> {
        let dir = self.session_dir(info).join("compaction_requests");
        tokio::fs::create_dir_all(&dir).await?;
        let path = dir.join(format!("{}.json", request.request_id));
        let bytes = serde_json::to_vec_pretty(request)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        tokio::fs::write(path, bytes).await
    }
    async fn write_recap_request(
        &self,
        info: &Info,
        request: &crate::extensions::notification::RecapRequestFile,
    ) -> io::Result<()> {
        let dir = self.session_dir(info).join("recap_requests");
        tokio::fs::create_dir_all(&dir).await?;
        let path = dir.join(format!("{}.json", request.request_id));
        let bytes = serde_json::to_vec_pretty(request)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        tokio::fs::write(path, bytes).await
    }
    async fn write_compaction_segment(
        &self,
        info: &Info,
        segment: &crate::extensions::notification::CompactionSegmentFile,
    ) -> io::Result<()> {
        use tokio::io::AsyncWriteExt;
        use xai_compaction_transcript::{
            COMPACTION_DIR, INDEX_FILE, INDEX_HEADER, extract_keywords, render_index_row,
            render_segment_md, segment_filename,
        };
        let base = self.session_dir(info).join(COMPACTION_DIR);
        tokio::fs::create_dir_all(&base).await?;
        let index = next_compaction_segment_index(&base).await;
        let md = render_segment_md(
            &segment.items,
            &segment.summary,
            index,
            segment.detail,
            &segment.timestamp,
        );
        tokio::fs::write(base.join(segment_filename(index)), md.as_bytes()).await?;
        let index_path = base.join(INDEX_FILE);
        let needs_header = !tokio::fs::try_exists(&index_path).await.unwrap_or(false);
        let mut f = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&index_path)
            .await?;
        if needs_header {
            f.write_all(INDEX_HEADER.as_bytes()).await?;
        }
        let keywords = extract_keywords(&segment.summary);
        let row = render_index_row(index, segment.items.len(), md.len(), &keywords);
        f.write_all(row.as_bytes()).await?;
        f.flush().await?;
        Ok(())
    }
    async fn read_compaction_checkpoint(
        &self,
        info: &Info,
        checkpoint_file: &str,
    ) -> io::Result<crate::extensions::notification::CompactionCheckpointFile> {
        let path = self.session_dir(info).join(checkpoint_file);
        let bytes = tokio::fs::read(&path).await?;
        serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}
/// Max decoded size for a data-URI image loaded from persisted history.
/// Generous (20 MB): fresh images use 5 MB, but loaded ones just need sanity-checking.
const MAX_LOADED_IMAGE_BYTES: usize = 20 * 1024 * 1024;
/// Strip data-URI images the API would reject from loaded conversation items, so a poisoned history recovers instead of 400ing on every turn.
/// The verdicts come from [`persisted_image_reject_reason`](crate::session::image_normalize::persisted_image_reject_reason).
/// User parts become a text placeholder; `ToolResultItem.images` entries are removed.
pub(crate) fn strip_invalid_images(items: &mut [ConversationItem]) -> usize {
    fn invalid(part: &ContentPart) -> bool {
        match part {
            ContentPart::Image { url } => url.starts_with("data:") && !is_valid_data_uri_image(url),
            _ => false,
        }
    }
    let mut stripped = 0usize;
    for item in items.iter_mut() {
        match item {
            ConversationItem::User(user) => {
                for part in user.content.iter_mut() {
                    if invalid(part) {
                        *part = ContentPart::Text {
                            text: std::sync::Arc::<str>::from(
                                "[image removed \u{2014} invalid data]",
                            ),
                        };
                        stripped += 1;
                    }
                }
            }
            ConversationItem::ToolResult(t) => {
                let before = t.images.len();
                t.images.retain(|part| !invalid(part));
                stripped += before - t.images.len();
            }
            // Nothing to strip, and nothing may be rewritten: a discovery item carries
            // no `ContentPart` images, and its `raw` is provider bytes that the strip
            // path must never touch (ruling apex-waj.18 A-26, wire invariant 6).
            ConversationItem::Discovery { .. }
            | ConversationItem::System(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_) => {}
        }
    }
    stripped
}
/// Check that a `data:` URI has a valid `;base64,` header and decodable payload within the size limit.
fn is_valid_data_uri_image(url: &str) -> bool {
    use base64::Engine as _;
    let after_data = match url.strip_prefix("data:") {
        Some(s) => s,
        None => return false,
    };
    let comma = match after_data.find(',') {
        Some(i) => i,
        None => return false,
    };
    let Some(header) = after_data.get(..comma) else {
        return false;
    };
    let Some(payload) = after_data.get(comma + 1..) else {
        return false;
    };
    if !header
        .as_bytes()
        .windows(7)
        .any(|w| w.eq_ignore_ascii_case(b";base64"))
    {
        return false;
    }
    if payload.len() * 3 / 4 > MAX_LOADED_IMAGE_BYTES {
        return false;
    }
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(payload) else {
        return false;
    };
    match crate::session::image_normalize::persisted_image_reject_reason(&bytes) {
        None => true,
        Some(reason) => {
            tracing::warn!(reason, "stripping unsendable image from loaded history");
            false
        }
    }
}
#[cfg(test)]
mod durable_tests;
/// What one `chat_history.jsonl` parse produced, beyond the items themselves.
///
/// The counters are RETURNED, not only logged. `dropped_discovery_lines` counts the
/// loss the ruling singles out — an unreadable `discovery` row is one half of the
/// provider's loaded-tool-set pair (RULING-apex-waj-18 A-26) — and a claim that only
/// ever exists inside a `tracing` field is a claim no test can defend: it was added, and
/// a reader could delete it with nothing failing (cut review W21R1-01). So the load
/// result carries it, the test asserts it, and `read_chat_history_sync` logs it.
#[derive(Debug, Default)]
struct ChatHistoryLoad {
    items: Vec<ConversationItem>,
    upgraded_reasoning_count: usize,
    upgraded_btc_count: usize,
    skipped_lines: usize,
    dropped_discovery_lines: usize,
    stripped: usize,
    first_skipped: Option<(usize, String)>,
}

/// The `{"type":"discovery"` head of a discovery row, in both spellings this repo
/// writes (`serde_json` compact, and a hand-edited file with a space).
const DISCOVERY_ROW_HEADS: &[&[u8]] = &[b"{\"type\":\"discovery\"", b"{\"type\": \"discovery\""];

/// Whether an unparseable line is a discovery row.
///
/// A torn append loses the TAIL of a line, not its head, so the type tag survives the
/// damage that made the row unreadable — which matters because the byte-level tag check
/// is the ONLY check available there: a torn line fails `serde_json::from_slice` before
/// any parsed `type` field exists to read (cut review W21R1-01). The negative case is
/// exact for our own writes; a line whose head was destroyed is counted as a skip and
/// reported as one, just not attributable to a variant.
///
/// `pub(super)` because `chat_rebuild::count_chat_rows` shares the same byte test for the
/// rows it refuses to publish over — one spelling of "is this a discovery row" per crate,
/// not two that can drift apart.
pub(super) fn raw_line_is_discovery_row(line: &[u8]) -> bool {
    DISCOVERY_ROW_HEADS
        .iter()
        .any(|head| line.starts_with(*head))
}

impl JsonlStorageAdapter {
    fn ensure_native_authority_marker(
        directory: &Path,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let marker = directory.join("authority.required");
        match crate::session::workflow::store::read_bounded_nofollow(&marker, 1) {
            Ok(bytes) if bytes == b"1" => {
                let mut options = OpenOptions::new();
                options.read(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NOFOLLOW);
                }
                let file = options
                    .open(&marker)
                    .map_err(native_storage_io("authority_marker_open"))?;
                super::sync_file_durable(&file)
                    .and_then(|()| super::sync_parent_dir_durable(&marker))
                    .map_err(native_storage_io("authority_marker_resync"))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Written only after authority publication; interrupted first writes stay ordinary-loadable.
                super::write_bytes_atomic(&marker, b"1")
                    .map_err(native_storage_io("authority_marker_write"))
            }
            _ => Err(NativeUnavailable::InvalidReference),
        }
    }

    fn native_generation_sync(
        directory: &Path,
    ) -> Result<
        Option<(
            xai_grok_sampling_types::conversation::native_search_history::NativeGenerationAuthority,
            xai_chat_state::persistence::native::NativeCheckpoint,
        )>,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_chat_state::persistence::native::{NativeCheckpoint, digest};
        use xai_grok_sampling_types::conversation::native_search_history::*;
        match std::fs::symlink_metadata(directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            _ => return Err(NativeUnavailable::InvalidReference),
        }
        let authority_bytes = match crate::session::workflow::store::read_bounded_nofollow(
            &directory.join("authority.json"),
            NATIVE_CONTROL_BYTES,
        ) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                for published in NATIVE_PUBLISHED_FILES {
                    match std::fs::symlink_metadata(directory.join(published)) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        _ => return Err(NativeUnavailable::InvalidReference),
                    }
                }
                return Ok(None);
            }
            Err(_) => return Err(NativeUnavailable::InvalidReference),
        };
        let header: serde_json::Value = serde_json::from_slice(&authority_bytes)
            .map_err(|_| NativeUnavailable::InvalidReference)?;
        if header.get("record_kind").is_some() {
            return Self::s3_generation_sync(directory, &authority_bytes).map(Some);
        }
        let authority: NativeGenerationAuthority = serde_json::from_slice(&authority_bytes)
            .map_err(|_| NativeUnavailable::InvalidReference)?;
        if !matches!(authority.schema_version, 1..=3)
            || authority.high_water == 0
            || authority.lineage.is_empty()
            || authority.transaction.is_empty()
            || authority.checkpoint.kind != "checkpoint"
            || authority.checkpoint.digest.len() != 64
            || !authority
                .checkpoint
                .digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        let blobs = directory.join("blobs");
        if std::fs::symlink_metadata(&blobs)
            .map_err(|_| NativeUnavailable::InvalidReference)?
            .file_type()
            .is_symlink()
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        let checkpoint_bytes = crate::session::workflow::store::read_bounded_nofollow(
            &blobs.join(format!("{}.json", authority.checkpoint.digest)),
            authority.checkpoint.byte_len.min(NATIVE_CONTROL_BYTES),
        )
        .map_err(|_| NativeUnavailable::InvalidReference)?;
        if checkpoint_bytes.len() as u64 != authority.checkpoint.byte_len
            || digest(&checkpoint_bytes) != authority.checkpoint.digest
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        let checkpoint = NativeCheckpoint::decode(checkpoint_bytes, |reference| {
            crate::session::workflow::store::read_bounded_nofollow(
                &blobs.join(format!("{}.json", reference.digest)),
                reference.byte_len,
            )
            .map_err(|_| NativeUnavailable::InvalidReference)
        })?;
        if checkpoint.record.schema_version != authority.schema_version
            || checkpoint.record.lineage.id != authority.lineage
            || checkpoint.record.high_water != authority.high_water
            || checkpoint.record.generation != authority.high_water
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        let mut checkpoint = checkpoint;
        checkpoint.authority_digest = Some(digest(&authority_bytes));
        // kp-wedge (B_anchor step 1): the legacy head is the CAS anchor of the first compound.
        checkpoint.legacy_anchor = Some(digest(&authority_bytes));
        Ok(Some((authority, checkpoint)))
    }

    fn reserve_native_disk(
        directory: &Path,
        checkpoint: &xai_chat_state::persistence::native::NativeCheckpoint,
        authority_bytes: u64,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let mut role = NativeRoleReservation::default();
        let mut control = 0u64;
        let mut present = std::collections::BTreeSet::new();
        let charge = |role: &mut NativeRoleReservation,
                      control: &mut u64,
                      kind: &str,
                      bytes: u64|
         -> Result<(), NativeUnavailable> {
            let (resource, used) = match kind {
                "active" => (NativeResource::ActiveBytes, &mut role.active_bytes),
                "ledger" => (NativeResource::LedgerBytes, &mut role.ledger_bytes),
                "snapshot" | "snapshot_body" => {
                    (NativeResource::SnapshotBytes, &mut role.snapshot_bytes)
                }
                "checkpoint" | "control" => (NativeResource::ControlBytes, control),
                _ => (NativeResource::SourceBytes, &mut role.source_bytes),
            };
            *used = resource.admit(*used, bytes)?;
            Ok(())
        };
        if directory.exists() {
            for entry in std::fs::read_dir(directory).map_err(|_| NativeUnavailable::Persistence)? {
                let entry = entry.map_err(|_| NativeUnavailable::Persistence)?;
                let metadata = std::fs::symlink_metadata(entry.path())
                    .map_err(|_| NativeUnavailable::Persistence)?;
                if metadata.file_type().is_symlink() {
                    return Err(NativeUnavailable::InvalidReference);
                }
                if metadata.is_dir() && entry.file_name() == "blobs" {
                    for blob in std::fs::read_dir(entry.path())
                        .map_err(|_| NativeUnavailable::Persistence)?
                    {
                        let blob = blob.map_err(|_| NativeUnavailable::Persistence)?;
                        let metadata = std::fs::symlink_metadata(blob.path())
                            .map_err(|_| NativeUnavailable::Persistence)?;
                        if !metadata.is_file() || metadata.file_type().is_symlink() {
                            return Err(NativeUnavailable::InvalidReference);
                        }
                        let name = blob.file_name().to_string_lossy().into_owned();
                        let hash = name.strip_suffix(".json").unwrap_or(&name).to_owned();
                        let kind = if hash
                            == xai_chat_state::persistence::native::digest(&checkpoint.bytes)
                        {
                            "checkpoint"
                        } else {
                            checkpoint
                                .blob_kinds
                                .get(&hash)
                                .map_or("orphan", String::as_str)
                        };
                        charge(&mut role, &mut control, kind, metadata.len())?;
                        present.insert(hash);
                    }
                } else if metadata.is_file() {
                    charge(&mut role, &mut control, "control", metadata.len())?;
                } else {
                    return Err(NativeUnavailable::InvalidReference);
                }
            }
        }
        for (hash, bytes) in &checkpoint.blobs {
            if !present.contains(hash) {
                charge(
                    &mut role,
                    &mut control,
                    checkpoint
                        .blob_kinds
                        .get(hash)
                        .ok_or(NativeUnavailable::InvalidReference)?,
                    bytes.len() as u64,
                )?;
            }
        }
        if !directory.join("authority.required").exists() {
            control = NativeResource::ControlBytes.admit(control, 1)?;
        }
        let checkpoint_copies = (checkpoint.bytes.len() as u64)
            .checked_mul(4)
            .ok_or(NativeUnavailable::Capacity)?;
        control = NativeResource::ControlBytes.admit(control, checkpoint_copies)?;
        control = NativeResource::ControlBytes.admit(
            control,
            authority_bytes
                .checked_mul(2)
                .ok_or(NativeUnavailable::Capacity)?,
        )?;
        let terminal_active = checkpoint
            .record
            .capacity
            .get("terminal_active_bytes")
            .copied()
            .ok_or(NativeUnavailable::InvalidReference)?;
        let terminal_ledger = checkpoint
            .record
            .capacity
            .get("terminal_ledger_bytes")
            .copied()
            .ok_or(NativeUnavailable::InvalidReference)?;
        role.active_bytes =
            NativeResource::ActiveBytes.admit(role.active_bytes, terminal_active)?;
        role.ledger_bytes =
            NativeResource::LedgerBytes.admit(role.ledger_bytes, terminal_ledger)?;
        NativeGenerationReservation {
            current: role.clone(),
            staging: role.clone(),
            backup: role,
            control_bytes: control,
        }
        .validate()?;
        Ok(())
    }
}

/// Parse `chat_history.jsonl` into items, skipping what cannot be read.
///
/// Split out of [`JsonlStorageAdapter::read_chat_history_sync`] so the counters are part
/// of a callable result; the adapter adds the file IO, the quarantine copy and the logs.
fn parse_chat_history_lines(contents: &[u8], chat_format_version: u8) -> ChatHistoryLoad {
    let mut sibling_btc_ids_seen: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut upgraded_reasoning_count: usize = 0;
    let mut upgraded_btc_count: usize = 0;
    let mut skipped_lines: usize = 0;
    let mut dropped_discovery_lines: usize = 0;
    let mut first_skipped: Option<(usize, String)> = None;
    let mut skip_line = |line_no: usize, error: String, is_discovery: bool| {
        skipped_lines += 1;
        if is_discovery {
            dropped_discovery_lines += 1;
            tracing::error!(
                line = line_no,
                error = %error,
                "dropped an unparseable discovery line: a missing tool_search half \
                 desyncs the loaded tool set (apex-waj.18 A-26)"
            );
        }
        if first_skipped.is_none() {
            first_skipped = Some((line_no, error));
        }
    };
    let mut items = Vec::new();
    for (line_idx, line) in contents.split(|b| *b == b'\n').enumerate() {
        let line = line.trim_ascii();
        if line.is_empty() {
            continue;
        }
        let line_no = line_idx + 1;
        let raw: serde_json::Value = match serde_json::from_slice(line) {
            Ok(raw) => raw,
            Err(e) => {
                // Torn row: the parsed tag does not exist here, so attribution is
                // byte-level (see [`raw_line_is_discovery_row`]).
                skip_line(line_no, e.to_string(), raw_line_is_discovery_row(line));
                continue;
            }
        };
        let item_result = if chat_format_version >= CHAT_FORMAT_VERSION {
            serde_json::from_value::<ConversationItem>(raw.clone()).or_else(|e| {
                serde_json::from_value::<ChatRequestMessage>(raw.clone())
                    .map(ConversationItem::from)
                    .map_err(|_| e)
            })
        } else {
            serde_json::from_value::<ChatRequestMessage>(raw.clone())
                .map(ConversationItem::from)
                .or_else(|e| {
                    serde_json::from_value::<ConversationItem>(raw.clone()).map_err(|_| e)
                })
        };
        let item = match item_result {
            Ok(item) => item,
            Err(e) => {
                // A `discovery` line is not an ordinary corrupt row. It is one half
                // of the provider's loaded-tool-set pair: skipping it while the
                // other half loads leaves a call with no answer (strict-backend 400)
                // or an answer with no call (provider desync), which is the drop the
                // ruling forbids — see RULING-apex-waj-18 A-26. Refusing the whole
                // file is still the wrong failure (it bricks resume), so the load
                // proceeds and quarantines as before, but the loss is attributable
                // instead of hiding in a generic skip count.
                let is_discovery =
                    raw.get("type").and_then(serde_json::Value::as_str) == Some("discovery");
                skip_line(line_no, e.to_string(), is_discovery);
                continue;
            }
        };
        let siblings =
            xai_grok_sampling_types::upgrade_legacy_reasoning(&raw, &mut sibling_btc_ids_seen);
        for sib in siblings {
            match &sib {
                ConversationItem::Reasoning(_) => upgraded_reasoning_count += 1,
                ConversationItem::BackendToolCall(_) => upgraded_btc_count += 1,
                // `upgrade_legacy_reasoning` re-emits only the two siblings it
                // reconstructs, so these arms are unreachable today; they are named
                // rather than wildcarded so that if the upgrader ever learns a third
                // sibling kind it must be counted here instead of joining the items
                // unattributed. A discovery pair is never an upgrade product: it is
                // written as its own typed line (see the `discovery` tag), and the
                // loader below must never synthesise or drop one from a legacy row.
                ConversationItem::Discovery { .. }
                | ConversationItem::System(_)
                | ConversationItem::User(_)
                | ConversationItem::Assistant(_)
                | ConversationItem::ToolResult(_) => {}
            }
            items.push(sib);
        }
        if let ConversationItem::BackendToolCall(b) = &item {
            sibling_btc_ids_seen.insert(b.id().to_string());
        }
        items.push(item);
    }
    let stripped = strip_invalid_images(&mut items);
    ChatHistoryLoad {
        items,
        upgraded_reasoning_count,
        upgraded_btc_count,
        skipped_lines,
        dropped_discovery_lines,
        stripped,
        first_skipped,
    }
}

/// kp-wedge item 1 (c_raw): copy `contents` (the bytes a lossy load read from `path`) to its
/// quarantine and sync the copy and the directory. An existing `*.jsonl.corrupt` with other bytes
/// is kept and the copy goes beside it under a digest suffix.
///
/// The copy is written the way `durable_pre_strip_backup` writes its copy: a staging file (created
/// or truncated, so a torn staging file left by a crash is simply reused), file fsync, rename, then
/// the directory fsync. A crash can therefore never leave a torn copy under the quarantine name. A
/// digest-named copy whose bytes differ can only be a torn copy from before this shape (its name is
/// the digest of the bytes it must hold), so it is replaced (formal lab f19e570, LoadNormalizeQ).
fn durable_quarantine(path: &std::path::Path, contents: &[u8]) -> io::Result<()> {
    let mut quarantine = path.with_extension("jsonl.corrupt");
    if std::fs::symlink_metadata(&quarantine).is_ok() {
        let same = std::fs::read(&quarantine).is_ok_and(|existing| existing == contents);
        if !same {
            let digest = xai_chat_state::persistence::native::digest(contents);
            quarantine = path.with_extension(format!("jsonl.corrupt.{}", &digest[..16]));
        }
    }
    match std::fs::symlink_metadata(&quarantine) {
        // Only a regular file is ever reused or replaced; anything else (a symlink, a directory)
        // under the quarantine name refuses, so no pin is handed out.
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(io::Error::other("quarantine name is not a regular file"));
        }
        Ok(_) if std::fs::read(&quarantine)? == contents => {
            super::sync_file_durable(&std::fs::File::open(&quarantine)?)?;
            return super::sync_parent_dir_durable(&quarantine);
        }
        _ => {}
    }
    let mut staging = quarantine.clone().into_os_string();
    staging.push(".tmp");
    let staging = std::path::PathBuf::from(staging);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&staging)?;
    std::io::Write::write_all(&mut file, contents)?;
    super::sync_file_durable(&file)?;
    drop(file);
    std::fs::rename(&staging, &quarantine)?;
    super::sync_parent_dir_durable(&quarantine)
}

/// kp-wedge item 2 (formal's `stalehead`): whether the legacy head's checkpoint still describes
/// the chat file, as `read_native_history` checks it. Call under the history lock. Anything the
/// check cannot decide (an unreadable head or chat file, another lineage) counts as describing
/// it, so the plain write is refused.
fn legacy_head_describes_chat(
    adapter: &JsonlStorageAdapter,
    info: &Info,
    native: &std::path::Path,
    chat: &std::path::Path,
) -> bool {
    let Ok(Some((_, checkpoint))) = JsonlStorageAdapter::native_generation_sync(native) else {
        return true;
    };
    if checkpoint.record.lineage.id != info.id.to_string() {
        return true;
    }
    let Ok(bytes) = std::fs::read(chat) else {
        return true;
    };
    checkpoint
        .matches_history(&normalized_history(adapter, info, &bytes))
        .is_ok()
}

/// The history a load would make of `bytes` (kp-wedge item 1, c_raw): the normalizing loader,
/// with the session's chat format version.
fn normalized_history(
    adapter: &JsonlStorageAdapter,
    info: &Info,
    bytes: &[u8],
) -> Vec<ConversationItem> {
    let version = adapter
        .read_summary_sync(info)
        .map(|summary| summary.chat_format_version)
        .unwrap_or(crate::session::persistence::CHAT_FORMAT_VERSION);
    parse_chat_history_lines(bytes, version).items
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod worktree_heal_tests;

struct NativeDiskLocks {
    transaction: std::fs::File,
    chat: std::fs::File,
}

impl Drop for NativeDiskLocks {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.chat);
        let _ = fs2::FileExt::unlock(&self.transaction);
    }
}

impl NativeDiskLocks {
    fn acquire(
        native: &Path,
        chat: &Path,
        operation: &'static str,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<Self> {
        fn open_lock(path: &Path) -> io::Result<std::fs::File> {
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            options.open(path)
        }
        fn lock(
            file: &std::fs::File,
            operation: &'static str,
            name: &'static str,
            deadline: Option<std::time::Instant>,
        ) -> io::Result<()> {
            if let Some(deadline) = deadline {
                loop {
                    if std::time::Instant::now() >= deadline {
                        tracing::warn!(
                            classification = "native_lock_busy",
                            operation,
                            lock = name,
                            timeout_ms = 1000u64,
                            "native history lock deadline expired"
                        );
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "native_lock_busy"));
                    }
                    match fs2::FileExt::try_lock_exclusive(file) {
                        Ok(()) => return Ok(()),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(error) => return Err(error),
                    }
                    if std::time::Instant::now() >= deadline {
                        tracing::warn!(
                            classification = "native_lock_busy",
                            operation,
                            lock = name,
                            timeout_ms = 1000u64,
                            "native history lock deadline expired"
                        );
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "native_lock_busy"));
                    }
                    std::thread::sleep(
                        std::time::Duration::from_millis(10)
                            .min(deadline.saturating_duration_since(std::time::Instant::now())),
                    );
                }
            }
            fs2::FileExt::lock_exclusive(file)
        }
        super::create_dir_all_durable(native, crate::util::grok_home::create_dir_all_owner_only)?;
        let transaction = open_lock(&native.join("transaction.lock"))?;
        lock(&transaction, operation, "transaction", deadline)?;
        let chat = match open_lock(&chat.with_extension("jsonl.lock")) {
            Ok(chat) => chat,
            Err(error) => {
                let _ = fs2::FileExt::unlock(&transaction);
                return Err(error);
            }
        };
        if let Err(error) = lock(&chat, operation, "chat", deadline) {
            let _ = fs2::FileExt::unlock(&transaction);
            return Err(error);
        }
        Ok(Self { transaction, chat })
    }
}

/// kp-wedge item 6 (ruling A): the pre-strip copy of the chat file, made durable the way the
/// `*.jsonl.corrupt` quarantine is (staging file, file fsync, rename, directory fsync). The first
/// copy wins, as for the ordinary strip's `*.jsonl.pre-strip`: an existing copy is the older
/// original and is kept. Called under the history lock with the bytes the `before` check read.
fn durable_pre_strip_backup(chat: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let backup = chat.with_extension("jsonl.pre-strip");
    if std::fs::symlink_metadata(&backup).is_ok() {
        return Ok(());
    }
    let staging = chat.with_extension("jsonl.pre-strip.tmp");
    let mut file = OpenOptions::new().write(true).create(true).truncate(true).open(&staging)?;
    file.write_all(bytes)?;
    super::sync_file_durable(&file)?;
    std::fs::rename(&staging, &backup)?;
    super::sync_parent_dir_durable(&backup)
}

/// The native control files that exist beside authority.json. A partial retire can leave any of
/// them behind with authority.json gone, so none of them may read as "no native authority".
/// materialized.json is written after the authority and consumed by the chat check
/// (`s3_recover_selected`), so a stale one plus a restored byte-identical authority.json would
/// skip that check (kp-wedge a, formal lab@e86dbd3).
const NATIVE_PUBLISHED_FILES: [&str; 4] =
    ["authority.required", "current.json", "backup.json", "materialized.json"];

/// Whether a native control file is there, failing closed: anything but NotFound (a permission
/// or other I/O error included) counts as present, as `native_generation_sync` treats it.
fn native_control_file_present(path: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound
    )
}

/// Content-addressed native dependency files that this process has already made durable.
///
/// Every native commit names all of the dependency files its checkpoint retains: source blocks,
/// ledger and snapshot parts, and one eligible schema per catalog tool. Those files are immutable
/// and named by the digest of their bytes. Once one has passed its file barrier and its parent
/// directory barrier it is on stable media. Re-syncing it on every later commit repeats barriers
/// that already completed, and with a large tool catalog that repetition alone can outlast the
/// chat-state acknowledgement deadline.
///
/// Reuse skips only the two barriers. Every commit still reads each existing dependency back and
/// compares its bytes, so a foreign rewrite is refused at commit time on every platform and
/// timestamp grain, instead of being acknowledged and then refused by the next load.
///
/// An entry is trusted only while the path is still the same regular file, with the same identity,
/// length and timestamps it had when this process synced it. Any other file (one left by an earlier
/// process, copied in, replaced or rewritten) takes the full sync path again, and so does every
/// file after the table is cleared. Opening a session forgets every entry under it, so a writer
/// that ran while the session was closed is never trusted.
///
/// Assumption: while this process has the session open, no other writer replaces a dependency
/// with the same bytes without syncing them. The byte compare catches different bytes; a stamp
/// cannot tell an unsynced same-bytes replacement inside one timestamp tick (a coarse kernel clock,
/// or the 1-2 s granularity of HFS+, FAT and some NFS mounts) from the file this process synced.
///
/// Without unix file identity (device, inode, ctime) the stamp would be only length and mtime,
/// which `utimes` can forge, so reuse is off there and every commit takes the full path.
pub(crate) mod native_durable {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

    /// Clearing the table only costs one re-sync per file, so the bound just caps memory.
    const MAX_ENTRIES: usize = 1 << 16;

    #[cfg(unix)]
    type Stamp = (u64, u64, u64, i64, i64, i64, i64);
    #[cfg(not(unix))]
    type Stamp = ();

    static DURABLE: LazyLock<Mutex<HashMap<PathBuf, Stamp>>> = LazyLock::new(Default::default);

    fn table() -> MutexGuard<'static, HashMap<PathBuf, Stamp>> {
        DURABLE.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stamp(metadata: &std::fs::Metadata) -> Option<Stamp> {
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some((
                metadata.dev(),
                metadata.ino(),
                metadata.size(),
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ))
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// True only if `path` was synced by this process and is still that same file.
    pub(super) fn is_durable(path: &Path) -> bool {
        let Some(expected) = table().get(path).copied() else {
            return false;
        };
        let current = std::fs::symlink_metadata(path).ok();
        if current.as_ref().and_then(stamp) == Some(expected) {
            return true;
        }
        table().remove(path);
        false
    }

    /// Call only after both the file barrier and the parent directory barrier succeeded.
    pub(super) fn remember(path: &Path, metadata: &std::fs::Metadata) {
        let Some(stamp) = stamp(metadata) else {
            return;
        };
        let mut table = table();
        if table.len() >= MAX_ENTRIES && !table.contains_key(path) {
            table.clear();
        }
        table.insert(path.to_path_buf(), stamp);
    }

    pub(super) fn forget(path: &Path) {
        table().remove(path);
    }

    /// Call before deleting a directory tree, so no entry outlives the files it describes.
    pub(crate) fn forget_under(directory: &Path) {
        table().retain(|path, _| !path.starts_with(directory));
    }

    /// Raw table membership, without the identity check that `is_durable` adds.
    #[cfg(test)]
    pub(crate) fn remembered(path: &Path) -> bool {
        table().contains_key(path)
    }

    /// Records `path` as if this process had just synced it and its parent directory.
    #[cfg(test)]
    pub(crate) fn remember_for_test(path: &Path) {
        remember(path, &std::fs::symlink_metadata(path).unwrap());
    }
}

/// A dependency path whose file stem is the digest of the bytes written there.
fn native_content_addressed(destination: &Path, bytes: &[u8]) -> bool {
    destination
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem == xai_chat_state::persistence::native::digest(bytes))
}

/// A pre-strip copy that cannot be made durable refuses the strip before any write to the chat
/// file, the authority or the native files, so the outcome is known: `BackupNotDurable`, which
/// the actor replies as WriteFailed without a reconcile read (formal kp-wedge b2).
fn pre_strip_backup_error(
    error: io::Error,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable {
    tracing::warn!(
        source = "storage",
        kind = "pre_strip_backup",
        io_kind = ?error.kind(),
        "pre-strip copy not durable; the strip is refused before any write"
    );
    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::BackupNotDurable
}

/// After `s3_authority_rename` has published on disk, a `Persistence` I/O failure inside
/// `s3_recover_selected` leaves an unknown outcome on disk and must map to `Indeterminate`
/// (consistent with `authority_rename`, `head_parent_sync`, and `native_dir_sync`).
fn post_publish_unknown_outcome(
    reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable {
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    match reason {
        NativeUnavailable::Persistence => NativeUnavailable::Indeterminate,
        other => other,
    }
}

fn native_io_error(
    error: io::Error,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable {
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    if error.kind() == io::ErrorKind::TimedOut {
        tracing::warn!(
            source = "storage",
            kind = "io_timed_out",
            "native storage operation timed out; native history fails closed as Indeterminate"
        );
        NativeUnavailable::Indeterminate
    } else {
        NativeUnavailable::Persistence
    }
}

/// Maps a failed storage I/O step to `Indeterminate` (the outcome on disk is unknown) and says
/// why. `source="storage"` marks warnings that come from the store, as opposed to the chat
/// state actor's `site=` waits.
fn native_storage_io(
    op: &'static str,
) -> impl FnOnce(
    io::Error,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable {
    move |error| {
        tracing::warn!(
            source = "storage",
            kind = "io_error",
            op,
            io_kind = ?error.kind(),
            "native storage operation failed; native history fails closed as Indeterminate"
        );
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Indeterminate
    }
}

/// Maps a storage task that panicked or was cancelled to `Indeterminate`, with a warning.
fn native_storage_join(
    op: &'static str,
) -> impl FnOnce(
    tokio::task::JoinError,
) -> xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable {
    move |error| {
        tracing::warn!(
            source = "storage",
            kind = "join_error",
            op,
            panicked = error.is_panic(),
            cancelled = error.is_cancelled(),
            "native storage task did not finish; native history fails closed as Indeterminate"
        );
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Indeterminate
    }
}

/// Bound on the open-time durability gate. It is the capture deadline, the limit a cold commit
/// already runs under when a session's first commit has no retained dependencies.
pub(crate) const NATIVE_REOPEN_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// Files one commit has written or re-synced whose parent directory barrier is still owed, each
/// with the stamp to remember once that barrier is taken.
#[derive(Default)]
struct NativeParentBarriers {
    files: Vec<(PathBuf, Option<std::fs::Metadata>)>,
    /// Set by the open-time gate: no read, barrier or flag starts after this instant.
    deadline: Option<std::time::Instant>,
}

/// The open-time gate ran out of budget; it stops without flagging anything it had not finished.
#[derive(Debug)]
struct NativeReopenExpired;

impl std::fmt::Display for NativeReopenExpired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("native_reopen_budget_spent")
    }
}

impl std::error::Error for NativeReopenExpired {}

fn native_reopen_expired(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<NativeReopenExpired>())
}

impl NativeParentBarriers {
    fn check_deadline(&self) -> io::Result<()> {
        match self.deadline {
            Some(deadline) if std::time::Instant::now() >= deadline => {
                Err(io::Error::new(io::ErrorKind::TimedOut, NativeReopenExpired))
            }
            _ => Ok(()),
        }
    }
}

impl JsonlStorageAdapter {
    fn native_phase(&self, phase: &'static str) -> io::Result<()> {
        #[cfg(test)]
        if let Some(probe) = &self.native_projection_probe {
            probe(phase)?;
        }
        let _ = phase;
        Ok(())
    }

    fn native_durable_event(&self, event: &'static str, path: &Path) {
        #[cfg(test)]
        if let Some(log) = &self.native_durability_log {
            log(event, path);
        }
        let _ = (event, path);
    }

    fn s3_write_file(
        &self,
        destination: &Path,
        bytes: &[u8],
        kind: &str,
        immutable: bool,
    ) -> io::Result<()> {
        let mut barriers = NativeParentBarriers::default();
        self.s3_write_file_deferred(destination, bytes, kind, immutable, &mut barriers)?;
        self.s3_sync_parents(barriers)
    }

    /// Sync each distinct parent directory of the files in `barriers` once, then mark those
    /// files durable. A commit calls this after its last dependency file barrier and before its
    /// authority rename, so the rename still follows every dependency's directory barrier while
    /// the commit pays one directory barrier per directory instead of one per file.
    fn s3_sync_parents(&self, barriers: NativeParentBarriers) -> io::Result<()> {
        let mut synced: Vec<&Path> = Vec::new();
        for (destination, _) in &barriers.files {
            let parent = destination.parent().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "native destination has no parent",
                )
            })?;
            if !synced.contains(&parent) {
                barriers.check_deadline()?;
                self.native_phase("dependency_directory_sync")?;
                #[cfg(test)]
                if let Some(probe) = &self.parent_sync_probe {
                    probe()?;
                }
                super::sync_parent_dir_durable(destination)?;
                synced.push(parent);
            }
        }
        barriers.check_deadline()?;
        for (destination, metadata) in &barriers.files {
            self.native_durable_event("parent_synced", destination);
            if let Some(metadata) = metadata {
                native_durable::remember(destination, metadata);
            }
        }
        Ok(())
    }

    /// `s3_write_file` without the parent directory barrier: a file this writes or re-syncs is
    /// added to `barriers` (with the stamp of the synced file when it is content addressed), and
    /// is durable only once `s3_sync_parents` has run on them.
    fn s3_write_file_deferred(
        &self,
        destination: &Path,
        bytes: &[u8],
        kind: &str,
        immutable: bool,
        barriers: &mut NativeParentBarriers,
    ) -> io::Result<()> {
        use xai_chat_state::persistence::native::digest;
        barriers.check_deadline()?;
        let addressed = immutable && native_content_addressed(destination, bytes);
        if immutable && destination.exists() {
            self.native_phase("dependency_verify_read")?;
            // One open serves the byte compare, the file barrier and the stamp, so all three
            // describe the same file.
            let (actual, file) = crate::session::workflow::store::read_bounded_nofollow_file(
                destination,
                bytes.len() as u64,
            )?;
            if actual != bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "native dependency bytes changed",
                ));
            }
            if addressed && native_durable::is_durable(destination) {
                return self.native_phase("dependency_durable_reuse");
            }
            barriers.check_deadline()?;
            self.native_phase("dependency_file_sync")?;
            #[cfg(test)]
            if let Some(probe) = &self.file_sync_probe {
                probe()?;
            }
            super::sync_file_durable(&file)?;
            self.native_durable_event("file_synced", destination);
            barriers.files.push((
                destination.to_path_buf(),
                addressed.then(|| file.metadata().ok()).flatten(),
            ));
            return Ok(());
        }
        let parent = destination.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "native destination has no parent",
            )
        })?;
        super::create_dir_all_durable(parent, crate::util::grok_home::create_dir_all_owner_only)?;
        let name = format!(
            ".s3-{kind}-{}-{}.tmp",
            digest(bytes),
            uuid::Uuid::new_v4().simple()
        );
        let temporary = parent.join(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        barriers.check_deadline()?;
        self.native_phase("dependency_file_sync")?;
        #[cfg(test)]
        if let Some(probe) = &self.file_sync_probe {
            probe()?;
        }
        super::sync_file_durable(&file)?;
        self.native_durable_event("file_synced", destination);
        // Unix keeps the synced handle open across the rename so the stamp below describes the
        // file this process synced, not whatever the path names by then. Its stamp is read after
        // the rename because rename can change ctime (ext4 does).
        #[cfg(not(unix))]
        drop(file);
        std::fs::rename(&temporary, destination)?;
        #[cfg(unix)]
        let stamp = addressed.then(|| file.metadata().ok()).flatten();
        #[cfg(not(unix))]
        let stamp = None;
        barriers.files.push((destination.to_path_buf(), stamp));
        Ok(())
    }

    fn s3_authority_rename(&self, native: &Path, bytes: &[u8]) -> io::Result<()> {
        use xai_chat_state::persistence::native::digest;
        let temporary = native.join(format!(
            ".s3-authority-{}-{}.tmp",
            digest(bytes),
            uuid::Uuid::new_v4().simple()
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        super::sync_file_durable(&file)?;
        drop(file);
        std::fs::rename(temporary, native.join("authority.json"))
    }

    /// The dependencies the visible authority names, re-established as described on
    /// [`Self::reopen_native_durable`]. Returns how many files were flagged.
    fn s3_reestablish(&self, info: &Info, budget: std::time::Duration) -> io::Result<usize> {
        self.s3_reestablish_until(info, std::time::Instant::now() + budget)
    }

    /// Same, stopping at `deadline`: every blob read, file read, file barrier, directory barrier
    /// and flag is preceded by a deadline check, and past it nothing is flagged (flags are set
    /// only after the last directory barrier), so a spent budget returns 0.
    fn s3_reestablish_until(&self, info: &Info, deadline: std::time::Instant) -> io::Result<usize> {
        let expired = || std::time::Instant::now() >= deadline;
        if expired() {
            return Ok(0);
        }
        let native = self.session_dir(info).join("native_history");
        if !native.join("authority.json").exists() {
            return Ok(0);
        }
        let chat = self.chat_file(info);
        let _locks = NativeDiskLocks::acquire(
            &native,
            &chat,
            "reopen",
            Some(std::time::Instant::now() + std::time::Duration::from_millis(1000)),
        )?;
        let authority = crate::session::workflow::store::read_bounded_nofollow(
            &native.join("authority.json"),
            xai_grok_sampling_types::native_search_history::NATIVE_CONTROL_BYTES,
        )?;
        let header: serde_json::Value = serde_json::from_slice(&authority)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid native authority"))?;
        let named = std::cell::RefCell::new(Vec::new());
        let spent = std::cell::Cell::new(false);
        let read_ref = |reference: &xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef| {
            if expired() {
                spent.set(true);
                return Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence);
            }
            self.native_phase("reopen_blob_read").map_err(|_| {
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence
            })?;
            let bytes = Self::s3_read_reference(&native, reference)?;
            named
                .borrow_mut()
                .push((Self::s3_reference_path(&native, reference)?, bytes.clone()));
            Ok(bytes)
        };
        let walked = if header.get("record_kind").is_some() {
            Self::s3_generation_sync_with(&authority, &read_ref)
        } else {
            let blobs = native.join("blobs");
            if std::fs::symlink_metadata(&blobs)?.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "native blobs directory is a symlink",
                ));
            }
            Self::plain_generation_sync_with(&authority, &read_ref)
        };
        if spent.get() {
            return Ok(0);
        }
        walked.map_err(|reason| io::Error::new(io::ErrorKind::InvalidData, format!("{reason:?}")))?;
        let mut barriers = NativeParentBarriers { deadline: Some(deadline), ..Default::default() };
        let mut seen = std::collections::HashSet::new();
        for (path, bytes) in named.into_inner() {
            if seen.insert(path.clone()) && path.exists() {
                match self.s3_write_file_deferred(&path, &bytes, "reopen", true, &mut barriers) {
                    Err(error) if native_reopen_expired(&error) => return Ok(0),
                    result => result?,
                }
            }
        }
        let flagged = barriers.files.len();
        match self.s3_sync_parents(barriers) {
            Err(error) if native_reopen_expired(&error) => Ok(0),
            result => result.map(|()| flagged),
        }
    }

    fn s3_reference_path(
        native: &Path,
        reference: &xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef,
    ) -> Result<PathBuf, xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        Ok(match reference.kind.as_str() {
            "ordinary_history_jsonl" => native
                .join("history")
                .join(format!("{}.jsonl", reference.digest)),
            "checkpoint"
            | "projection_metadata"
            | "compound_commit"
            | "source"
            | "active"
            | "ledger"
            | "raw_block"
            | "partial_input_json"
            | "producing_binding"
            | "eligible_snapshot"
            | "eligible_schema"
            | "snapshot"
            | "snapshot_body" => native
                .join("blobs")
                .join(format!("{}.json", reference.digest)),
            _ => return Err(NativeUnavailable::InvalidReference),
        })
    }

    fn s3_read_reference(
        native: &Path,
        reference: &xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef,
    ) -> Result<
        Vec<u8>,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_chat_state::persistence::native::digest;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        if reference.digest.len() != 64
            || !reference
                .digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        let path = Self::s3_reference_path(native, reference)?;
        let bytes =
            match crate::session::workflow::store::read_bounded_nofollow(&path, reference.byte_len)
            {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    Self::s3_recover_reference_temp(native, reference, &path)?
                }
                Err(_) => return Err(NativeUnavailable::InvalidReference),
            };
        if bytes.len() as u64 != reference.byte_len || digest(&bytes) != reference.digest {
            return Err(NativeUnavailable::InvalidReference);
        }
        Ok(bytes)
    }
}

impl JsonlStorageAdapter {
    fn s3_generation_sync(
        native: &Path,
        authority_bytes: &[u8],
    ) -> Result<
        (
            xai_grok_sampling_types::conversation::native_search_history::NativeGenerationAuthority,
            xai_chat_state::persistence::native::NativeCheckpoint,
        ),
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        Self::s3_generation_sync_with(authority_bytes, &|reference| {
            Self::s3_read_reference(native, reference)
        })
    }

    /// Plain-authority counterpart to [`Self::s3_generation_sync_with`]: decodes a
    /// [`NativeGenerationAuthority`] and walks its checkpoint and retained blobs through `read`.
    fn plain_generation_sync_with(
        authority_bytes: &[u8],
        read: &dyn Fn(
            &xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef,
        ) -> Result<
            Vec<u8>,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    ) -> Result<
        (
            xai_grok_sampling_types::conversation::native_search_history::NativeGenerationAuthority,
            xai_chat_state::persistence::native::NativeCheckpoint,
        ),
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_chat_state::persistence::native::{NativeCheckpoint, digest};
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let authority: NativeGenerationAuthority = serde_json::from_slice(authority_bytes)
            .map_err(|_| NativeUnavailable::InvalidReference)?;
        if !matches!(authority.schema_version, 1..=3)
            || authority.high_water == 0
            || authority.lineage.is_empty()
            || authority.transaction.is_empty()
            || authority.checkpoint.kind != "checkpoint"
            || authority.checkpoint.byte_len > NATIVE_CONTROL_BYTES
            || authority.checkpoint.digest.len() != 64
            || !authority
                .checkpoint
                .digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        let checkpoint_bytes = read(&authority.checkpoint)?;
        if checkpoint_bytes.len() as u64 != authority.checkpoint.byte_len
            || digest(&checkpoint_bytes) != authority.checkpoint.digest
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        let mut checkpoint =
            NativeCheckpoint::decode(checkpoint_bytes, |reference| read(reference))?;
        if checkpoint.record.schema_version != authority.schema_version
            || checkpoint.record.lineage.id != authority.lineage
            || checkpoint.record.high_water != authority.high_water
            || checkpoint.record.generation != authority.high_water
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        checkpoint.authority_digest = Some(digest(authority_bytes));
        checkpoint.legacy_anchor = Some(digest(authority_bytes));
        Ok((authority, checkpoint))
    }

    /// `s3_generation_sync` that reads every reference through `read`.
    fn s3_generation_sync_with(
        authority_bytes: &[u8],
        read: &dyn Fn(
            &xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef,
        ) -> Result<
            Vec<u8>,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    ) -> Result<
        (
            xai_grok_sampling_types::conversation::native_search_history::NativeGenerationAuthority,
            xai_chat_state::persistence::native::NativeCheckpoint,
        ),
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_chat_state::persistence::native::{NativeCheckpoint, NativeCompoundProofInput, digest};
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let commit: NativeCompoundCommit = serde_json::from_slice(authority_bytes)
            .map_err(|_| NativeUnavailable::InvalidReference)?;
        commit.validate()?;
        let reference = NativeBlobRef {
            kind: "compound_commit".into(),
            byte_len: authority_bytes.len() as u64,
            digest: digest(authority_bytes),
        };
        if read(&reference)? != authority_bytes {
            return Err(NativeUnavailable::InvalidReference);
        }
        let checkpoint_bytes = read(&commit.checkpoint)?;
        let mut checkpoint = if commit.operation == NativeCompoundOperation::Projection {
            let metadata = read(
                commit
                    .projection
                    .as_ref()
                    .ok_or(NativeUnavailable::InvalidReference)?,
            )?;
            let image = read(
                &commit
                    .after_image
                    .as_ref()
                    .ok_or(NativeUnavailable::InvalidReference)?
                    .blob,
            )?;
            NativeCheckpoint::decode_with_compound_proof(
                checkpoint_bytes,
                NativeCompoundProofInput {
                    commit: commit.clone(),
                    authority_bytes: authority_bytes.into(),
                    metadata_bytes: metadata.into(),
                    image_bytes: image.into(),
                },
                |reference| read(reference),
            )?
        } else if commit.operation == NativeCompoundOperation::Rewrite {
            let image = read(
                &commit
                    .after_image
                    .as_ref()
                    .ok_or(NativeUnavailable::InvalidReference)?
                    .blob,
            )?;
            NativeCheckpoint::decode_with_rewrite_proof(
                checkpoint_bytes,
                authority_bytes,
                &image,
                |reference| read(reference),
            )?
        } else {
            NativeCheckpoint::decode(checkpoint_bytes, |reference| read(reference))?
        };
        if checkpoint.record.lineage.id != commit.lineage
            || checkpoint.record.generation != commit.high_water
            || checkpoint.record.high_water != commit.high_water
            || checkpoint.record.previous_checkpoint != commit.previous_checkpoint
        {
            return Err(NativeUnavailable::InvalidReference);
        }
        checkpoint.authority_digest = Some(digest(authority_bytes));
        checkpoint.compound_lineage = true;
        Ok((
            NativeGenerationAuthority {
                schema_version: checkpoint.record.schema_version,
                lineage: commit.lineage,
                high_water: commit.high_water,
                checkpoint: commit.checkpoint,
                transaction: commit.transaction,
            },
            checkpoint,
        ))
    }

    fn s3_recover_selected(
        &self,
        native: &Path,
        chat: &Path,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_chat_state::persistence::native::{digest, strict_history_jsonl};
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let authority_bytes = match crate::session::workflow::store::read_bounded_nofollow(
            &native.join("authority.json"),
            NATIVE_CONTROL_BYTES,
        ) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(NativeUnavailable::InvalidReference),
        };
        let header: serde_json::Value = serde_json::from_slice(&authority_bytes)
            .map_err(|_| NativeUnavailable::InvalidReference)?;
        if header.get("record_kind").is_none() {
            return Ok(());
        }
        let commit: NativeCompoundCommit = serde_json::from_slice(&authority_bytes)
            .map_err(|_| NativeUnavailable::InvalidReference)?;
        commit.validate()?;
        let (_, checkpoint) = Self::s3_generation_sync(native, &authority_bytes)?;
        let authority_digest = digest(&authority_bytes);
        let (base_digest, base_len) = commit.after_image.as_ref().map_or(
            (commit.before.raw_digest.clone(), commit.before.byte_len),
            |image| (image.blob.digest.clone(), image.blob.byte_len),
        );
        let marker = match crate::session::workflow::store::read_bounded_nofollow(
            &native.join("materialized.json"),
            NATIVE_CONTROL_BYTES,
        ) {
            Ok(bytes) => Some(
                serde_json::from_slice::<NativeMaterialized>(&bytes)
                    .map_err(|_| NativeUnavailable::InvalidReference)?,
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return Err(NativeUnavailable::InvalidReference),
        };
        let matching_materialized_marker = marker.as_ref().is_some_and(|marker| {
            marker.format_version == 1
                && marker.authority_digest == authority_digest
                && marker.history_digest == base_digest
                && marker.history_byte_len == base_len
        });
        if matching_materialized_marker {
            return self.s3_finish_materialized(native, chat, &checkpoint);
        }
        if marker.as_ref().is_some_and(|marker| {
            marker.format_version != 1
                || Some(marker.authority_digest.as_str())
                    != commit.previous_authority_digest.as_deref()
        }) {
            return Err(NativeUnavailable::InvalidReference);
        }
        let mut mirror =
            match crate::session::workflow::store::read_bounded_nofollow(chat, u64::MAX) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(_) => return Err(NativeUnavailable::Persistence),
            };
        let mirror_digest = digest(&mirror);
        if matches!(
            commit.operation,
            NativeCompoundOperation::Projection | NativeCompoundOperation::Rewrite
        ) {
            if mirror_digest == commit.before.raw_digest
                && mirror.len() as u64 == commit.before.byte_len
            {
                let image = commit
                    .after_image
                    .as_ref()
                    .ok_or(NativeUnavailable::InvalidReference)?;
                mirror = Self::s3_read_reference(native, &image.blob)?;
                self.native_phase("materialization")
                    .map_err(native_io_error)?;
                self.s3_write_file(chat, &mirror, "mirror", false)
                    .map_err(native_io_error)?;
            } else if mirror_digest != base_digest || mirror.len() as u64 != base_len {
                tracing::warn!(
                    source = "storage",
                    kind = "divergent_mirror",
                    classification = "operator_repair_required",
                    "selected native history has a divergent ordinary mirror"
                );
                return Err(NativeUnavailable::Indeterminate);
            }
        } else if mirror_digest != base_digest || mirror.len() as u64 != base_len {
            tracing::warn!(
                source = "storage",
                kind = "divergent_mirror",
                classification = "operator_repair_required",
                "native checkpoint requires its exact ordinary mirror"
            );
            return Err(NativeUnavailable::Indeterminate);
        }
        let file = OpenOptions::new()
            .read(true)
            .open(chat)
            .map_err(native_io_error)?;
        super::sync_file_durable(&file)
            .and_then(|()| super::sync_parent_dir_durable(chat))
            .map_err(native_io_error)?;
        let marker = NativeMaterialized {
            format_version: 1,
            authority_digest,
            history_digest: base_digest,
            history_byte_len: base_len,
        };
        self.native_phase("materialized_marker")
            .map_err(native_io_error)?;
        self.s3_write_file(
            &native.join("materialized.json"),
            &encode_native(&marker, NATIVE_CONTROL_BYTES)?,
            "materialized",
            false,
        )
        .map_err(native_io_error)?;
        self.s3_finish_materialized(native, chat, &checkpoint)
    }
}

impl JsonlStorageAdapter {
    fn s3_temporary(name: &str, location: &str) -> Option<(String, String)> {
        let value = name.strip_prefix(".s3-")?.strip_suffix(".tmp")?;
        let (left, nonce) = value.rsplit_once('-')?;
        let (kind, digest) = left.rsplit_once('-')?;
        let hex = |value: &str, length: usize| {
            value.len() == length
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        };
        if !hex(digest, 64) || !hex(nonce, 32) {
            return None;
        }
        let allowed = match location {
            "blobs" => matches!(
                kind,
                "source" | "active" | "ledger" | "snapshot" | "checkpoint" | "commit" | "metadata"
            ),
            "history" => kind == "image",
            "native" => matches!(
                kind,
                "authority" | "materialized" | "current" | "staging" | "backup" | "required"
            ),
            "session" => kind == "mirror",
            _ => false,
        };
        allowed.then(|| (kind.into(), digest.into()))
    }

    fn s3_cleanup(
        &self,
        native: &Path,
        pending: Option<&xai_chat_state::persistence::native::NativePendingProtection>,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        self.s3_cleanup_with_previous(native, pending, None)
    }

    fn s3_cleanup_with_compound(
        &self,
        native: &Path,
        pending: Option<&xai_chat_state::persistence::native::NativePendingProtection>,
        commit: &xai_grok_sampling_types::conversation::native_search_history::NativeCompoundCommit,
        authority_bytes: &[u8],
        selected: &xai_chat_state::persistence::native::NativeCheckpoint,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_chat_state::persistence::native::digest;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let pending = pending.ok_or(NativeUnavailable::Incomplete)?;
        let mut roots = pending.dependencies.clone();
        roots.insert(digest(authority_bytes));
        roots.extend(selected.blobs.keys().cloned());
        roots.insert(commit.checkpoint.digest.clone());
        if let Some(image) = &commit.after_image {
            roots.insert(image.blob.digest.clone());
        }
        if let Some(metadata) = &commit.projection {
            roots.insert(metadata.digest.clone());
        }
        self.s3_cleanup_sweep(native, pending, &roots)
    }

    fn s3_cleanup_with_previous(
        &self,
        native: &Path,
        pending: Option<&xai_chat_state::persistence::native::NativePendingProtection>,
        preloaded: Option<(&xai_chat_state::persistence::native::NativeCheckpoint, Option<&str>)>,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_chat_state::persistence::native::digest;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let pending = pending.ok_or(NativeUnavailable::Incomplete)?;
        let mut roots = pending.dependencies.clone();
        if let Ok(bytes) = crate::session::workflow::store::read_bounded_nofollow(
            &native.join("authority.json"),
            NATIVE_CONTROL_BYTES,
        ) {
            let auth_digest = digest(&bytes);
            roots.insert(auth_digest.clone());
            let header: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|_| NativeUnavailable::InvalidReference)?;
            if header.get("record_kind").is_some() {
                let commit: NativeCompoundCommit = serde_json::from_slice(&bytes)
                    .map_err(|_| NativeUnavailable::InvalidReference)?;
                commit.validate()?;
                if let Some((selected, Some(preloaded_digest))) = preloaded
                    && preloaded_digest == auth_digest
                {
                    roots.extend(selected.blobs.keys().cloned());
                } else {
                    let (_, selected) = Self::s3_generation_sync(native, &bytes)?;
                    roots.extend(selected.blobs.keys().cloned());
                }
                roots.insert(commit.checkpoint.digest);
                if let Some(image) = commit.after_image {
                    roots.insert(image.blob.digest);
                }
                if let Some(metadata) = commit.projection {
                    roots.insert(metadata.digest);
                }
            } else if let Some((selected, Some(preloaded_digest))) = preloaded
                && preloaded_digest == auth_digest
            {
                roots.extend(selected.blobs.keys().cloned());
            } else if let Some((_, selected)) = Self::native_generation_sync(native)? {
                roots.extend(selected.blobs.keys().cloned());
            }
        }
        self.s3_cleanup_sweep(native, pending, &roots)
    }

    fn s3_cleanup_sweep(
        &self,
        native: &Path,
        pending: &xai_chat_state::persistence::native::NativePendingProtection,
        roots: &std::collections::BTreeSet<String>,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_chat_state::persistence::native::digest;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let session = native.parent().ok_or(NativeUnavailable::InvalidReference)?;
        for (directory, location) in [
            (native.to_path_buf(), "native"),
            (native.join("blobs"), "blobs"),
            (native.join("history"), "history"),
            (session.to_path_buf(), "session"),
        ] {
            let entries = match std::fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Err(NativeUnavailable::Persistence),
            };
            let mut removed = false;
            for entry in entries {
                let entry = entry.map_err(|_| NativeUnavailable::Persistence)?;
                let name = entry.file_name().to_string_lossy().into_owned();
                let metadata = std::fs::symlink_metadata(entry.path())
                    .map_err(|_| NativeUnavailable::Persistence)?;
                if !metadata.is_file() || metadata.file_type().is_symlink() {
                    continue;
                }
                let temporary = Self::s3_temporary(&name, location);
                let canonical = if location == "history" {
                    name.strip_suffix(".jsonl")
                        .filter(|hash| {
                            hash.len() == 64
                                && hash.bytes().all(|byte| {
                                    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
                                })
                        })
                        .map(str::to_owned)
                } else if location == "blobs" && name.ends_with(".json") {
                    let hash = name.trim_end_matches(".json");
                    if roots.contains(hash) {
                        None
                    } else {
                        let bytes = crate::session::workflow::store::read_bounded_nofollow(
                            &entry.path(),
                            metadata.len(),
                        )
                        .map_err(|_| NativeUnavailable::Persistence)?;
                        let value: serde_json::Value =
                            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
                        let kind = value.get("record_kind").and_then(serde_json::Value::as_str);
                        if matches!(
                            kind,
                            Some("native_compound_commit" | "native_projection_metadata")
                        ) {
                            (digest(&bytes) == hash).then(|| hash.to_owned())
                        } else {
                            None
                        }
                    }
                } else {
                    None
                };
                let candidate = temporary
                    .as_ref()
                    .map(|(_, hash)| hash)
                    .or(canonical.as_ref());
                if let Some(hash) = candidate {
                    if roots.contains(hash) || pending.temporaries.contains(&name) {
                        continue;
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if metadata.uid() != unsafe { libc::geteuid() }
                            || metadata.mode() & 0o077 != 0
                        {
                            continue;
                        }
                    }
                    native_durable::forget(&entry.path());
                    std::fs::remove_file(entry.path())
                        .map_err(|_| NativeUnavailable::Persistence)?;
                    removed = true;
                }
            }
            if removed {
                super::sync_dir_durable(&directory).map_err(native_io_error)?;
            }
        }
        Ok(())
    }
}

impl JsonlStorageAdapter {
    fn s3_reserve(
        native: &Path,
        checkpoint: &xai_chat_state::persistence::native::NativeCheckpoint,
        metadata: Option<&[u8]>,
        image: Option<&[u8]>,
        authority: &[u8],
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_chat_state::persistence::native::digest;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let mut role = NativeRoleReservation::default();
        let mut control = 0u64;
        let mut images = 0u64;
        let mut present = std::collections::BTreeSet::new();
        let mut selected_image = 0u64;
        let mut selected_metadata = 0u64;
        let mut selected_image_digest = None;
        let mut selected_metadata_digest = None;
        if let Ok(bytes) = crate::session::workflow::store::read_bounded_nofollow(
            &native.join("authority.json"),
            NATIVE_CONTROL_BYTES,
        ) {
            if let Ok(commit) = serde_json::from_slice::<NativeCompoundCommit>(&bytes) {
                commit.validate()?;
                if let Some(image) = commit.after_image {
                    selected_image = image.blob.byte_len;
                    selected_image_digest = Some(image.blob.digest);
                }
                if let Some(metadata) = commit.projection {
                    selected_metadata = metadata.byte_len;
                    selected_metadata_digest = Some(metadata.digest);
                }
            }
        }
        let charge = |kind: &str,
                      bytes: u64,
                      role: &mut NativeRoleReservation,
                      control: &mut u64|
         -> Result<(), NativeUnavailable> {
            match kind {
                "active" => {
                    role.active_bytes =
                        NativeResource::ActiveBytes.admit(role.active_bytes, bytes)?;
                }
                "ledger" | "projection_metadata" => {
                    role.ledger_bytes =
                        NativeResource::LedgerBytes.admit(role.ledger_bytes, bytes)?;
                }
                "snapshot" | "snapshot_body" => {
                    role.snapshot_bytes =
                        NativeResource::SnapshotBytes.admit(role.snapshot_bytes, bytes)?;
                }
                "checkpoint" | "compound_commit" | "control" => {
                    *control = NativeResource::ControlBytes.admit(*control, bytes)?;
                }
                _ => {
                    role.source_bytes =
                        NativeResource::SourceBytes.admit(role.source_bytes, bytes)?;
                }
            }
            Ok(())
        };
        for entry in std::fs::read_dir(native).map_err(|_| NativeUnavailable::Persistence)? {
            let entry = entry.map_err(|_| NativeUnavailable::Persistence)?;
            let data = std::fs::symlink_metadata(entry.path())
                .map_err(|_| NativeUnavailable::Persistence)?;
            if data.file_type().is_symlink() {
                return Err(NativeUnavailable::InvalidReference);
            }
            if data.is_dir() && entry.file_name() == "history" {
                for image in
                    std::fs::read_dir(entry.path()).map_err(|_| NativeUnavailable::Persistence)?
                {
                    let image = image.map_err(|_| NativeUnavailable::Persistence)?;
                    let data = std::fs::symlink_metadata(image.path())
                        .map_err(|_| NativeUnavailable::Persistence)?;
                    if !data.is_file() || data.file_type().is_symlink() {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                    images = images
                        .checked_add(data.len())
                        .ok_or(NativeUnavailable::Capacity)?;
                    present.insert(
                        image
                            .file_name()
                            .to_string_lossy()
                            .trim_end_matches(".jsonl")
                            .to_owned(),
                    );
                }
            } else if data.is_dir() && entry.file_name() == "blobs" {
                for blob in
                    std::fs::read_dir(entry.path()).map_err(|_| NativeUnavailable::Persistence)?
                {
                    let blob = blob.map_err(|_| NativeUnavailable::Persistence)?;
                    let data = std::fs::symlink_metadata(blob.path())
                        .map_err(|_| NativeUnavailable::Persistence)?;
                    if !data.is_file() || data.file_type().is_symlink() {
                        return Err(NativeUnavailable::InvalidReference);
                    }
                    let name = blob.file_name().to_string_lossy().into_owned();
                    let hash = name.trim_end_matches(".json").to_owned();
                    let temporary = Self::s3_temporary(&name, "blobs");
                    let kind = if let Some((kind, _)) = &temporary {
                        match kind.as_str() {
                            "active" => "active",
                            "ledger" => "ledger",
                            "snapshot" => "snapshot",
                            "checkpoint" => "checkpoint",
                            "commit" => "compound_commit",
                            "metadata" => "projection_metadata",
                            "source" => "source",
                            _ => return Err(NativeUnavailable::InvalidReference),
                        }
                    } else if hash == digest(&checkpoint.bytes) {
                        "checkpoint"
                    } else if let Some(kind) = checkpoint.blob_kinds.get(&hash) {
                        kind.as_str()
                    } else {
                        let bytes = crate::session::workflow::store::read_bounded_nofollow(
                            &blob.path(),
                            data.len(),
                        )
                        .map_err(|_| NativeUnavailable::Persistence)?;
                        let value: serde_json::Value =
                            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
                        match value.get("record_kind").and_then(serde_json::Value::as_str) {
                            Some("native_projection_metadata") => "projection_metadata",
                            Some("native_compound_commit") => "compound_commit",
                            _ => "orphan",
                        }
                    };
                    charge(kind, data.len(), &mut role, &mut control)?;
                    present.insert(hash);
                }
            } else if data.is_file() {
                charge("control", data.len(), &mut role, &mut control)?;
            } else {
                return Err(NativeUnavailable::InvalidReference);
            }
        }
        for (hash, bytes) in &checkpoint.blobs {
            if !present.contains(hash) {
                charge(
                    checkpoint
                        .blob_kinds
                        .get(hash)
                        .ok_or(NativeUnavailable::InvalidReference)?,
                    bytes.len() as u64,
                    &mut role,
                    &mut control,
                )?;
            }
        }
        if let Some(metadata) = metadata {
            if !present.contains(&digest(metadata)) {
                charge(
                    "projection_metadata",
                    metadata.len() as u64,
                    &mut role,
                    &mut control,
                )?;
            }
        }
        let new_image = image.map_or(0, |image| image.len() as u64);
        if let Some(image) = image {
            if !present.contains(&digest(image)) {
                images = images
                    .checked_add(image.len() as u64)
                    .ok_or(NativeUnavailable::Capacity)?;
            }
        }
        control = NativeResource::ControlBytes.admit(
            control,
            (checkpoint.bytes.len() as u64)
                .checked_mul(4)
                .ok_or(NativeUnavailable::Capacity)?,
        )?;
        control = NativeResource::ControlBytes.admit(
            control,
            (authority.len() as u64)
                .checked_mul(2)
                .ok_or(NativeUnavailable::Capacity)?,
        )?;
        let terminal_active = *checkpoint
            .record
            .capacity
            .get("terminal_active_bytes")
            .ok_or(NativeUnavailable::InvalidReference)?;
        let terminal_ledger = *checkpoint
            .record
            .capacity
            .get("terminal_ledger_bytes")
            .ok_or(NativeUnavailable::InvalidReference)?;
        role.active_bytes =
            NativeResource::ActiveBytes.admit(role.active_bytes, terminal_active)?;
        role.ledger_bytes =
            NativeResource::LedgerBytes.admit(role.ledger_bytes, terminal_ledger)?;
        let bytes = role.bytes()?;
        let current = NativeResource::CurrentBytes.admit(bytes, images)?;
        let mut mirror_temporaries = 0u64;
        let session = native.parent().ok_or(NativeUnavailable::InvalidReference)?;
        for entry in std::fs::read_dir(session).map_err(|_| NativeUnavailable::Persistence)? {
            let entry = entry.map_err(|_| NativeUnavailable::Persistence)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if Self::s3_temporary(&name, "session").is_some() {
                let metadata = std::fs::symlink_metadata(entry.path())
                    .map_err(|_| NativeUnavailable::Persistence)?;
                if !metadata.is_file() || metadata.file_type().is_symlink() {
                    return Err(NativeUnavailable::InvalidReference);
                }
                mirror_temporaries = mirror_temporaries
                    .checked_add(metadata.len())
                    .ok_or(NativeUnavailable::Capacity)?;
            }
        }
        let staging = NativeResource::StagingBytes.admit(
            bytes,
            new_image
                .checked_add(mirror_temporaries)
                .ok_or(NativeUnavailable::Capacity)?,
        )?;
        let backup = NativeResource::BackupBytes.admit(bytes, selected_image)?;
        let total = current
            .checked_add(staging)
            .and_then(|bytes| bytes.checked_add(backup))
            .and_then(|bytes| bytes.checked_add(control))
            .ok_or(NativeUnavailable::Capacity)?;
        NativeResource::LineageBytes.admit(total, 0)?;
        let _ = (
            selected_metadata,
            selected_image_digest,
            selected_metadata_digest,
        );
        Ok(())
    }
}

impl JsonlStorageAdapter {
    fn s3_recover_reference_temp(
        native: &Path,
        reference: &xai_grok_sampling_types::conversation::native_search_history::NativeBlobRef,
        destination: &Path,
    ) -> Result<
        Vec<u8>,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_chat_state::persistence::native::digest;
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let (kind, location) = match reference.kind.as_str() {
            "ordinary_history_jsonl" => ("image", "history"),
            "projection_metadata" => ("metadata", "blobs"),
            "compound_commit" => ("commit", "blobs"),
            "checkpoint" => ("checkpoint", "blobs"),
            "active" => ("active", "blobs"),
            "ledger" => ("ledger", "blobs"),
            "snapshot" | "snapshot_body" => ("snapshot", "blobs"),
            "source" | "raw_block" | "partial_input_json" | "producing_binding"
            | "eligible_snapshot" | "eligible_schema" => ("source", "blobs"),
            _ => return Err(NativeUnavailable::InvalidReference),
        };
        let directory = destination
            .parent()
            .ok_or(NativeUnavailable::InvalidReference)?;
        let entries =
            std::fs::read_dir(directory).map_err(|_| NativeUnavailable::InvalidReference)?;
        for entry in entries {
            let entry = entry.map_err(|_| NativeUnavailable::InvalidReference)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if Self::s3_temporary(&name, location) != Some((kind.into(), reference.digest.clone()))
            {
                continue;
            }
            let metadata = std::fs::symlink_metadata(entry.path())
                .map_err(|_| NativeUnavailable::InvalidReference)?;
            if !metadata.is_file()
                || metadata.file_type().is_symlink()
                || metadata.len() != reference.byte_len
            {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
                    continue;
                }
            }
            let bytes = crate::session::workflow::store::read_bounded_nofollow(
                &entry.path(),
                reference.byte_len,
            )
            .map_err(|_| NativeUnavailable::InvalidReference)?;
            if digest(&bytes) != reference.digest {
                continue;
            }
            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW);
            }
            let file = options.open(entry.path()).map_err(native_io_error)?;
            super::sync_file_durable(&file).map_err(native_io_error)?;
            std::fs::rename(entry.path(), destination).map_err(native_io_error)?;
            super::sync_parent_dir_durable(destination).map_err(native_io_error)?;
            let _ = native;
            return Ok(bytes);
        }
        Err(NativeUnavailable::InvalidReference)
    }

    fn s3_finish_materialized(
        &self,
        native: &Path,
        chat: &Path,
        checkpoint: &xai_chat_state::persistence::native::NativeCheckpoint,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_chat_state::persistence::native::strict_history_jsonl;
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let mirror = crate::session::workflow::store::read_bounded_nofollow(chat, u64::MAX)
            .map_err(native_io_error)?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(chat).map_err(native_io_error)?;
        super::sync_file_durable(&file)
            .and_then(|()| super::sync_parent_dir_durable(chat))
            .map_err(native_io_error)?;
        self.native_phase("current_checkpoint_mirror")
            .map_err(native_io_error)?;
        self.s3_write_file(
            &native.join("current.json"),
            &checkpoint.bytes,
            "current",
            false,
        )
        .map_err(native_io_error)?;
        self.native_phase("required_marker")
            .map_err(native_io_error)?;
        Self::ensure_native_authority_marker(native)?;
        let history = strict_history_jsonl(&mirror)?;
        let session = native.parent().ok_or(NativeUnavailable::InvalidReference)?;
        self.native_phase("summary").map_err(native_io_error)?;
        super::summary_write::apply_patch_locked(
            &session.join(super::SUMMARY_FILE),
            &session.join(format!("{}.lock", super::SUMMARY_FILE)),
            &super::summary_write::SummaryPatch {
                chat_messages: Some(super::summary_write::CounterOp::Set(history.len())),
                chat_format_version: Some(CHAT_FORMAT_VERSION),
                ..Default::default()
            },
        )
        .map_err(native_io_error)?;
        Ok(())
    }

    fn s3_before_ordinary(
        &self,
        native: &Path,
        chat: &Path,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_chat_state::persistence::native::digest;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let bytes = match crate::session::workflow::store::read_bounded_nofollow(
            &native.join("authority.json"),
            NATIVE_CONTROL_BYTES,
        ) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(NativeUnavailable::InvalidReference),
        };
        let header: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| NativeUnavailable::InvalidReference)?;
        if header.get("record_kind").is_none() {
            return Ok(());
        }
        let commit: NativeCompoundCommit =
            serde_json::from_slice(&bytes).map_err(|_| NativeUnavailable::InvalidReference)?;
        commit.validate()?;
        let marker = crate::session::workflow::store::read_bounded_nofollow(
            &native.join("materialized.json"),
            NATIVE_CONTROL_BYTES,
        )
        .ok()
        .and_then(|bytes| serde_json::from_slice::<NativeMaterialized>(&bytes).ok());
        let (base_digest, base_len) = commit.after_image.as_ref().map_or(
            (commit.before.raw_digest.as_str(), commit.before.byte_len),
            |image| (image.blob.digest.as_str(), image.blob.byte_len),
        );
        if marker.as_ref().is_some_and(|marker| {
            marker.format_version == 1
                && marker.authority_digest == digest(&bytes)
                && marker.history_digest == base_digest
                && marker.history_byte_len == base_len
        }) && std::fs::read(native.join("authority.required"))
            .ok()
            .as_deref()
            == Some(&b"1"[..])
        {
            return Ok(());
        }
        self.s3_recover_selected(native, chat)
    }
}

enum HistoryIoLocks {
    Generic(std::fs::File),
    Native(NativeDiskLocks),
}

impl HistoryIoLocks {
    fn acquire(
        path: &Path,
        operation: &'static str,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<Self> {
        let parent = path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "history path has no parent")
        })?;
        let native = parent.join("native_history");
        let canonical =
            path.file_name().and_then(|name| name.to_str()) == Some("chat_history.jsonl");
        if canonical && native.exists() {
            let locks = NativeDiskLocks::acquire(&native, path, operation, deadline)?;
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(parent.to_path_buf());
            let recovered = if operation == "ordinary" {
                adapter.s3_before_ordinary(&native, path)
            } else {
                adapter.s3_recover_selected(&native, path)
            };
            recovered.map_err(|reason| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("native history recovery refused: {reason:?}"),
                )
            })?;
            return Ok(Self::Native(locks));
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = options.open(path.with_extension("jsonl.lock"))?;
        if let Some(deadline) = deadline {
            loop {
                if std::time::Instant::now() >= deadline {
                    tracing::warn!(
                        classification = "native_lock_busy",
                        operation,
                        lock = "chat",
                        timeout_ms = 1000u64,
                        "history reader lock deadline expired"
                    );
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "native_lock_busy"));
                }
                match fs2::FileExt::try_lock_exclusive(&lock) {
                    Ok(()) => break,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(
                        std::time::Duration::from_millis(10)
                            .min(deadline.saturating_duration_since(std::time::Instant::now())),
                    ),
                    Err(error) => return Err(error),
                }
            }
        } else {
            fs2::FileExt::lock_exclusive(&lock)?;
        }
        if canonical && native.exists() {
            fs2::FileExt::unlock(&lock)?;
            let locks = NativeDiskLocks::acquire(&native, path, operation, deadline)?;
            let adapter = JsonlStorageAdapter::with_explicit_session_dir(parent.to_path_buf());
            let recovered = if operation == "ordinary" {
                adapter.s3_before_ordinary(&native, path)
            } else {
                adapter.s3_recover_selected(&native, path)
            };
            recovered.map_err(|reason| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("native history recovery refused: {reason:?}"),
                )
            })?;
            Ok(Self::Native(locks))
        } else {
            Ok(Self::Generic(lock))
        }
    }
    fn unlock(&self) -> io::Result<()> {
        match self {
            Self::Generic(lock) => fs2::FileExt::unlock(lock),
            Self::Native(locks) => {
                fs2::FileExt::unlock(&locks.chat)?;
                fs2::FileExt::unlock(&locks.transaction)
            }
        }
    }
}

impl Drop for HistoryIoLocks {
    fn drop(&mut self) {
        let _ = self.unlock();
    }
}

pub(super) struct NonNativeHistoryGuard {
    _locks: HistoryIoLocks,
}

pub(super) fn guard_non_native_history_target(chat: &Path) -> io::Result<NonNativeHistoryGuard> {
    fn reject(native: &Path) -> io::Result<()> {
        for name in std::iter::once("authority.json").chain(NATIVE_PUBLISHED_FILES) {
            if native_control_file_present(&native.join(name)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "native history authority forbids legacy copy/rebuild",
                ));
            }
        }
        Ok(())
    }
    let session = chat
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "chat target has no parent"))?;
    let native = session.join("native_history");
    reject(&native)?;
    let locks = if native.exists() {
        HistoryIoLocks::Native(NativeDiskLocks::acquire(&native, chat, "ordinary", None)?)
    } else {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let lock = options.open(chat.with_extension("jsonl.lock"))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        if native.exists() {
            fs2::FileExt::unlock(&lock)?;
            HistoryIoLocks::Native(NativeDiskLocks::acquire(&native, chat, "ordinary", None)?)
        } else {
            HistoryIoLocks::Generic(lock)
        }
    };
    reject(&native)?;
    Ok(NonNativeHistoryGuard { _locks: locks })
}
