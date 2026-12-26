use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use xai_grok_sampling_types::ReasoningEffort;

use crate::session::persistence::{PersistenceMsg, store_actor};
use crate::session::script_replay_host::SessionScriptReplayHost;

use super::tracker::WorkflowRunState;

pub(crate) const WORKFLOW_RUN_MANIFEST_VERSION: u8 = 4;
pub(crate) const WORKFLOW_STATE_DOC_VERSION: u8 = 1;
pub(crate) const MAX_RESTORED_WORKFLOW_RUNS: usize = 128;
pub(crate) const MAX_WORKFLOW_MANIFEST_BYTES: u64 = 512 * 1024;
pub(crate) const MAX_WORKFLOW_ARGS_BYTES: u64 = 1024 * 1024;
pub(crate) const MAX_WORKFLOW_EFFORT_BYTES: u64 = 1024;

pub(crate) fn workflow_state_doc_key(run_id: &str) -> String {
    format!("workflow:{run_id}")
}

/// Immutable Layer 4A `StateDocUpdated` payload for `workflow:<run_id>` referencing
/// CAS-persisted script and args blobs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WorkflowStateDoc {
    pub version: u8,
    pub manifest: WorkflowRunManifest,
    pub script_blob: xai_grok_session_kernel::frame::Blake3Hash,
    pub args_blob: xai_grok_session_kernel::frame::Blake3Hash,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub cleared: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRunManifest {
    pub version: u8,
    pub state: WorkflowRunState,
    pub script_revision: u32,
}

#[derive(Debug, Clone)]
pub struct RestoredWorkflowRun {
    pub manifest: WorkflowRunManifest,
    pub script: String,
    pub args: serde_json::Value,
    pub effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone)]
struct RunSource {
    script: String,
    args: serde_json::Value,
    effort: Option<ReasoningEffort>,
    revision: u32,
    script_blob: xai_grok_session_kernel::frame::Blake3Hash,
    args_blob: xai_grok_session_kernel::frame::Blake3Hash,
}

enum StateDocJob {
    PutBlobs {
        script_bytes: Vec<u8>,
        args_bytes: Vec<u8>,
    },
    UpdateDoc {
        doc_key: String,
        bytes: Vec<u8>,
    },
    PersistDurable {
        script_bytes: Vec<u8>,
        args_bytes: Vec<u8>,
        doc_key: String,
        bytes: Vec<u8>,
        reply: tokio::sync::oneshot::Sender<io::Result<()>>,
    },
    #[cfg(test)]
    Flush(tokio::sync::oneshot::Sender<()>),
}

#[derive(Debug, Clone)]
pub(crate) struct WorkflowRunStore {
    session_dir: Option<PathBuf>,
    persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
    step_replay_host: Option<SessionScriptReplayHost>,
    sources: Arc<parking_lot::Mutex<HashMap<String, RunSource>>>,
    state_doc_queue: Arc<parking_lot::Mutex<Option<mpsc::UnboundedSender<StateDocJob>>>>,
}

impl WorkflowRunStore {
    pub(crate) fn new(
        session_dir: Option<PathBuf>,
        persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
    ) -> Self {
        Self {
            session_dir,
            persistence_tx,
            step_replay_host: None,
            sources: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            state_doc_queue: Arc::new(parking_lot::Mutex::new(None)),
        }
    }

    pub(crate) fn with_replay_host(
        session_dir: Option<PathBuf>,
        persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
    ) -> Self {
        let host = SessionScriptReplayHost::new(persistence_tx.clone());
        Self {
            session_dir,
            persistence_tx,
            step_replay_host: Some(host),
            sources: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            state_doc_queue: Arc::new(parking_lot::Mutex::new(None)),
        }
    }

