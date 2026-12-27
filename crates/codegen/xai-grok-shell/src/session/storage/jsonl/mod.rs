use super::journal_v2::{self, Journal, SessionTranscriptReader};
use super::{PersistedData, SessionUpdateEnvelope, StorageAdapter};
use crate::sampling::types::ChatRequestMessage;
use crate::sampling::{ContentPart, ConversationItem};
use crate::session::info::Info;
use crate::session::persistence::{CHAT_FORMAT_VERSION, Summary};
use crate::tools::todo::TodoState;
use agent_client_protocol as acp;
use async_trait::async_trait;
use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex},
};
use xai_grok_config::session_io as fs;
use xai_grok_session_kernel::frame::FactKind as Kind;
type Writers = Arc<Mutex<BTreeMap<PathBuf, Arc<Mutex<Journal>>>>>;
use std::path::{Path, PathBuf};
use xai_chat_state::StrictAppendAck;
use xai_grok_workspace::session::file_state::RewindPoint;
mod copy;
pub(super) use copy::{restamp_copied_usage, seed_signals_turn_from_usage};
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
/// Local journal adapter. Clones retain the same exclusive writer for each open session.
#[derive(Clone)]
pub struct JsonlStorageAdapter {
    dir_mode: SessionDirMode,
    writers: Writers,
    #[cfg(test)]
    update_append_probe: Option<std::sync::Arc<AppendProbe>>,
    #[cfg(test)]
    session_sync_probe: Option<std::sync::Arc<SessionSyncProbe>>,
    #[cfg(test)]
    file_sync_probe: Option<std::sync::Arc<FileSyncProbe>>,
    #[cfg(test)]
    parent_sync_probe: Option<std::sync::Arc<ParentSyncProbe>>,
}
#[cfg(test)]
type AppendProbe = dyn Fn(AppendDurability) -> io::Result<()> + Send + Sync;
#[cfg(test)]
type SessionSyncProbe = dyn Fn(super::SessionFileSet) -> io::Result<()> + Send + Sync;
#[cfg(test)]
type FileSyncProbe = dyn Fn() -> io::Result<()> + Send + Sync;
#[cfg(test)]
type ParentSyncProbe = dyn Fn() -> io::Result<()> + Send + Sync;
impl Default for JsonlStorageAdapter {
    fn default() -> Self {
        Self::new()
    }
}
impl JsonlStorageAdapter {
    pub fn new() -> Self {
        Self {
            writers: Default::default(),
            dir_mode: SessionDirMode::FromRoot(crate::util::grok_home::grok_home()),
            #[cfg(test)]
            update_append_probe: None,
            #[cfg(test)]
            session_sync_probe: None,
            #[cfg(test)]
            file_sync_probe: None,
            #[cfg(test)]
            parent_sync_probe: None,
        }
    }
    pub fn with_root(root_dir: PathBuf) -> Self {
        Self {
            writers: Default::default(),
            dir_mode: SessionDirMode::FromRoot(root_dir),
            #[cfg(test)]
            update_append_probe: None,
            #[cfg(test)]
            session_sync_probe: None,
            #[cfg(test)]
            file_sync_probe: None,
            #[cfg(test)]
            parent_sync_probe: None,
        }
    }
    /// Create an adapter that writes directly to `session_dir`, bypassing the `{root}/sessions-v2/{cwd}/{id}/` path computation.
    /// Subagent child sessions use this (top-level dirs; only their metadata nests under the parent's session dir).
    pub fn with_explicit_session_dir(session_dir: PathBuf) -> Self {
        Self {
            writers: Default::default(),
            dir_mode: SessionDirMode::Explicit(session_dir),
            #[cfg(test)]
            update_append_probe: None,
            #[cfg(test)]
            session_sync_probe: None,
            #[cfg(test)]
            file_sync_probe: None,
            #[cfg(test)]
            parent_sync_probe: None,
        }
    }
    #[cfg(test)]
    pub(crate) fn with_update_append_probe(
        session_dir: PathBuf,
        append_probe: impl Fn(AppendDurability) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            writers: Default::default(),
            dir_mode: SessionDirMode::Explicit(session_dir),
            update_append_probe: Some(std::sync::Arc::new(append_probe)),
            session_sync_probe: None,
            file_sync_probe: None,
            parent_sync_probe: None,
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
            writers: Default::default(),
            dir_mode: SessionDirMode::Explicit(session_dir),
            update_append_probe: Some(std::sync::Arc::new(append_probe)),
            session_sync_probe: Some(std::sync::Arc::new(session_sync_probe)),
            file_sync_probe: None,
            parent_sync_probe: None,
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
        SessionTranscriptReader::open(dir)?.chat_history()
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

        journal_v2::validate_id(&info.id.to_string())?;
        match &self.dir_mode {
            SessionDirMode::FromRoot(root) => {
                crate::util::grok_home::ensure_sessions_cwd_dir_in(root, &info.cwd)?;
            }
            SessionDirMode::Explicit(_) => reject_legacy(&dir)?,
        }
        fs::ensure_dir(&dir)?;
        Ok(dir)
    }
    fn writer(&self, info: &Info) -> io::Result<Arc<Mutex<Journal>>> {
        journal_v2::validate_id(&info.id.0)?;
        let dir = self.session_dir(info);
        let mut writers = self
            .writers
            .lock()
            .map_err(|_| io::Error::other("session writer unavailable"))?;
        if let Some(existing) = writers.get(&dir) {
            let evict_frozen = existing
                .lock()
                .map(|w| !w.is_closed() && w.is_frozen())
                .unwrap_or(true);
            if !evict_frozen {
                return Ok(existing.clone());
            }
            writers.remove(&dir);
        }
        self.create_session_dir_owner_only(info)?;
        let writer = Journal::acquire(&dir)?;
        writers.insert(dir, writer.clone());
        Ok(writer)
    }
    async fn transact<R: Send + 'static>(
        &self,
        info: &Info,
        f: impl FnOnce(&mut Journal) -> io::Result<R> + Send + 'static,
    ) -> io::Result<R> {
        let adapter = self.clone();
        let info = info.clone();
        tokio::task::spawn_blocking(move || {
            let handle = adapter.writer(&info)?;
            let mut writer = handle
                .lock()
                .map_err(|_| io::Error::other("journal unavailable"))?;
            f(&mut writer)
        })
        .await
        .map_err(io::Error::other)?
    }
    pub(crate) async fn open_writer(&self, info: &Info) -> io::Result<()> {
        self.transact(info, |w| w.sync()).await
    }
    async fn view(&self, info: &Info) -> io::Result<SessionTranscriptReader> {
        journal_v2::validate_lookup_id(&info.id.0)?;
        let path = self.session_dir(info);
        tokio::task::spawn_blocking(move || SessionTranscriptReader::open(&path))
            .await
            .map_err(io::Error::other)?
    }
    async fn sidecar(&self, info: &Info, path: PathBuf, bytes: Vec<u8>) -> io::Result<()> {
        self.transact(info, move |w| {
            w.sync()?;
            fs::ensure_dir(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
            fs::publish(&path, &bytes, true)
        })
        .await
    }
    pub(crate) async fn replace_chat_history_checked(
        &self,
        info: &Info,
        expected: &xai_chat_state::CompactionSnapshot,
        items: &[ConversationItem],
    ) -> io::Result<()> {
        self.checked_replace(info, expected.clone(), items.to_vec(), None)
            .await
    }
    pub(super) fn updates_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::UPDATES_FILE)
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
    #[cfg(test)]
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
        let SessionDirMode::FromRoot(root) = &self.dir_mode else {
            return Ok(Vec::new());
        };
        let mut summaries = super::relocation::RelocationView::load(root)
            .and_then(|view| view.session_summaries(cwd))
            .map_err(io::Error::other)?;
        summaries.retain(|summary| !summary.is_hidden());
        summaries.sort_by_cached_key(|s| {
            (
                std::cmp::Reverse(s.last_active_at.unwrap_or(s.updated_at)),
                s.info.id.0.to_string(),
            )
        });
        Ok(summaries)
    }
    pub async fn list_sessions_recent(&self, limit: usize) -> io::Result<Vec<Summary>> {
        let SessionDirMode::FromRoot(root) = self.dir_mode.clone() else {
            return Ok(Vec::new());
        };
        tokio::task::spawn_blocking(move || {
            let candidates = super::relocation::RelocationView::load(&root)
                .and_then(|view| view.recent_summaries(limit.saturating_mul(8)))
                .map_err(io::Error::other)?;
            let mut sessions = candidates
                .into_iter()
                .filter(|s| !s.is_hidden() && !s.is_headless() && !s.is_unused_optimistic_husk())
                .take(limit)
                .collect::<Vec<_>>();
            sessions.sort_by_cached_key(|s| {
                (
                    std::cmp::Reverse(s.last_active_at.unwrap_or(s.updated_at)),
                    s.info.id.to_string(),
                )
            });
            Ok(sessions)
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn append_update_with_bookkeeping(
        &self,
        info: &Info,
        update: &super::SessionUpdate,
        durability: AppendDurability,
    ) -> Result<(), super::AppendUpdateError> {
        let update = update.clone();
        #[cfg(test)]
        let probe = self.update_append_probe.clone();
        #[cfg(not(test))]
        let _ = durability;
        self.transact(info, move |writer| {
            #[cfg(test)]
            if let Some(probe) = probe {
                probe(durability)?;
            }
            writer.update(&update)
        })
        .await
        .map_err(super::AppendUpdateError::NotCommitted)?;
        #[cfg(test)]
        if matches!(durability, AppendDurability::Durable) {
            for probe in [&self.file_sync_probe, &self.parent_sync_probe]
                .into_iter()
                .flatten()
            {
                probe().map_err(super::AppendUpdateError::Committed)?;
            }
        }
        Ok(())
    }
    pub(crate) fn write_summary_sync(&self, info: &Info, summary: &Summary) -> io::Result<()> {
        let handle = self.writer(info)?;
        let mut writer = handle
            .lock()
            .map_err(|_| io::Error::other("journal unavailable"))?;
        writer.write(Kind::Metadata, serde_json::to_vec_pretty(summary)?)
    }
    fn load_workflow_runs_sync(
        &self,
        info: &Info,
        reader: Option<&SessionTranscriptReader>,
    ) -> io::Result<Vec<crate::session::workflow::store::RestoredWorkflowRun>> {
        use crate::session::workflow::store::{
            MAX_RESTORED_WORKFLOW_RUNS, MAX_WORKFLOW_ARGS_BYTES, MAX_WORKFLOW_MANIFEST_BYTES,
            WorkflowStateDoc, read_bounded_nofollow,
        };
        let mut restored_by_id: std::collections::BTreeMap<
            String,
            crate::session::workflow::store::RestoredWorkflowRun,
        > = std::collections::BTreeMap::new();
        let mut cleared_run_ids = std::collections::HashSet::new();
        let session_dir = self.session_dir(info);
        if let Ok(fold) = crate::session::storage::journal_v2::read_step_state(
            &session_dir,
            crate::session::storage::journal_v2::DEFAULT_MAX_CRASH_RESTARTS,
        ) {
            for (doc_key, head) in &fold.state_docs {
                let Some(run_id) = doc_key.strip_prefix("workflow:") else {
                    continue;
                };
                if restored_by_id.len() >= MAX_RESTORED_WORKFLOW_RUNS {
                    break;
                }
                let doc_bytes = match &head.payload {
                    xai_grok_session_kernel::frame::Payload::Inline(bytes) => bytes.clone(),
                    xai_grok_session_kernel::frame::Payload::Cas(reference) => {
                        let Ok(hash) = blake3::Hash::from_hex(&reference.blake3) else {
                            continue;
                        };
                        let Ok(bytes) = crate::session::storage::journal_v2::read_cas_blob(
                            &session_dir,
                            hash.as_bytes(),
                        ) else {
                            continue;
                        };
                        bytes
                    }
                };
                let Ok(doc) = serde_json::from_slice::<WorkflowStateDoc>(&doc_bytes) else {
                    continue;
                };
                if doc.manifest.state.run_id != run_id {
                    continue;
                }
                if doc.cleared {
                    cleared_run_ids.insert(run_id.to_owned());
                    restored_by_id.remove(run_id);
                    continue;
                }
                let Ok(script_bytes) = crate::session::storage::journal_v2::read_cas_blob(
                    &session_dir,
                    &doc.script_blob,
                ) else {
                    continue;
                };
                let Ok(script) = String::from_utf8(script_bytes) else {
                    continue;
                };
                let Ok(args_bytes) = crate::session::storage::journal_v2::read_cas_blob(
                    &session_dir,
                    &doc.args_blob,
                ) else {
                    continue;
                };
                let Ok(args) = serde_json::from_slice::<serde_json::Value>(&args_bytes) else {
                    continue;
                };
                restored_by_id.insert(
                    run_id.to_owned(),
                    crate::session::workflow::store::RestoredWorkflowRun {
                        manifest: doc.manifest,
                        script,
                        args,
                        effort: doc.effort,
                    },
                );
            }
        }
        let primary_workflows_dir = self.workflows_dir(info);
        let workflows_dir = if std::fs::symlink_metadata(&primary_workflows_dir).is_ok() {
            primary_workflows_dir
        } else if reader.is_some_and(|r| r.accepted_cut().is_none()) {
            journal_v2::legacy_workflows_dir(&session_dir).unwrap_or(primary_workflows_dir)
        } else {
            primary_workflows_dir
        };
        match std::fs::symlink_metadata(&workflows_dir) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Ok(restored_by_id.into_values().collect());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(restored_by_id.into_values().collect());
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
        for entry in entries {
            let run_dir = entry.path();
            let Some(name) = run_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Ok(run_meta) = std::fs::symlink_metadata(&run_dir) else {
                continue;
            };
            if run_meta.file_type().is_symlink() || !run_meta.is_dir() {
                continue;
            }
            // F-09/R13: Always honor the filesystem cleared tombstone even when an older
            // StateDocUpdated entry is present in the journal fold.
            if std::fs::symlink_metadata(run_dir.join("cleared"))
                .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
            {
                cleared_run_ids.insert(name.to_owned());
                restored_by_id.remove(name);
                continue;
            }
            if cleared_run_ids.contains(name) {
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
                || name != manifest.state.run_id.as_str()
            {
                tracing::warn!(path = %manifest_path.display(), "skipping unsupported or mismatched workflow manifest");
                continue;
            }
            // F-09/R13: When both StateDocUpdated and state.json exist, keep the manifest
            // with the higher revision instead of letting stale StateDocUpdated win.
            if let Some(existing) = restored_by_id.get(name)
                && manifest.state.revision <= existing.manifest.state.revision
            {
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
            restored_by_id.insert(
                name.to_owned(),
                crate::session::workflow::store::RestoredWorkflowRun {
                    manifest,
                    script,
                    args,
                    effort,
                },
            );
        }
        Ok(restored_by_id.into_values().collect())
    }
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
        self.transact(info, move |writer| {
            writer.modify_summary(|summary| {
                let required_agent_id = required_agent_id.as_deref();
                let mut live_agent_id = summary
                    .agent_id
                    .as_deref()
                    .and_then(xai_message_delivery_core::AgentId::parse)
                    .map(|id| id.as_str().to_owned());
                if let Some(required_agent_id) = required_agent_id {
                    match live_agent_id.as_deref() {
                        Some(live) if live != required_agent_id => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "persisted agent id does not match the requested agent",
                            ));
                        }
                        Some(_) => {}
                        None => live_agent_id = Some(required_agent_id.to_owned()),
                    }
                }
                let mut identity = mint(live_agent_id.as_deref());
                if let Some(agent_id) = live_agent_id {
                    identity.agent_id = agent_id;
                }
                summary.agent_id = Some(identity.agent_id.clone());
                summary.attempt_id = Some(identity.attempt_id.clone());
                summary.updated_at = chrono::Utc::now();
                Ok(identity)
            })
        })
        .await
    }
    /// Like [`Self::apply_summary_patch`], but returns whether a `generated_title_if_absent` was applied or a manual pin was cleared.
    /// (`reset_title_to_auto` clears the pin; see [`Summary::apply_patch`].)
    async fn apply_summary_patch_reporting(
        &self,
        info: &Info,
        patch: super::summary_write::SummaryPatch,
    ) -> io::Result<bool> {
        self.transact(info, move |writer| {
            writer.modify_summary(|summary| Ok(summary.apply_patch(&patch, chrono::Utc::now())))
        })
        .await
    }
}
fn reject_legacy(dir: &Path) -> io::Result<()> {
    if dir
        .parent()
        .and_then(Path::parent)
        .is_some_and(|p| p.ends_with("sessions"))
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}
fn decode_optional<T: serde::de::DeserializeOwned>(
    reader: &SessionTranscriptReader,
    name: &str,
) -> io::Result<Option<T>> {
    reader
        .bytes(name)
        .filter(|b| !b.trim_ascii().is_empty())
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
fn remove_optional(path: &Path) -> io::Result<()> {
    match fs::remove(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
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
fn next_compaction_segment_index_sync(compaction_dir: &std::path::Path) -> u64 {
    let Ok(entries) = fs::list(compaction_dir) else {
        return 0;
    };
    let mut next = 0u64;
    for path in entries {
        if let Some(n) = path
            .file_name()
            .and_then(|name| name.to_str())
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
        // An existing handle may outlive a change to directory permissions.
        self.create_session_dir_owner_only(info)?;
        let current = info.clone();
        self.transact(info, move |writer| match writer.summary() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut summary = Summary::new(&current, model_id)?;
                summary.sandbox_profile =
                    xai_grok_sandbox::configured_profile_name().map(String::from);

                writer.write(Kind::Metadata, serde_json::to_vec_pretty(&summary)?)?;
                Ok(summary)
            }
            other => other,
        })
        .await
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
        let item = message.clone();
        self.transact(info, move |writer| writer.append(&[item], false))
            .await
            .map_err(super::AppendChatError::NotCommitted)
    }
    async fn append_cwd_switch_commit_aware(
        &self,
        info: &Info,
        message: &ConversationItem,
    ) -> Result<StrictAppendAck, super::AppendCwdSwitchError> {
        let item = message.clone();
        self.transact(info, move |writer| {
            let generation = item
                .working_directory_switch_generation()
                .filter(|g| *g > 0)
                .ok_or(io::ErrorKind::InvalidInput)?;
            if let Some(found) = writer
                .chat()?
                .into_iter()
                .find(|i| i.working_directory_switch_generation() == Some(generation))
            {
                return Ok(StrictAppendAck::AlreadyPresent(found));
            }
            writer.append(&[item], false)?;
            Ok(StrictAppendAck::Appended)
        })
        .await
        .map_err(super::AppendCwdSwitchError::NotCommitted)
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
        self.transact(info, move |writer| {
            writer.modify_summary(|s| super::summary_write::update_wake_start(s, start, &abort))
        })
        .await
    }
    async fn restore_wake_summary(
        &self,
        info: &Info,
        prior: crate::session::persistence::WakeSummaryState,
    ) -> io::Result<()> {
        self.transact(info, move |writer| {
            let snapshot = writer.snapshot()?;
            writer.modify_summary(|s| {
                super::summary_write::restore_wake_fields(
                    s,
                    snapshot.bytes(super::UPDATES_FILE),
                    &prior,
                )
            })
        })
        .await
    }
    async fn write_plan_state(&self, info: &Info, state: &TodoState) -> io::Result<()> {
        let state_json = serde_json::to_vec_pretty(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.sidecar(info, self.plan_file(info), state_json).await
    }
    async fn write_plan_mode_state(
        &self,
        info: &Info,
        state: &crate::session::plan_mode::PlanModeSnapshot,
    ) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.sidecar(info, self.plan_mode_state_file(info), json)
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
        self.sidecar(info, self.signals_file(info), signals_json)
            .await
    }
    async fn read_usage(
        &self,
        info: &Info,
    ) -> io::Result<Option<crate::session::usage_file::SessionUsageFile>> {
        decode_optional(&self.view(info).await?, super::USAGE_FILE)
    }
    async fn write_usage(
        &self,
        info: &Info,
        usage: &crate::session::usage_file::SessionUsageFile,
    ) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(usage)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        self.transact(info, move |w| w.write(Kind::Usage, json))
            .await
    }
    async fn write_announcement_state(
        &self,
        info: &Info,
        state: &crate::session::announcement_state::AnnouncementState,
    ) -> io::Result<()> {
        let json =
            serde_json::to_vec(state).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        self.transact(info, move |w| w.write(Kind::Announcement, json))
            .await
    }
    async fn write_goal_mode_state(
        &self,
        info: &Info,
        state: &crate::session::goal_tracker::GoalOrchestration,
    ) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        self.sidecar(info, self.goal_mode_state_file(info), json)
            .await
    }
    async fn delete_goal_mode_state(&self, info: &Info) -> io::Result<()> {
        let path = self.goal_mode_state_file(info);
        self.transact(info, move |w| {
            w.sync()?;
            remove_optional(&path)
        })
        .await
    }
    async fn write_workflow_run_state(
        &self,
        info: &Info,
        manifest: &crate::session::workflow::store::WorkflowRunManifest,
    ) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(manifest)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let target = self.workflow_run_state_file(info, &manifest.state.run_id)?;

        let manifest = manifest.clone();
        self.transact(info, move |w| {
            w.sync()?;
            let dir = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
            fs::ensure_dir(dir)?;
            match fs::open(&dir.join("cleared")) {
                Ok(_) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            if let Ok(existing) = fs::read(&target, 16 * 1024 * 1024)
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

            fs::publish(&target, &json, true)
        })
        .await
    }
    async fn delete_workflow_run_state(&self, info: &Info, run_id: &str) -> io::Result<()> {
        let target = self.workflow_run_state_file(info, run_id)?;

        self.transact(info, move |w| {
            w.sync()?;
            let dir = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
            fs::ensure_dir(dir)?;
            fs::publish(&dir.join("cleared"), &[], true)?;
            remove_optional(&target)
        })
        .await
    }
    async fn load_session(&self, info: &Info) -> io::Result<PersistedData> {
        let reader = self.view(info).await?;
        Ok(PersistedData {
            summary: reader.summary()?,
            chat_history: reader.chat_history()?,
            plan_state: decode_optional(&reader, super::PLAN_FILE)?,
            plan_mode_state: decode_optional(&reader, super::PLAN_MODE_FILE)?,
            signals: decode_optional(&reader, super::SIGNALS_FILE)?,
            announcement_state: decode_optional(&reader, super::ANNOUNCEMENT_STATE_FILE)?,
            goal_mode_state: decode_optional(&reader, super::GOAL_STATE_FILE)?,
            workflow_runs: self.load_workflow_runs_sync(info, Some(&reader))?,
            updates: reader.updates()?,
            rewind_points: journal_v2::decode_lines(
                reader.bytes("rewind_points.jsonl").unwrap_or_default(),
            )?,
        })
    }
    async fn load_session_without_updates(
        &self,
        info: &Info,
    ) -> io::Result<super::PersistedDataLight> {
        let reader = self.view(info).await?;
        Ok(super::PersistedDataLight {
            summary: reader.summary()?,
            chat_history: reader.chat_history()?,
            plan_state: decode_optional(&reader, super::PLAN_FILE)?,
            plan_mode_state: decode_optional(&reader, super::PLAN_MODE_FILE)?,
            signals: decode_optional(&reader, super::SIGNALS_FILE)?,
            announcement_state: decode_optional(&reader, super::ANNOUNCEMENT_STATE_FILE)?,
            goal_mode_state: decode_optional(&reader, super::GOAL_STATE_FILE)?,
            workflow_runs: self.load_workflow_runs_sync(info, Some(&reader))?,
        })
    }
    async fn load_summary(&self, info: &Info) -> io::Result<Summary> {
        self.view(info).await?.summary()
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

        journal_v2::validate_lookup_id(&info.id.to_string())?;
        reject_legacy(&dir)?;
        if let Err(e) = fs::sync_dir(&dir) {
            return if e.kind() == io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e)
            };
        }
        match tokio::fs::remove_dir_all(&dir).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
    async fn append_rewind_point(&self, info: &Info, point: &RewindPoint) -> io::Result<()> {
        let bytes = super::to_jsonl_bytes(std::slice::from_ref(point))?;
        self.transact(info, move |w| w.write(Kind::RewindPoint, bytes))
            .await
    }
    async fn load_rewind_points(&self, info: &Info) -> io::Result<Vec<RewindPoint>> {
        journal_v2::decode_lines(
            self.view(info)
                .await?
                .bytes("rewind_points.jsonl")
                .unwrap_or_default(),
        )
    }
    async fn truncate_rewind_points_from(&self, info: &Info, from_index: usize) -> io::Result<()> {
        self.transact(info, move |w| {
            let points: Vec<RewindPoint> = journal_v2::decode_lines(
                w.snapshot()?
                    .bytes("rewind_points.jsonl")
                    .unwrap_or_default(),
            )?;
            let filtered: Vec<RewindPoint> = points
                .into_iter()
                .filter(|p| p.prompt_index < from_index)
                .collect();
            w.write(Kind::Rewind, super::to_jsonl_bytes(&filtered)?)
        })
        .await
    }
    async fn merge_rewind_points_from(&self, info: &Info, target_index: usize) -> io::Result<()> {
        self.transact(info, move |w| {
            let points: Vec<RewindPoint> = journal_v2::decode_lines(
                w.snapshot()?
                    .bytes("rewind_points.jsonl")
                    .unwrap_or_default(),
            )?;
            let merged = xai_grok_workspace::session::file_state::merge_rewind_points_from(
                points,
                target_index,
            );
            w.write(Kind::Rewind, super::to_jsonl_bytes(&merged)?)
        })
        .await
    }
    async fn sync_session_files_selected(
        &self,
        info: &Info,
        files: super::SessionFileSet,
    ) -> io::Result<()> {
        #[cfg(test)]
        let probe = self.session_sync_probe.clone();
        #[cfg(not(test))]
        let _ = files;
        self.transact(info, move |w| {
            #[cfg(test)]
            if let Some(probe) = probe {
                probe(files)?
            }
            w.sync()
        })
        .await
    }
    async fn record_receipt(&self, info: &Info, id: String, bytes: Vec<u8>) -> io::Result<()> {
        self.transact(info, move |w| w.record_receipt(&id, bytes).map(drop))
            .await
    }
    async fn put_cas_blob(
        &self,
        info: &Info,
        bytes: Vec<u8>,
    ) -> io::Result<xai_grok_session_kernel::frame::Blake3Hash> {
        self.transact(info, move |w| w.put_cas_blob(&bytes)).await
    }
    async fn get_cas_blob(
        &self,
        info: &Info,
        hash: xai_grok_session_kernel::frame::Blake3Hash,
    ) -> io::Result<Vec<u8>> {
        self.transact(info, move |w| w.get_cas_blob(&hash)).await
    }
    async fn resolve_step_payload(
        &self,
        info: &Info,
        payload: xai_grok_session_kernel::frame::Payload,
    ) -> io::Result<Vec<u8>> {
        self.transact(info, move |w| w.resolve_step_payload(&payload))
            .await
    }
    async fn append_step_frame(
        &self,
        info: &Info,
        class: xai_grok_session_kernel::frame::FrameClass,
        entry: xai_grok_session_kernel::frame::JournalEntryKind,
        max_crash_restarts: u8,
    ) -> io::Result<xai_grok_session_kernel::step_fold::StepFoldState> {
        self.transact(info, move |w| {
            w.append_step_frame(class, entry, max_crash_restarts)
        })
        .await
    }
    async fn step_fold_state(
        &self,
        info: &Info,
    ) -> io::Result<xai_grok_session_kernel::step_fold::StepFoldState> {
        self.transact(info, |w| Ok(w.step_state())).await
    }
    async fn publish_output(
        &self,
        info: &Info,
        reference: String,
        bytes: Vec<u8>,
        current: Box<dyn Fn() -> bool + Send + Sync>,
    ) -> io::Result<()> {
        self.transact(info, move |w| w.publish_output(reference, bytes, current))
            .await
    }
    async fn record_attempt(
        &self,
        info: &Info,
        items: Vec<ConversationItem>,
        fence: xai_chat_state::persistence::AttemptFence,
    ) -> io::Result<()> {
        self.transact(info, move |w| w.append_guarded(&items, true, fence))
            .await
    }
    async fn publish_compaction(
        &self,
        info: &Info,
        expected: xai_chat_state::CompactionSnapshot,
        commit: xai_chat_state::persistence::CompactionCommit,
    ) -> io::Result<()> {
        self.transact(info, move |w| w.publish_compaction(&expected, commit))
            .await
    }
    async fn checked_replace(
        &self,
        info: &Info,
        expected: xai_chat_state::CompactionSnapshot,
        items: Vec<ConversationItem>,
        target: Option<usize>,
    ) -> io::Result<()> {
        self.transact(info, move |w| w.replace(&items, Some(&expected), target))
            .await
    }
    async fn replace_chat_history(
        &self,
        info: &Info,
        messages: &[ConversationItem],
    ) -> io::Result<()> {
        let items = messages.to_vec();
        self.transact(info, move |w| w.replace(&items, None, None))
            .await
    }
    async fn sync_and_pin(&self, info: &Info) -> io::Result<SessionTranscriptReader> {
        self.transact(info, |w| w.snapshot()).await
    }
    async fn close_writer(&self, info: &Info) -> io::Result<()> {
        let handle = self
            .writers
            .lock()
            .map_err(|_| io::Error::other("session writer unavailable"))?
            .remove(&self.session_dir(info));
        if let Some(handle) = handle {
            tokio::task::spawn_blocking(move || {
                handle
                    .lock()
                    .map_err(|_| io::Error::other("journal unavailable"))?
                    .close()
            })
            .await
            .map_err(io::Error::other)??;
        }
        Ok(())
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

        let bytes = super::to_jsonl_bytes(std::slice::from_ref(entry))?;
        self.transact(info, move |w| {
            w.sync()?;
            let mut current = match fs::read(&path, 64 * 1024 * 1024) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                other => other?,
            };
            current.extend(bytes);
            fs::publish(&path, &current, true)
        })
        .await
    }
    async fn append_btw(
        &self,
        info: &Info,
        entry: &crate::session::persistence::BtwEntry,
    ) -> io::Result<()> {
        let bytes = super::to_jsonl_bytes(std::slice::from_ref(entry))?;
        self.transact(info, move |w| w.write(Kind::Btw, bytes))
            .await
    }
    async fn write_compaction_checkpoint(
        &self,
        info: &Info,
        checkpoint: &crate::extensions::notification::CompactionCheckpointFile,
    ) -> io::Result<()> {
        let id = uuid::Uuid::parse_str(&checkpoint.checkpoint_id.to_string())
            .map_err(io::Error::other)?;
        let bytes = serde_json::to_vec_pretty(checkpoint)?;
        self.transact(info, move |w| {
            w.write(Kind::Checkpoint(*id.as_bytes()), bytes)
        })
        .await
    }
    async fn write_compaction_request(
        &self,
        info: &Info,
        request: &crate::extensions::notification::CompactionRequestFile,
    ) -> io::Result<()> {
        let dir = self.session_dir(info).join("compaction_requests");

        let path = dir.join(format!("{}.json", request.request_id));
        let bytes = serde_json::to_vec_pretty(request)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.sidecar(info, path, bytes).await
    }
    async fn write_recap_request(
        &self,
        info: &Info,
        request: &crate::extensions::notification::RecapRequestFile,
    ) -> io::Result<()> {
        let dir = self.session_dir(info).join("recap_requests");

        let path = dir.join(format!("{}.json", request.request_id));
        let bytes = serde_json::to_vec_pretty(request)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.sidecar(info, path, bytes).await
    }
    async fn write_compaction_segment(
        &self,
        info: &Info,
        segment: &crate::extensions::notification::CompactionSegmentFile,
    ) -> io::Result<()> {
        use xai_compaction_transcript::{
            COMPACTION_DIR, INDEX_FILE, INDEX_HEADER, extract_keywords, render_index_row,
            render_segment_md, segment_filename,
        };
        let base = self.session_dir(info).join(COMPACTION_DIR);
        let segment = segment.clone();
        self.transact(info, move |w| {
            w.sync()?;
            fs::ensure_dir(&base)?;
            let index = next_compaction_segment_index_sync(&base);
            let md = render_segment_md(
                &segment.items,
                &segment.summary,
                index,
                segment.detail,
                &segment.timestamp,
            );

            fs::publish(&base.join(segment_filename(index)), md.as_bytes(), false)?;
            let path = base.join(INDEX_FILE);
            let mut contents = match fs::read(&path, 64 * 1024 * 1024) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => INDEX_HEADER.as_bytes().to_vec(),
                other => other?,
            };
            let keywords = extract_keywords(&segment.summary);
            let row = render_index_row(index, segment.items.len(), md.len(), &keywords);

            contents.extend(row.as_bytes());
            fs::publish(&path, &contents, true)
        })
        .await
    }
    async fn read_compaction_checkpoint(
        &self,
        info: &Info,
        checkpoint_file: &str,
    ) -> io::Result<crate::extensions::notification::CompactionCheckpointFile> {
        let view = self.view(info).await?;
        let bytes = view.bytes(checkpoint_file).ok_or(io::ErrorKind::NotFound)?;
        serde_json::from_slice(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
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
        .any(|head| line.starts_with(head))
}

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
                .or_else(|e| serde_json::from_value::<ConversationItem>(raw.clone()).map_err(|_| e))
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

pub(super) fn legacy_items(bytes: &[u8], version: u8) -> io::Result<Vec<ConversationItem>> {
    let parsed = parse_chat_history_lines(bytes, version);
    if parsed.dropped_discovery_lines > 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete discovery row",
        ));
    }
    if parsed.skipped_lines != 0
        || parsed.stripped != 0
        || parsed.upgraded_reasoning_count + parsed.upgraded_btc_count != 0
    {
        tracing::warn!(skipped=parsed.skipped_lines, stripped=parsed.stripped, first=?parsed.first_skipped,"normalized legacy session in memory");
    }
    Ok(parsed.items)
}
#[cfg(test)]
mod durable_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod worktree_heal_tests;