    /// Enqueue a Layer 4A CAS/StateDoc write onto a single per-store FIFO worker so
    /// `PutBlobs` always precedes `UpdateDoc` and monotonic `StateDocUpdated` revisions
    /// never race or drop updates.
    fn enqueue_state_doc_job(&self, mut job: StateDocJob) {
        let Some(host) = self.replay_host() else {
            return;
        };
        let mut slot = self.state_doc_queue.lock();
        if let Some(tx) = slot.as_ref() {
            match tx.send(job) {
                Ok(()) => return,
                Err(mpsc::error::SendError(returned)) => {
                    job = returned;
                }
            }
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<StateDocJob>();
        let _ = tx.send(job);
        *slot = Some(tx);
        drop(slot);
        handle.spawn(async move {
            while let Some(next) = rx.recv().await {
                match next {
                    StateDocJob::PutBlobs {
                        script_bytes,
                        args_bytes,
                    } => {
                        let _ = host.put_blob(&script_bytes).await;
                        let _ = host.put_blob(&args_bytes).await;
                    }
                    StateDocJob::UpdateDoc { doc_key, bytes } => {
                        let _ = host.update_state_doc(doc_key, &bytes).await;
                    }
                    StateDocJob::PersistDurable {
                        script_bytes,
                        args_bytes,
                        doc_key,
                        bytes,
                        reply,
                    } => {
                        let res = async {
                            let _ = host
                                .put_blob(&script_bytes)
                                .await
                                .map_err(io::Error::other)?;
                            let _ = host
                                .put_blob(&args_bytes)
                                .await
                                .map_err(io::Error::other)?;
                            host.update_state_doc(doc_key, &bytes)
                                .await
                                .map_err(io::Error::other)?;
                            Ok(())
                        }
                        .await;
                        let _ = reply.send(res);
                    }
                    #[cfg(test)]
                    StateDocJob::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
    }

    pub(crate) fn from_restored(
        session_dir: Option<PathBuf>,
        persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
        restored: Vec<RestoredWorkflowRun>,
    ) -> (Self, Vec<WorkflowRunState>) {
        let store = Self::with_replay_host(session_dir, persistence_tx);
        let mut states = Vec::with_capacity(restored.len());
        let mut restored: Vec<(RestoredWorkflowRun, usize)> = restored
            .into_iter()
            .enumerate()
            .map(|(i, run)| (run, i))
            .collect();
        restored.sort_by(|(a, ai), (b, bi)| {
            let at = a
                .manifest
                .state
                .history
                .first()
                .map(|event| event.at.as_str())
                .unwrap_or("");
            let bt = b
                .manifest
                .state
                .history
                .first()
                .map(|event| event.at.as_str())
                .unwrap_or("");
            at.cmp(bt).then(ai.cmp(bi))
        });
        {
            let mut sources = store.sources.lock();
            for (run, _) in restored {
                let run_id = run.manifest.state.run_id.clone();
                let script_blob = *blake3::hash(run.script.as_bytes()).as_bytes();
                let args_bytes = serde_json::to_vec_pretty(&run.args).unwrap_or_default();
                let args_blob = *blake3::hash(&args_bytes).as_bytes();
                sources.insert(
                    run_id,
                    RunSource {
                        script: run.script,
                        args: run.args,
                        effort: run.effort,
                        revision: run.manifest.script_revision,
                        script_blob,
                        args_blob,
                    },
                );
                let mut state = run.manifest.state;
                if run.manifest.version < WORKFLOW_RUN_MANIFEST_VERSION
                    || state.agent_budget.is_none()
                {
                    state.status = super::tracker::WorkflowRunStatus::Interrupted;
                    state.pause_message = Some(
                        "this workflow predates agent-count accounting and cannot be resumed; start a new run"
                            .to_string(),
                    );
                    state.agent_budget = None;
                    state.agents_used = 0;
                    state.token_leases.clear();
                    state.agent_usage_incomplete = true;
                }
                states.push(state);
            }
        }
        (store, states)
    }

    pub(crate) fn register(
        &self,
        run_id: &str,
        script: &str,
        args: &serde_json::Value,
        effort: Option<ReasoningEffort>,
    ) -> io::Result<()> {
        validate_run_id(run_id)?;
        if self.sources.lock().contains_key(run_id) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("workflow source already registered: {run_id}"),
            ));
        }

        let args_json = serde_json::to_vec_pretty(args).map_err(io::Error::other)?;
        let script_blob = *blake3::hash(script.as_bytes()).as_bytes();
        let args_blob = *blake3::hash(&args_json).as_bytes();

        // Persist immutable script and args blobs into SessionStoreActor CAS in strict FIFO order
        // before any `StateDocUpdated` referencing these hashes.
        if self.step_replay_host.is_some() {
            self.enqueue_state_doc_job(StateDocJob::PutBlobs {
                script_bytes: script.as_bytes().to_vec(),
                args_bytes: args_json.clone(),
            });
        }

        if let Some(run_dir) = self.run_dir(run_id) {
            let scripts_dir = run_dir.join("scripts");
            std::fs::create_dir_all(&scripts_dir)?;
            atomic_write_new(&run_dir.join("args.json"), &args_json)?;
            if let Some(effort) = effort {
                atomic_write_new(&run_dir.join("effort"), effort.as_ref().as_bytes())?;
            }
            atomic_write_new(&script_revision_path(&run_dir, 0), script.as_bytes())?;
            atomic_write_replace(&run_dir.join("script.rhai"), script.as_bytes())?;
        }

        self.sources.lock().insert(
            run_id.to_owned(),
            RunSource {
                script: script.to_owned(),
                args: args.clone(),
                effort,
                revision: 0,
                script_blob,
                args_blob,
            },
        );
        Ok(())
    }

    pub(crate) fn replay_host(&self) -> Option<SessionScriptReplayHost> {
        self.step_replay_host.clone()
    }

    fn state_doc_for(&self, state: &WorkflowRunState, cleared: bool) -> Option<WorkflowStateDoc> {
        let sources = self.sources.lock();
        let source = sources.get(&state.run_id)?;
        Some(WorkflowStateDoc {
            version: WORKFLOW_STATE_DOC_VERSION,
            manifest: WorkflowRunManifest {
                version: WORKFLOW_RUN_MANIFEST_VERSION,
                state: state.clone(),
                script_revision: source.revision,
            },
            script_blob: source.script_blob,
            args_blob: source.args_blob,
            effort: source.effort,
            cleared,
        })
    }

    fn enqueue_state_doc_update(&self, state: &WorkflowRunState, cleared: bool) {
        if self.step_replay_host.is_none() {
            return;
        }
        let Some(doc) = self.state_doc_for(state, cleared) else {
            return;
        };
        let Ok(bytes) = serde_json::to_vec(&doc) else {
            return;
        };
        let doc_key = workflow_state_doc_key(&state.run_id);
        self.enqueue_state_doc_job(StateDocJob::UpdateDoc { doc_key, bytes });
    }

    /// Durably persist script bytes, args bytes, and `StateDocUpdated { doc_key: "workflow:<run_id>" }`
    /// into `SessionStoreActor` CAS + Layer 4A journal.
    pub(crate) async fn persist_state_doc_durable(&self, state: &WorkflowRunState) -> io::Result<()> {
        if self.step_replay_host.is_none() {
            return Ok(());
        }
        let (script_bytes, args_bytes, doc) = {
            let sources = self.sources.lock();
            let source = sources.get(&state.run_id).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "workflow state has no registered resume source",
                )
            })?;
            let script_bytes = source.script.as_bytes().to_vec();
            let args_bytes = serde_json::to_vec_pretty(&source.args).map_err(io::Error::other)?;
            let script_blob = *blake3::hash(&script_bytes).as_bytes();
            let args_blob = *blake3::hash(&args_bytes).as_bytes();
            let doc = WorkflowStateDoc {
                version: WORKFLOW_STATE_DOC_VERSION,
                manifest: WorkflowRunManifest {
                    version: WORKFLOW_RUN_MANIFEST_VERSION,
                    state: state.clone(),
                    script_revision: source.revision,
                },
                script_blob,
                args_blob,
                effort: source.effort,
                cleared: false,
            };
            (script_bytes, args_bytes, doc)
        };
        let bytes = serde_json::to_vec(&doc).map_err(io::Error::other)?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.enqueue_state_doc_job(StateDocJob::PersistDurable {
            script_bytes,
            args_bytes,
            doc_key: workflow_state_doc_key(&state.run_id),
            bytes,
            reply: reply_tx,
        });
        reply_rx
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "workflow state doc worker closed"))?
    }

    fn manifest_for(&self, state: &WorkflowRunState) -> Option<WorkflowRunManifest> {
        let revision = self
            .sources
            .lock()
            .get(&state.run_id)
            .map(|source| source.revision)?;
        Some(WorkflowRunManifest {
            version: WORKFLOW_RUN_MANIFEST_VERSION,
            state: state.clone(),
            script_revision: revision,
        })
    }

    pub(crate) fn persist_now(&self, state: &WorkflowRunState) -> io::Result<()> {
        let Some(manifest) = self.manifest_for(state) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "workflow state has no registered resume source",
            ));
        };
        self.enqueue_state_doc_update(state, false);
        let Some(run_dir) = self.run_dir(&state.run_id) else {
            return Ok(());
        };
        let json = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
        atomic_write_replace(&run_dir.join("state.json"), &json)
    }

    pub(crate) fn persist(&self, state: &WorkflowRunState) -> io::Result<()> {
        let manifest = self.manifest_for(state).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "workflow state has no registered resume source",
            )
        })?;
        self.enqueue_state_doc_update(state, false);
        self.persistence_tx
            .send(PersistenceMsg::WorkflowRunState(manifest))
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "workflow persistence channel closed",
                )
            })
    }

    pub(crate) async fn persist_ack(&self, state: &WorkflowRunState) -> io::Result<()> {
        let manifest = self.manifest_for(state).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "workflow state has no registered resume source",
            )
        })?;
        if let Err(error) = self.persist_state_doc_durable(state).await {
            tracing::debug!(run_id = %state.run_id, %error, "workflow state doc update deferred");
        }
        let (respond_to, response) = oneshot::channel();
        self.persistence_tx
            .send(PersistenceMsg::WorkflowRunStateAndAck {
                manifest,
                respond_to,
            })
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "workflow persistence channel closed",
                )
            })?;
        response.await.map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "workflow persistence actor dropped acknowledgement",
            )
        })?
    }

    pub(crate) fn remove(&self, run_id: &str) {
        if let Some(source) = self.sources.lock().remove(run_id) {
            let cleared_doc = WorkflowStateDoc {
                version: WORKFLOW_STATE_DOC_VERSION,
                manifest: WorkflowRunManifest {
                    version: WORKFLOW_RUN_MANIFEST_VERSION,
                    state: WorkflowRunState {
                        run_id: run_id.to_owned(),
                        revision: 0,
                        name: String::new(),
                        objective: String::new(),
                        status: super::tracker::WorkflowRunStatus::Interrupted,
                        phases: Vec::new(),
                        current_phase: None,
                        agent_budget: None,
                        agents_used: 0,
                        token_leases: Vec::new(),
                        agent_usage_incomplete: false,
                        elapsed_ms_floor: 0,
                        pause_message: None,
                        history: Vec::new(),
                        journal_path: None,
                        result_summary: None,
                        agents: Vec::new(),
                    },
                    script_revision: source.revision,
                },
                script_blob: source.script_blob,
                args_blob: source.args_blob,
                effort: source.effort,
                cleared: true,
            };
            if self.step_replay_host.is_some()
                && let Ok(bytes) = serde_json::to_vec(&cleared_doc)
            {
                let doc_key = workflow_state_doc_key(run_id);
                self.enqueue_state_doc_job(StateDocJob::UpdateDoc { doc_key, bytes });
            }
        }
        if let Some(run_dir) = self.run_dir(run_id) {
            if let Err(error) = atomic_write_replace(&run_dir.join("cleared"), b"") {
                tracing::warn!(run_id, %error, "failed to tombstone cleared workflow run");
            }
            if let Err(error) = std::fs::remove_file(run_dir.join("state.json"))
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(run_id, %error, "failed to remove workflow manifest during clear");
            }
        }
        if self
            .persistence_tx
            .send(PersistenceMsg::DeleteWorkflowRunState(run_id.to_owned()))
            .is_err()
        {
            tracing::warn!(run_id, "workflow persistence channel closed during clear");
        }
    }

    pub(crate) fn script_for(&self, run_id: &str) -> Option<String> {
        self.sources
            .lock()
            .get(run_id)
            .map(|source| source.script.clone())
    }

    pub(crate) fn args_for(&self, run_id: &str) -> Option<serde_json::Value> {
        self.sources
            .lock()
            .get(run_id)
            .map(|source| source.args.clone())
    }

    pub(crate) fn effort_for(&self, run_id: &str) -> Option<ReasoningEffort> {
        self.sources
            .lock()
            .get(run_id)
            .and_then(|source| source.effort)
    }

    pub(crate) fn script_copy_path(&self, run_id: &str) -> Option<PathBuf> {
        validate_run_id(run_id).ok()?;
        self.sources.lock().contains_key(run_id).then_some(())?;
        Some(self.run_dir(run_id)?.join("script.rhai"))
    }

    fn run_dir(&self, run_id: &str) -> Option<PathBuf> {
        self.session_dir
            .as_ref()
            .map(|dir| dir.join("workflows").join(run_id))
    }
}

pub(crate) fn validate_run_id(run_id: &str) -> io::Result<()> {
    if run_id.is_empty()
        || !run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid workflow run id",
        ));
    }
    Ok(())
}

pub(crate) fn script_revision_path(run_dir: &Path, revision: u32) -> PathBuf {
    run_dir.join("scripts").join(format!("{revision:04}.rhai"))
}

pub(crate) fn read_bounded_nofollow(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    read_bounded_nofollow_file(path, limit).map(|(bytes, _)| bytes)
}

/// `read_bounded_nofollow`, also returning the handle the bytes were read from.
pub(crate) fn read_bounded_nofollow_file(
    path: &Path,
    limit: u64,
) -> io::Result<(Vec<u8>, std::fs::File)> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "workflow artifact is not a regular file: {}",
                path.display()
            ),
        ));
    }
    if metadata.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "workflow artifact exceeds {limit} bytes: {}",
                path.display()
            ),
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || opened.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("workflow artifact changed during open: {}", path.display()),
        ));
    }
    let mut bytes = Vec::with_capacity(opened.len() as usize);
    (&file).take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "workflow artifact exceeds {limit} bytes: {}",
                path.display()
            ),
        ));
    }
    Ok((bytes, file))
}

fn atomic_write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("immutable workflow file already exists: {}", path.display()),
        ));
    }
    atomic_write(path, bytes, false)
}

fn atomic_write_replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write(path, bytes, true)
}

fn atomic_write(path: &Path, bytes: &[u8], replace: bool) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "workflow path has no parent")
    })?;
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "workflow path is not UTF-8"))?;
    let tmp = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::now_v7().simple()
    ));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if !replace && path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("immutable workflow file already exists: {}", path.display()),
            ));
        }
        #[cfg(windows)]
        if replace {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::workflow::tracker::WorkflowTracker;

    #[test]
    fn script_and_args_are_immutable() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let store = WorkflowRunStore::new(Some(dir.path().to_path_buf()), tx);
        let args = serde_json::json!({"objective": "ship"});

        store
            .register("wf_1", "complete(1);", &args, Some(ReasoningEffort::High))
            .unwrap();
        std::fs::write(
            dir.path().join("workflows/wf_1/script.rhai"),
            "complete(2);",
        )
        .unwrap();

        let run_dir = dir.path().join("workflows/wf_1");
        assert_eq!(
            std::fs::read_to_string(run_dir.join("scripts/0000.rhai")).unwrap(),
            "complete(1);"
        );
        assert!(!run_dir.join("scripts/0001.rhai").exists());
        assert_eq!(store.script_for("wf_1").as_deref(), Some("complete(1);"));
        assert_eq!(store.args_for("wf_1"), Some(args));
        assert_eq!(store.effort_for("wf_1"), Some(ReasoningEffort::High));
        assert_eq!(
            std::fs::read_to_string(run_dir.join("effort")).unwrap(),
            "high"
        );
    }

    #[test]
    fn register_serializes_canonical_effort() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let store = WorkflowRunStore::new(Some(dir.path().to_path_buf()), tx);

        store
            .register(
                "wf_xhigh",
                "complete(1);",
                &serde_json::json!({}),
                Some(ReasoningEffort::Xhigh),
            )
            .unwrap();
        assert_eq!(store.effort_for("wf_xhigh"), Some(ReasoningEffort::Xhigh));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("workflows/wf_xhigh/effort")).unwrap(),
            "xhigh"
        );
    }

    #[tokio::test]
    async fn acknowledged_persist_returns_storage_failure() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let store = WorkflowRunStore::new(None, tx);
        store
            .register("wf_1", "complete(1);", &serde_json::json!({}), None)
            .unwrap();
        let state = WorkflowTracker::default().start_run(
            "wf_1".into(),
            "demo".into(),
            "objective".into(),
            Vec::new(),
            None,
            None,
        );
        let writer = tokio::spawn(async move {
            let Some(PersistenceMsg::WorkflowRunStateAndAck { respond_to, .. }) = rx.recv().await
            else {
                panic!("expected acknowledged workflow manifest");
            };
            let _ = respond_to.send(Err(io::Error::other("disk full")));
        });

        assert_eq!(
            store.persist_ack(&state).await.unwrap_err().to_string(),
            "disk full"
        );
        writer.await.unwrap();
    }

    #[test]
    fn output_budget_manifest_is_interrupted_after_total_budget_upgrade() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let state = WorkflowTracker::default().start_run(
            "wf_legacy".into(),
            "demo".into(),
            "objective".into(),
            Vec::new(),
            Some(1_000),
            None,
        );
        let restored = RestoredWorkflowRun {
            manifest: WorkflowRunManifest {
                version: WORKFLOW_RUN_MANIFEST_VERSION - 1,
                state,
                script_revision: 0,
            },
            script: "complete(1);".into(),
            args: serde_json::json!({}),
            effort: None,
        };

        let (_store, states) = WorkflowRunStore::from_restored(None, tx, vec![restored]);
        let Some(state) = states.first() else {
            panic!("expected a restored workflow state: {states:?}");
        };
        assert_eq!(
            state.status,
            crate::session::workflow::tracker::WorkflowRunStatus::Interrupted
        );
        assert_eq!(state.agent_budget, None);
        assert!(state.agent_usage_incomplete);
        assert!(
            state
                .pause_message
                .as_deref()
                .is_some_and(|message| message.contains("predates agent-count accounting"))
        );
    }

    #[tokio::test]
    async fn rapid_register_and_persist_updates_serialize_monotonic_state_doc_revisions_without_races()
    {
        use crate::session::persistence::store_actor::tests::test_store;

        let (_home, handle, _chat, dir) = test_store().await;
        let store = WorkflowRunStore::with_replay_host(Some(dir.clone()), handle.tx.clone());
        let script = "complete(42);";
        let args = serde_json::json!({"mode": "fast"});
        store.register("wf_fifo", script, &args, None).unwrap();

        let mut tracker = WorkflowTracker::default();
        let mut state = tracker.start_run(
            "wf_fifo".into(),
            "fifo".into(),
            "obj".into(),
            Vec::new(),
            Some(10),
            None,
        );
        for step in 1..=10u64 {
            state.agents_used = step;
            store.persist(&state).unwrap();
        }
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        store.enqueue_state_doc_job(StateDocJob::Flush(done_tx));
        done_rx.await.unwrap();

        let host = store.replay_host().unwrap();
        let (revision, doc_bytes) = host
            .read_state_doc("workflow:wf_fifo")
            .await
            .unwrap()
            .expect("workflow state doc must be persisted");
        assert_eq!(
            revision, 10,
            "all 10 rapid persist calls must commit strictly monotonically without revision collisions"
        );
        let doc: WorkflowStateDoc = serde_json::from_slice(&doc_bytes).unwrap();
        assert_eq!(doc.manifest.state.agents_used, 10);
        // Script and args blobs must already exist in CAS before StateDocUpdated landed.
        assert_eq!(host.get_blob(doc.script_blob).await.unwrap(), script.as_bytes());
        let restored_args: serde_json::Value =
            serde_json::from_slice(&host.get_blob(doc.args_blob).await.unwrap()).unwrap();
        assert_eq!(restored_args, args);
    }

    #[tokio::test]
    async fn from_restored_hashes_pretty_args_matching_cas_and_survives_resume_restart() {
        use crate::session::persistence::store_actor::tests::test_store;

        let (_home, handle, _chat, dir) = test_store().await;
        let store1 = WorkflowRunStore::with_replay_host(Some(dir.clone()), handle.tx.clone());
        let script = "complete(args.env);";
        let args = serde_json::json!({"env": "staging", "retries": 2});
        assert_ne!(
            serde_json::to_vec(&args).unwrap(),
            serde_json::to_vec_pretty(&args).unwrap(),
            "test args must distinguish compact vs pretty JSON"
        );
        store1.register("wf_restore", script, &args, None).unwrap();

        let mut tracker = WorkflowTracker::default();
        let mut state = tracker.start_run(
            "wf_restore".into(),
            "restore".into(),
            "obj".into(),
            Vec::new(),
            Some(5),
            None,
        );
        store1.persist_state_doc_durable(&state).await.unwrap();

        let host = store1.replay_host().unwrap();
        let (_, doc1_bytes) = host
            .read_state_doc("workflow:wf_restore")
            .await
            .unwrap()
            .expect("initial workflow state doc");
        let doc1: WorkflowStateDoc = serde_json::from_slice(&doc1_bytes).unwrap();
        let expected_pretty_hash = *blake3::hash(&serde_json::to_vec_pretty(&args).unwrap()).as_bytes();
        assert_eq!(doc1.args_blob, expected_pretty_hash);

        // Simulate session restore into a fresh WorkflowRunStore and resumed state persistence.
        let restored_run = RestoredWorkflowRun {
            manifest: doc1.manifest.clone(),
            script: script.to_owned(),
            args: args.clone(),
            effort: doc1.effort,
        };
        let (store2, _) =
            WorkflowRunStore::from_restored(Some(dir.clone()), handle.tx.clone(), vec![restored_run]);
        state.agents_used = 3;
        store2.persist(&state).unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        store2.enqueue_state_doc_job(StateDocJob::Flush(done_tx));
        done_rx.await.unwrap();

        let (_, doc2_bytes) = host
            .read_state_doc("workflow:wf_restore")
            .await
            .unwrap()
            .expect("resumed workflow state doc");
        let doc2: WorkflowStateDoc = serde_json::from_slice(&doc2_bytes).unwrap();
        assert_eq!(
            doc2.args_blob, expected_pretty_hash,
            "from_restored must hash pretty JSON matching CAS blob"
        );
        assert_eq!(doc2.manifest.state.agents_used, 3);
        let blob_bytes = host
            .get_blob(doc2.args_blob)
            .await
            .expect("args_blob from restored run must resolve in CAS without NotFound");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&blob_bytes).unwrap(),
            args
        );

        // Also verify durable persist keeps matching hash.
        state.agents_used = 4;
        store2.persist_state_doc_durable(&state).await.unwrap();
        let (_, doc3_bytes) = host
            .read_state_doc("workflow:wf_restore")
            .await
            .unwrap()
            .expect("durable resumed state doc");
        let doc3: WorkflowStateDoc = serde_json::from_slice(&doc3_bytes).unwrap();
        assert_eq!(doc3.args_blob, expected_pretty_hash);
        assert!(host.get_blob(doc3.args_blob).await.is_ok());
    }

    #[tokio::test]
    async fn remove_serializes_through_fifo_queue_after_pending_updates_without_resurrection() {
        use crate::session::persistence::store_actor::tests::test_store;

        let (_home, handle, _chat, dir) = test_store().await;
        let store = WorkflowRunStore::with_replay_host(Some(dir.clone()), handle.tx.clone());
        let script = "complete(1);";
        let args = serde_json::json!({"env": "prod"});
        store.register("wf_clear", script, &args, None).unwrap();

        let mut tracker = WorkflowTracker::default();
        let mut state = tracker.start_run(
            "wf_clear".into(),
            "clear".into(),
            "obj".into(),
            Vec::new(),
            Some(10),
            None,
        );
        for step in 1..=8u64 {
            state.agents_used = step;
            store.persist(&state).unwrap();
        }
        // Immediately remove without waiting for queued persists to finish.
        store.remove("wf_clear");

        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        store.enqueue_state_doc_job(StateDocJob::Flush(done_tx));
        done_rx.await.unwrap();

        let host = store.replay_host().unwrap();
        let (revision, doc_bytes) = host
            .read_state_doc("workflow:wf_clear")
            .await
            .unwrap()
            .expect("cleared tombstone doc must be present");
        assert_eq!(
            revision, 9,
            "8 persists + 1 remove tombstone must commit sequentially through FIFO worker"
        );
        let doc: WorkflowStateDoc = serde_json::from_slice(&doc_bytes).unwrap();
        assert!(
            doc.cleared,
            "tombstone must win as the final revision without being overwritten or dropped"
        );
    }
}
