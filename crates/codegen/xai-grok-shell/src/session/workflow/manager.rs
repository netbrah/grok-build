use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use xai_grok_sampling_types::ReasoningEffort;
use xai_grok_session_kernel::{
    frame::{Blake3Hash, Payload, StepEffect, StepId, StepOutcome},
    step_fold::StepFoldState,
};
use xai_grok_telemetry::events::{WorkflowRunStarted, WorkflowSourceKind};
use xai_grok_tools::implementations::grok_build::workflow::WorkflowControl;
use xai_workflow::journal::{HOST_ERROR_KEY, JournalEntry, JournalError, WorkflowReplaySink};
use xai_workflow::{Journal, WorkflowOutcome, WorkflowRunParams};

use super::host_service::{
    HostDrainOutcome, TelemetryHook, WorkflowHostParams, spawn_workflow_host_service,
};
use super::notify::WorkflowNotifySender;
use super::registry::{ResolvedWorkflow, WorkflowSource, bundled_file_is_managed};
use super::store::WorkflowRunStore;
use super::tracker::{WorkflowRunState, WorkflowRunStatus, WorkflowTracker, folded_agents_used};
use crate::agent::remote_config::task_model_policy::LatchedTaskModelSelection;
use crate::session::script_replay_host::{
    ScriptReplayHost, SessionScriptReplayHost, StepDispatchDecision, StepIntentRequest,
};

pub(crate) const WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION: usize = 4;
pub(crate) const WORKFLOW_DEFAULT_AGENT_BUDGET: u64 = xai_workflow::DEFAULT_AGENT_BUDGET;

static WORKFLOW_RUNS_ACTIVE: xai_grok_telemetry::activity::ActivityGauge =
    xai_grok_telemetry::activity::ActivityGauge::work(
        xai_grok_telemetry::activity::WORKFLOW_RUNS_ACTIVE_KEY,
    );

struct ActiveRun {
    cancel: CancellationToken,
    pause_intent: Arc<AtomicBool>,
    done: oneshot::Receiver<()>,
}

pub(crate) struct LaunchSpec {
    pub objective: String,
    pub args: serde_json::Value,
    pub agent_budget: Option<u64>,
    pub effort: Option<ReasoningEffort>,
    pub resume_run_id: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum LaunchError {
    #[error("workflow run not found: {0}")]
    UnknownRun(String),
    #[error("journal error: {0}")]
    Journal(String),
    #[error("workflow store error: {0}")]
    Store(String),
    #[error("run is not resumable (status: {0})")]
    NotResumable(String),
    #[error(
        "run is budget-limited at {used} of {limit} agents; resume it \
         with an agent_budget above {used}"
    )]
    BudgetNotRaised { used: u64, limit: u64 },
    #[error(
        "session already has the maximum of {WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION} active workflow runs"
    )]
    TooManyActiveRuns,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ControlError {
    #[error("no workflow run in this session matches '{0}'")]
    UnknownRun(String),
    #[error("run '{name}' is {} and cannot be {}", status.as_ref(), match control {
        WorkflowControl::Pause => "paused",
        WorkflowControl::Stop => "stopped",
    })]
    NotApplicable {
        name: String,
        status: WorkflowRunStatus,
        control: WorkflowControl,
    },
}

/// Bridges blocking Rhai workflow host-call commits onto `SessionScriptReplayHost`
/// (Layer 4A `StepIntended` + `StepAttemptStarted` + `StepSettled`) with zero file truncation.
struct ScriptReplayWorkflowSink {
    host: SessionScriptReplayHost,
    runtime: tokio::runtime::Handle,
    replay_state: Arc<parking_lot::Mutex<StepFoldState>>,
    blob_cache: Arc<parking_lot::Mutex<HashMap<Blake3Hash, Vec<u8>>>>,
}

impl WorkflowReplaySink for ScriptReplayWorkflowSink {
    fn commit_workflow_call(
        &mut self,
        workflow_run_id: &str,
        entry: &JournalEntry,
        effect: StepEffect,
        is_host_error: bool,
    ) -> Result<(), JournalError> {
        let step_id = StepId::new(format!("wf:{workflow_run_id}:seq:{}", entry.seq));
        let args_bytes = serde_json::to_vec(&serde_json::json!({
            "kind": entry.kind,
            "req_hash": entry.req_hash,
        }))
        .map_err(|error| JournalError::Io(std::io::Error::other(error)))?;
        let result_bytes = serde_json::to_vec(&entry.result)
            .map_err(|error| JournalError::Io(std::io::Error::other(error)))?;
        let cas_cache = (result_bytes.len() > xai_grok_session_kernel::frame::INLINE_LIMIT)
            .then(|| (*blake3::hash(&result_bytes).as_bytes(), result_bytes.clone()));
        let host = self.host.clone();
        let entry_result = entry.result.clone();
        let fold = self
            .runtime
            .block_on(async move {
                // F-01: Persist CAS outcome payload BEFORE intending/starting the step so
                // a CAS failure or crash never leaves a running Never step unsettled.
                let outcome = if is_host_error {
                    let message = entry_result
                        .get(HOST_ERROR_KEY)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("workflow host error")
                        .to_owned();
                    StepOutcome::Failed {
                        code: "host_error".to_owned(),
                        message,
                        structured_error: Some(entry_result),
                    }
                } else {
                    host.succeeded_outcome(&result_bytes).await?
                };
                match host
                    .intend_and_start(StepIntentRequest {
                        step_id: step_id.clone(),
                        turn_id: 1,
                        parent_step_id: None,
                        detached: false,
                        effect,
                        tool_allows_safe: false,
                        caller_requests_safe: false,
                        budget_lease: None,
                        args_bytes,
                    })
                    .await?
                {
                    StepDispatchDecision::ExecuteLive { .. } => {
                        host.settle_or_drain(step_id, outcome).await?;
                    }
                    StepDispatchDecision::ReplaySettled(existing_outcome) => {
                        if existing_outcome != outcome {
                            return Err(
                                crate::session::script_replay_host::ScriptHostError::ReplayDivergence {
                                    step_id: step_id.0,
                                    reason: "workflow step already settled with conflicting outcome"
                                        .to_owned(),
                                },
                            );
                        }
                    }
                    StepDispatchDecision::ResumeParked { .. } => {
                        return Err(
                            crate::session::script_replay_host::ScriptHostError::InvalidState {
                                step_id: step_id.0,
                                reason: "workflow call step is unexpectedly parked".to_owned(),
                            },
                        );
                    }
                }
                host.fold_state().await
            })
            .map_err(|error| JournalError::Io(std::io::Error::other(error)))?;
        if let Some((hash, bytes)) = cas_cache {
            self.blob_cache.lock().insert(hash, bytes);
        }
        *self.replay_state.lock() = fold;
        Ok(())
    }

    fn record_host_error_attempt(
        &mut self,
        workflow_run_id: &str,
        entry: &JournalEntry,
    ) -> Result<(), JournalError> {
        let audit_id = format!(
            "wf-err:{workflow_run_id}:{}:{}",
            entry.seq,
            uuid::Uuid::now_v7().simple()
        );
        let step_id = StepId::new(audit_id.clone());
        let host = self.host.clone();
        let kind = entry.kind.clone();
        let entry_result = entry.result.clone();
        let fold = self
            .runtime
            .block_on(async move {
                host.intend_and_start(StepIntentRequest {
                    step_id: step_id.clone(),
                    turn_id: 1,
                    parent_step_id: None,
                    detached: false,
                    effect: StepEffect::HostTool {
                        call_id: audit_id,
                        tool_name: kind,
                    },
                    tool_allows_safe: false,
                    caller_requests_safe: false,
                    budget_lease: None,
                    args_bytes: b"{}".to_vec(),
                })
                .await?;
                let message = entry_result
                    .get(HOST_ERROR_KEY)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("workflow host error")
                    .to_owned();
                host.settle_or_drain(
                    step_id,
                    StepOutcome::Failed {
                        code: "host_error".to_owned(),
                        message,
                        structured_error: Some(entry_result),
                    },
                )
                .await?;
                host.fold_state().await
            })
            .map_err(|error| JournalError::Io(std::io::Error::other(error)))?;
        *self.replay_state.lock() = fold;
        Ok(())
    }

    fn record_parallel_lane_outcome(
        &mut self,
        workflow_run_id: &str,
        seq: u64,
        req_hash: &str,
        result: &serde_json::Value,
    ) -> Result<(), JournalError> {
        let step_id = StepId::new(format!("wf:{workflow_run_id}:lane:{seq}:{req_hash}"));
        let result_bytes = serde_json::to_vec(result)
            .map_err(|error| JournalError::Io(std::io::Error::other(error)))?;
        let cas_cache = (result_bytes.len() > xai_grok_session_kernel::frame::INLINE_LIMIT)
            .then(|| (*blake3::hash(&result_bytes).as_bytes(), result_bytes.clone()));
        let host = self.host.clone();
        let call_id = format!("wf-lane:{workflow_run_id}:{seq}:{req_hash}");
        let fold = self
            .runtime
            .block_on(async move {
                let outcome = host.succeeded_outcome(&result_bytes).await?;
                match host
                    .intend_and_start(StepIntentRequest {
                        step_id: step_id.clone(),
                        turn_id: 1,
                        parent_step_id: None,
                        detached: false,
                        effect: StepEffect::HostTool {
                            call_id,
                            tool_name: "workflow_parallel_lane".to_owned(),
                        },
                        tool_allows_safe: false,
                        caller_requests_safe: false,
                        budget_lease: None,
                        args_bytes: b"{}".to_vec(),
                    })
                    .await?
                {
                    StepDispatchDecision::ExecuteLive { .. } => {
                        host.settle_or_drain(step_id, outcome).await?;
                    }
                    StepDispatchDecision::ReplaySettled(_) => {}
                    StepDispatchDecision::ResumeParked { .. } => {}
                }
                host.fold_state().await
            })
            .map_err(|error| JournalError::Io(std::io::Error::other(error)))?;
        if let Some((hash, bytes)) = cas_cache {
            self.blob_cache.lock().insert(hash, bytes);
        }
        *self.replay_state.lock() = fold;
        Ok(())
    }

    fn lookup_parallel_lane_outcome(
        &self,
        workflow_run_id: &str,
        seq: u64,
        req_hash: &str,
    ) -> Option<serde_json::Value> {
        let step_id = StepId::new(format!("wf:{workflow_run_id}:lane:{seq}:{req_hash}"));
        let fold = self.replay_state.lock();
        let record = fold.steps.get(&step_id)?;
        let StepOutcome::Succeeded { result: Some(payload) } = record.outcome.as_ref()? else {
            return None;
        };
        let bytes = match payload {
            Payload::Inline(b) => b.clone(),
            Payload::Cas(reference) => {
                let hash = blake3::Hash::from_hex(&reference.blake3).ok()?;
                self.blob_cache.lock().get(hash.as_bytes()).cloned()?
            }
        };
        serde_json::from_slice(&bytes).ok()
    }
}

fn hydrate_entries_from_fold(
    run_id: &str,
    fold: &StepFoldState,
    session_dir: Option<&std::path::Path>,
    blob_cache: &HashMap<Blake3Hash, Vec<u8>>,
) -> Result<Vec<JournalEntry>, LaunchError> {
    let Some(wf) = fold.workflows.get(run_id) else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::with_capacity(wf.settled_calls.len());
    for record in wf.settled_calls.values() {
        let Some(outcome) = &record.outcome else {
            return Err(LaunchError::Journal(format!(
                "workflow call seq {} has an unsettled Never step and cannot be safely re-executed",
                record.workflow_seq
            )));
        };
        let result = match outcome {
            StepOutcome::Succeeded { result: Some(payload) } => {
                let bytes = match payload {
                    Payload::Inline(b) => b.clone(),
                    Payload::Cas(reference) => {
                        let hash = blake3::Hash::from_hex(&reference.blake3)
                            .map_err(|e| LaunchError::Journal(e.to_string()))?;
                        if let Some(cached) = blob_cache.get(hash.as_bytes()) {
                            cached.clone()
                        } else if let Some(dir) = session_dir {
                            crate::session::storage::journal_v2::read_cas_blob(dir, hash.as_bytes())
                                .map_err(|e| LaunchError::Journal(e.to_string()))?
                        } else {
                            return Err(LaunchError::Journal(
                                "missing CAS blob for workflow replay entry".into(),
                            ));
                        }
                    }
                };
                serde_json::from_slice(&bytes)
                    .map_err(|e| LaunchError::Journal(e.to_string()))?
            }
            StepOutcome::Succeeded { result: None } => serde_json::Value::Null,
            StepOutcome::Failed {
                structured_error: Some(value),
                ..
            } => value.clone(),
            StepOutcome::Failed { message, .. } => {
                serde_json::json!({ HOST_ERROR_KEY: message })
            }
            other => {
                return Err(LaunchError::Journal(format!(
                    "workflow call seq {} ended with non-replayable outcome {other:?}; start a new run",
                    record.workflow_seq
                )));
            }
        };
        entries.push(JournalEntry {
            seq: record.workflow_seq,
            kind: record.call_kind.clone(),
            req_hash: blake3::Hash::from_bytes(record.request_hash)
                .to_hex()
                .to_string(),
            result,
            at_ms: 0,
            lane_key: record.lane_key,
        });
    }
    Ok(entries)
}

pub(crate) struct WorkflowManager {
    session_id: String,
    session_dir: Option<PathBuf>,
    cwd: PathBuf,
    tracker: Arc<parking_lot::Mutex<WorkflowTracker>>,
    active_work: Arc<std::sync::atomic::AtomicUsize>,
    store: WorkflowRunStore,
    notify: WorkflowNotifySender,
    subagent_event_tx: mpsc::UnboundedSender<
        xai_grok_tools::implementations::grok_build::task::types::SubagentEvent,
    >,
    telemetry: TelemetryHook,
    session_cmd_tx: mpsc::UnboundedSender<crate::session::commands::SessionCommand>,
    templates: HashMap<String, String>,
    active: HashMap<String, ActiveRun>,
    retiring: Vec<(String, oneshot::Receiver<()>)>,
    max_concurrent_agents: usize,
    /// `agent()` spawns carry the owning session's mode instead of reclassifying.
    task_model_selection: LatchedTaskModelSelection,
    replay_state: Arc<parking_lot::Mutex<StepFoldState>>,
    blob_cache: Arc<parking_lot::Mutex<HashMap<Blake3Hash, Vec<u8>>>>,
}

impl WorkflowManager {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        session_id: String,
        session_dir: Option<PathBuf>,
        cwd: PathBuf,
        tracker: Arc<parking_lot::Mutex<WorkflowTracker>>,
        active_work: Arc<std::sync::atomic::AtomicUsize>,
        store: WorkflowRunStore,
        notify: WorkflowNotifySender,
        subagent_event_tx: mpsc::UnboundedSender<
            xai_grok_tools::implementations::grok_build::task::types::SubagentEvent,
        >,
        telemetry: TelemetryHook,
        session_cmd_tx: mpsc::UnboundedSender<crate::session::commands::SessionCommand>,
        templates: HashMap<String, String>,
        max_concurrent_agents: usize,
        task_model_selection: LatchedTaskModelSelection,
    ) -> Self {
        Self {
            session_id,
            session_dir,
            cwd,
            tracker,
            active_work,
            store,
            notify,
            subagent_event_tx,
            telemetry,
            session_cmd_tx,
            templates,
            active: HashMap::new(),
            retiring: Vec::new(),
            max_concurrent_agents: super::host_service::workflow_max_concurrent_agents(
                max_concurrent_agents,
            ),
            task_model_selection,
            replay_state: Arc::new(parking_lot::Mutex::new(StepFoldState::default())),
            blob_cache: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        }
    }

    fn current_fold_state(&self) -> Result<StepFoldState, LaunchError> {
        if let Some(dir) = &self.session_dir {
            match crate::session::storage::journal_v2::read_step_state(
                dir,
                crate::session::storage::journal_v2::DEFAULT_MAX_CRASH_RESTARTS,
            ) {
                Ok(disk) => {
                    if !disk.steps.is_empty() || !disk.workflows.is_empty() {
                        *self.replay_state.lock() = disk.clone();
                        return Ok(disk);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    // R12: Never silently turn a failed fold scan into an empty replay history.
                    return Err(LaunchError::Journal(format!(
                        "failed to read workflow replay fold: {error}"
                    )));
                }
            }
        }
        Ok(self.replay_state.lock().clone())
    }

    fn make_replay_sink(&self) -> Option<Box<dyn WorkflowReplaySink>> {
        let host = self.store.replay_host()?;
        Some(Box::new(ScriptReplayWorkflowSink {
            host,
            runtime: tokio::runtime::Handle::current(),
            replay_state: Arc::clone(&self.replay_state),
            blob_cache: Arc::clone(&self.blob_cache),
        }))
    }

    #[cfg(test)]
    pub(crate) fn test_set_max_concurrent_agents(&mut self, n: usize) {
        self.max_concurrent_agents = n.max(1);
    }

    pub(crate) fn tracker(&self) -> Arc<parking_lot::Mutex<WorkflowTracker>> {
        self.tracker.clone()
    }

    pub(crate) fn launch(
        &mut self,
        resolved: ResolvedWorkflow,
        mut spec: LaunchSpec,
    ) -> Result<(String, oneshot::Receiver<WorkflowOutcome>), LaunchError> {
        self.reap_terminal_runs();
        if self.active.len().saturating_add(self.retiring.len())
            >= WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION
        {
            return Err(LaunchError::TooManyActiveRuns);
        }

        let allow_fork_context = resolved.source == WorkflowSource::Builtin;
        let mut execution_script = resolved.script;
        // The tracker suffixes repeat runs in a session (`learn-traces-2`); telemetry reports the registry name
        let definition_name = resolved.meta.name.clone();
        let (run_id, journal, state) = match &spec.resume_run_id {
            Some(run_id) => {
                let existing = self
                    .tracker
                    .lock()
                    .get(run_id)
                    .ok_or_else(|| LaunchError::UnknownRun(run_id.clone()))?;
                if !existing.status.is_resumable() {
                    return Err(LaunchError::NotResumable(
                        existing.status.as_ref().to_string(),
                    ));
                }
                if existing.status
                    == crate::session::workflow::tracker::WorkflowRunStatus::BudgetLimited
                    && existing.agents_used >= xai_workflow::MAX_AGENT_BUDGET
                {
                    return Err(LaunchError::NotResumable(
                        "maximum agent budget reached; start a new run".into(),
                    ));
                }
                let original_args = self.store.args_for(run_id).ok_or_else(|| {
                    LaunchError::Store("immutable launch args are missing".into())
                })?;
                spec.effort = self.store.effort_for(run_id);
                if original_args != spec.args {
                    return Err(LaunchError::Store(
                        "workflow launch args are immutable across resume".into(),
                    ));
                }
                execution_script = self.store.script_for(run_id).ok_or_else(|| {
                    LaunchError::Store("immutable workflow script is missing".into())
                })?;
                let fold = self.current_fold_state()?;
                // R11: Refuse silent re-execution of legacy v4 paused runs that have a
                // non-empty legacy journal.jsonl on disk but no Layer 4A workflow fold.
                if !fold.workflows.contains_key(run_id)
                    && let Some(dir) = &self.session_dir
                {
                    let legacy_journal = dir.join("workflows").join(run_id).join("journal.jsonl");
                    if std::fs::metadata(&legacy_journal).is_ok_and(|meta| meta.len() > 0) {
                        return Err(LaunchError::NotResumable(
                            "legacy v4 workflow run cannot be safely resumed without migration; start a new run".into(),
                        ));
                    }
                }
                let entries = hydrate_entries_from_fold(
                    run_id,
                    &fold,
                    self.session_dir.as_deref(),
                    &self.blob_cache.lock(),
                )?;
                let journal = Journal::from_entries(run_id, entries, self.make_replay_sink())
                    .map_err(|e| LaunchError::Journal(e.to_string()))?;
                let reconciled_agents =
                    folded_agents_used(run_id, &fold).max(journal.agent_reservation_count());
                let state = {
                    let mut tracker = self.tracker.lock();
                    tracker.reconcile_agents_used(run_id, reconciled_agents);
                    tracker.resume_run(run_id, spec.agent_budget)
                }
                .ok_or_else(|| {
                    if existing.status
                        == crate::session::workflow::tracker::WorkflowRunStatus::BudgetLimited
                    {
                        LaunchError::BudgetNotRaised {
                            used: existing.agents_used,
                            limit: existing.agent_budget.unwrap_or(0),
                        }
                    } else {
                        LaunchError::NotResumable(existing.status.as_ref().into())
                    }
                })?;

                (run_id.clone(), journal, state)
            }
            None => {
                let run_id = format!("wf_{}", uuid::Uuid::now_v7().simple());
                let agent_budget = spec.agent_budget.unwrap_or(WORKFLOW_DEFAULT_AGENT_BUDGET);
                self.store
                    .register(&run_id, &execution_script, &spec.args, spec.effort)
                    .map_err(|error| LaunchError::Store(error.to_string()))?;
                let journal = Journal::for_run(&run_id, self.make_replay_sink());
                let state = self.tracker.lock().start_run(
                    run_id.clone(),
                    resolved.meta.name,
                    spec.objective.clone(),
                    resolved.meta.phases,
                    Some(agent_budget),
                    None,
                );
                (run_id, journal, state)
            }
        };

        if let Err(error) = self.store.persist_now(&state) {
            if spec.resume_run_id.is_some() {
                if let Some(interrupted) = self.tracker.lock().interrupt(
                    &run_id,
                    "workflow state persistence failed before resume; start a new run",
                ) && let Err(persist_error) = self.store.persist(&interrupted)
                {
                    tracing::warn!(run_id = %run_id, %persist_error, "failed to queue interrupted workflow state");
                }
            } else {
                self.tracker.lock().clear_run(&run_id);
                self.store.remove(&run_id);
            }
            return Err(LaunchError::Store(error.to_string()));
        }
        self.notify
            .emit(&state, self.tracker.lock().elapsed_ms(&run_id), 0);

        let active = WORKFLOW_RUNS_ACTIVE.enter();
        let work = crate::session::handle::WorkGuard::new(self.active_work.clone());
        debug_assert!(
            WORKFLOW_RUNS_ACTIVE.get() >= 1,
            "WorkflowRunStarted must stamp a self-inclusive count"
        );
        let source_kind = match &resolved.source {
            WorkflowSource::Builtin => WorkflowSourceKind::Builtin,
            WorkflowSource::Inline => WorkflowSourceKind::Inline,
            WorkflowSource::File(path) if bundled_file_is_managed(path) => {
                WorkflowSourceKind::Bundled
            }
            WorkflowSource::File(_) => WorkflowSourceKind::File,
        };
        // Platform-provided names leave the machine (compiled-in or hash-verified bundle content);
        // user script names and paths stay local
        let workflow_name = matches!(
            source_kind,
            WorkflowSourceKind::Builtin | WorkflowSourceKind::Bundled
        )
        .then(|| definition_name);
        log_run_started(
            &run_id,
            &self.session_id,
            source_kind,
            workflow_name.as_deref(),
            &state,
            self.max_concurrent_agents,
            spec.resume_run_id.is_some(),
        );

        let (host_tx, host_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let scratch_dir = self
            .session_dir
            .clone()
            .unwrap_or_else(std::env::temp_dir)
            .join("workflows")
            .join(&run_id)
            .join("scratch");

        let agent_stats = Arc::new(super::host_service::WorkflowAgentStats::default());
        let (host_service, host_drained) = spawn_workflow_host_service(
            WorkflowHostParams {
                run_id: run_id.clone(),
                max_concurrent_agents: self.max_concurrent_agents,
                cwd: self.cwd.clone(),
                scratch_dir,
                tracker: self.tracker.clone(),
                store: self.store.clone(),
                notify: self.notify.clone(),
                subagent_event_tx: self.subagent_event_tx.clone(),
                parent_session_id: self.session_id.clone(),
                allow_fork_context,
                effort: spec.effort,
                templates: self.templates.clone(),
                telemetry: self.telemetry.clone(),
                stats: agent_stats.clone(),
                cancel: cancel.clone(),
                task_model_selection: self.task_model_selection.clone(),
            },
            host_rx,
        );

        let script = execution_script;
        let args = spec.args;
        let exec_cancel = cancel.clone();
        let exec = tokio::task::spawn_blocking(move || {
            xai_workflow::run_workflow(WorkflowRunParams {
                script,
                args,
                journal,
                host_tx,
                cancel: exec_cancel,
                max_ops: WorkflowRunParams::DEFAULT_MAX_OPS,
            })
        });

        let pause_intent = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = oneshot::channel();
        self.active.insert(
            run_id.clone(),
            ActiveRun {
                cancel: cancel.clone(),
                pause_intent: pause_intent.clone(),
                done: done_rx,
            },
        );

        let (outcome_tx, outcome_rx) = oneshot::channel();
        let tracker = self.tracker.clone();
        let store = self.store.clone();
        let notify = self.notify.clone();
        let session_cmd_tx = self.session_cmd_tx.clone();
        let watcher_run_id = run_id.clone();
        let watcher_cancel = cancel.clone();
        let watcher_session_id = self.session_id.clone();
        let watcher_agent_stats = agent_stats;
        let watcher_workflow_name = workflow_name;
        let execution_epoch = self.tracker.lock().execution_epoch(&run_id).unwrap_or(0);
        tokio::spawn(async move {
            let _active = active;
            let _work = work;
            let mut outcome = exec.await.unwrap_or_else(|e| WorkflowOutcome::Failed {
                error: format!("workflow executor panicked: {e}"),
            });
            if !host_service.is_finished() {
                watcher_cancel.cancel();
            }
            let host_drain =
                tokio::time::timeout(std::time::Duration::from_secs(25), host_drained).await;
            let drain_failed = !matches!(host_drain, Ok(Ok(HostDrainOutcome::Drained)));
            if drain_failed {
                host_service.abort();
            }
            let _ = host_service.await;
            if drain_failed {
                tracing::warn!(run_id = %watcher_run_id, "workflow host/child drain did not complete before lifecycle update");
                outcome = WorkflowOutcome::Failed {
                    error:
                        "workflow cleanup did not complete; run is interrupted and cannot resume"
                            .into(),
                };
            }
            // Epoch check and lifecycle mutation stay under one lock, or a quick resume could let this stale watcher stomp the successor
            let (epoch_matches, state) = {
                let mut tracker = tracker.lock();
                if tracker.execution_epoch(&watcher_run_id) != Some(execution_epoch) {
                    (false, None)
                } else if drain_failed {
                    (
                        true,
                        tracker.interrupt(
                            &watcher_run_id,
                            "workflow cleanup timed out or could not be acknowledged; start a \
                             new run",
                        ),
                    )
                } else if pause_intent.load(Ordering::Relaxed)
                    && matches!(
                        outcome,
                        WorkflowOutcome::Cancelled | WorkflowOutcome::Paused { .. }
                    )
                {
                    (true, tracker.pause_user(&watcher_run_id, None))
                } else {
                    (true, tracker.apply_outcome(&watcher_run_id, &outcome))
                }
            };
            if !epoch_matches {
                // A quick resume took over; close this episode as superseded (cumulative fields may reflect the successor)
                let (elapsed, agents_used, agent_budget) = {
                    let tracker = tracker.lock();
                    let run = tracker.get(&watcher_run_id);
                    (
                        tracker.elapsed_ms(&watcher_run_id),
                        run.as_ref().map(|run| run.agents_used).unwrap_or_default(),
                        run.as_ref().and_then(|run| run.agent_budget),
                    )
                };
                log_run_ended(
                    RunEndMetadata {
                        run_id: &watcher_run_id,
                        parent_session_id: &watcher_session_id,
                        source: source_kind,
                        workflow_name: watcher_workflow_name.as_deref(),
                        status: xai_grok_telemetry::events::WorkflowRunEndStatus::Superseded,
                        duration_ms: elapsed,
                        agents_used,
                        agent_budget,
                    },
                    &watcher_agent_stats,
                );
                let _ = done_tx.send(());
                let _ = outcome_tx.send(outcome);
                return;
            }
            if state.is_none() {
                // The run left the tracker; close the episode so its `workflow_run_started` is not orphaned
                log_run_ended(
                    RunEndMetadata {
                        run_id: &watcher_run_id,
                        parent_session_id: &watcher_session_id,
                        source: source_kind,
                        workflow_name: watcher_workflow_name.as_deref(),
                        status: xai_grok_telemetry::events::WorkflowRunEndStatus::Interrupted,
                        duration_ms: 0,
                        agents_used: 0,
                        agent_budget: None,
                    },
                    &watcher_agent_stats,
                );
            }
            if let Some(mut state) = state {
                let mut persisted = true;
                if let Err(error) = store.persist_ack(&state).await {
                    tracing::warn!(run_id = %watcher_run_id, %error, "workflow terminal manifest was not durably written");
                    outcome = WorkflowOutcome::Failed {
                        error: format!(
                            "workflow terminal state could not be persisted: {error}; run is interrupted"
                        ),
                    };
                    state = tracker
                        .lock()
                        .interrupt(
                            &watcher_run_id,
                            format!(
                                "workflow terminal state could not be persisted: {error}; start a new run"
                            ),
                        )
                        .unwrap_or(state);
                    if let Err(interrupt_error) = store.persist_ack(&state).await {
                        persisted = false;
                        tracing::error!(run_id = %watcher_run_id, %interrupt_error, "failed to persist workflow interruption marker");
                    }
                }
                // Emit before the persist-failure return: every start event gets an end event
                let elapsed = tracker.lock().elapsed_ms(&watcher_run_id);
                log_run_ended(
                    RunEndMetadata {
                        run_id: &watcher_run_id,
                        parent_session_id: &watcher_session_id,
                        source: source_kind,
                        workflow_name: watcher_workflow_name.as_deref(),
                        status: run_ended_status(state.status),
                        duration_ms: elapsed,
                        agents_used: state.agents_used,
                        agent_budget: state.agent_budget,
                    },
                    &watcher_agent_stats,
                );
                if !persisted {
                    let _ = done_tx.send(());
                    let _ = outcome_tx.send(outcome);
                    return;
                }
                notify.broadcast(&state, elapsed, 0, true);
                if state.status.is_completion_reportable() {
                    let _ = session_cmd_tx.send(
                        crate::session::commands::SessionCommand::WorkflowCompletionTurn {
                            run_id: watcher_run_id.clone(),
                            revision: state.revision,
                        },
                    );
                }
            }
            let _ = done_tx.send(());
            let _ = outcome_tx.send(outcome);
        });

        Ok((run_id, outcome_rx))
    }

    #[cfg(test)]
    pub(crate) fn test_bundle() -> (
        Arc<tokio::sync::Mutex<WorkflowManager>>,
        Arc<parking_lot::Mutex<WorkflowTracker>>,
    ) {
        Self::test_bundle_with_session_dir(None)
    }

    #[cfg(test)]
    pub(crate) fn test_bundle_with_session_dir(
        session_dir: Option<PathBuf>,
    ) -> (
        Arc<tokio::sync::Mutex<WorkflowManager>>,
        Arc<parking_lot::Mutex<WorkflowTracker>>,
    ) {
        let tracker = Arc::new(parking_lot::Mutex::new(WorkflowTracker::default()));
        let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
        let (persist_tx, _persist_rx) = mpsc::unbounded_channel();
        let store = WorkflowRunStore::new(session_dir.clone(), persist_tx.clone());
        let notify = super::notify::WorkflowNotifySender::new(
            agent_client_protocol::SessionId::new("test-session"),
            xai_acp_lib::AcpAgentGatewaySender::new(gateway_tx),
            persist_tx,
            store.clone(),
        );
        let manager = Arc::new(tokio::sync::Mutex::new(WorkflowManager::new(
            "test-session".into(),
            session_dir,
            std::env::temp_dir(),
            tracker.clone(),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            store,
            notify,
            mpsc::unbounded_channel().0,
            Arc::new(|_, _, _| {}),
            mpsc::unbounded_channel().0,
            std::collections::HashMap::new(),
            super::host_service::DEFAULT_WORKFLOW_MAX_CONCURRENT_AGENTS,
            LatchedTaskModelSelection::default(),
        )));
        (manager, tracker)
    }

    fn reap_terminal_runs(&mut self) {
        let terminal: Vec<String> = self
            .active
            .keys()
            .filter(|run_id| {
                self.tracker
                    .lock()
                    .get(run_id)
                    .is_some_and(|state| state.status.is_terminal())
            })
            .cloned()
            .collect();
        for run_id in terminal {
            if let Some(run) = self.active.remove(&run_id) {
                self.retiring.push((run_id.to_owned(), run.done));
            }
        }

        self.retiring.retain_mut(|(_, done)| match done.try_recv() {
            Ok(()) | Err(oneshot::error::TryRecvError::Closed) => false,
            Err(oneshot::error::TryRecvError::Empty) => true,
        });
    }

    fn reap_if_terminal(&mut self, run_id: &str) -> bool {
        let terminal = self
            .tracker
            .lock()
            .get(run_id)
            .is_some_and(|s| s.status.is_terminal());
        if terminal && let Some(run) = self.active.remove(run_id) {
            self.retiring.push((run_id.to_owned(), run.done));
        }
        terminal
    }

    fn cancel_children_for_run(&self, run_id: &str) -> bool {
        let (respond_to, _response) = oneshot::channel();
        self.subagent_event_tx
            .send(
                xai_grok_tools::implementations::grok_build::task::types::SubagentEvent::Cancel(
                    xai_grok_tools::implementations::grok_build::task::types::SubagentCancelRequest {
                        parent_session_id: Some(self.session_id.clone()),
                        target: xai_grok_tools::implementations::grok_build::task::types::SubagentCancelTarget::WorkflowRunId(
                            run_id.to_owned(),
                        ),
                        respond_to,
                    },
                ),
            )
            .is_ok()
    }

    pub(crate) fn pause(&mut self, run_id: &str) -> bool {
        if self.reap_if_terminal(run_id) {
            return false;
        }
        let Some(run) = self.active.remove(run_id) else {
            return false;
        };
        run.pause_intent.store(true, Ordering::Relaxed);
        run.cancel.cancel();
        let _ = self.cancel_children_for_run(run_id);
        self.retiring.push((run_id.to_owned(), run.done));
        let paused = {
            let mut tracker = self.tracker.lock();
            let active = tracker
                .get(run_id)
                .is_some_and(|state| !state.status.is_terminal());
            if active {
                let state = tracker.pause_user(run_id, None);
                state.map(|state| (state, tracker.elapsed_ms(run_id)))
            } else {
                None
            }
        };
        if let Some((state, elapsed)) = paused {
            self.notify.emit(&state, elapsed, 0);
        }
        true
    }

    pub(crate) fn cancel(&mut self, run_id: &str) -> bool {
        if self.reap_if_terminal(run_id) {
            return false;
        }
        if let Some(run) = self.active.remove(run_id) {
            run.cancel.cancel();
            let _ = self.cancel_children_for_run(run_id);
            self.retiring.push((run_id.to_owned(), run.done));
            let state = {
                let mut tracker = self.tracker.lock();
                match tracker.get(run_id) {
                    Some(state) if !state.status.is_terminal() => {
                        tracker.apply_outcome(run_id, &WorkflowOutcome::Cancelled)
                    }
                    _ => None,
                }
            };
            if state.is_some() {
                let (state, elapsed) = {
                    let tracker = self.tracker.lock();
                    (
                        tracker.get(run_id).expect("run still tracked"),
                        tracker.elapsed_ms(run_id),
                    )
                };
                self.notify.emit(&state, elapsed, 0);
            }
            return true;
        }
        let _ = self.cancel_children_for_run(run_id);
        let state = {
            let mut tracker = self.tracker.lock();
            match tracker.get(run_id) {
                Some(state) if !state.status.is_terminal() => {
                    tracker.apply_outcome(run_id, &WorkflowOutcome::Cancelled)
                }
                _ => None,
            }
        };
        match state {
            Some(_) => {
                let (state, elapsed) = {
                    let tracker = self.tracker.lock();
                    (
                        tracker.get(run_id).expect("run still tracked"),
                        tracker.elapsed_ms(run_id),
                    )
                };
                self.notify.emit(&state, elapsed, 0);
                true
            }
            None => false,
        }
    }

    /// Pause or stop the run whose id or display name is `key`, returning its
    /// state as of before the op.
    pub(crate) fn control_run(
        &mut self,
        key: &str,
        control: WorkflowControl,
    ) -> Result<WorkflowRunState, ControlError> {
        let run = {
            let tracker = self.tracker.lock();
            tracker
                .find_run_id(key)
                .and_then(|run_id| tracker.get(&run_id))
        }
        .ok_or_else(|| ControlError::UnknownRun(key.to_owned()))?;
        let not_applicable = |status: WorkflowRunStatus| ControlError::NotApplicable {
            name: run.name.clone(),
            status,
            control,
        };
        if !run.status.accepts(control) {
            return Err(not_applicable(run.status));
        }
        let applied = match control {
            WorkflowControl::Pause => self.pause(&run.run_id),
            WorkflowControl::Stop => self.cancel(&run.run_id),
        };
        if applied {
            Ok(run)
        } else {
            // The run finished between the gate and the op; report the status it reached.
            let status = self
                .tracker
                .lock()
                .get(&run.run_id)
                .map_or(run.status, |state| state.status);
            Err(not_applicable(status))
        }
    }

    pub(crate) async fn cancel_all_and_drain(
        &mut self,
        timeout: std::time::Duration,
    ) -> Result<(), Vec<String>> {
        let active: Vec<(String, ActiveRun)> = self.active.drain().collect();
        for (run_id, run) in &active {
            run.cancel.cancel();
            let _ = self.cancel_children_for_run(run_id);
        }
        let mut pending: Vec<(Option<String>, oneshot::Receiver<()>)> = active
            .into_iter()
            .map(|(run_id, run)| (Some(run_id), run.done))
            .collect();
        pending.extend(
            self.retiring
                .drain(..)
                .map(|(run_id, done)| (Some(run_id), done)),
        );

        let mut timed_out = Vec::new();
        let deadline = tokio::time::Instant::now() + timeout;
        let mut pending = pending.into_iter();
        while let Some((run_id, done)) = pending.next() {
            if tokio::time::timeout_at(deadline, done).await.is_err() {
                if let Some(run_id) = run_id {
                    timed_out.push(run_id);
                }
                timed_out.extend(pending.filter_map(|(run_id, _)| run_id));
                break;
            }
        }
        if timed_out.is_empty() {
            return Ok(());
        }

        tracing::warn!(
            run_ids = ?timed_out,
            "workflow shutdown drain timed out; marking runs interrupted"
        );
        for run_id in &timed_out {
            if self
                .tracker
                .lock()
                .get(run_id)
                .is_some_and(|s| s.status.is_terminal() || s.status.is_paused())
            {
                continue;
            }
            let state = {
                let mut tracker = self.tracker.lock();
                tracker.interrupt(
                    run_id,
                    "session shutdown timed out before workflow cleanup completed; the run cannot resume",
                )
            };
            if let Some(state) = state {
                if let Err(error) = self.store.persist_now(&state) {
                    tracing::error!(%run_id, %error, "failed to persist workflow shutdown interruption");
                }
                let elapsed = self.tracker.lock().elapsed_ms(run_id);
                self.notify.broadcast(&state, elapsed, 0, true);
            }
        }
        Err(timed_out)
    }

    #[cfg(test)]
    pub(crate) fn test_insert_active_run(&mut self, run_id: String, done: oneshot::Receiver<()>) {
        self.active.insert(
            run_id,
            ActiveRun {
                cancel: CancellationToken::new(),
                pause_intent: Arc::new(AtomicBool::new(false)),
                done,
            },
        );
    }

    pub(crate) fn script_copy_for(&self, run_id: &str) -> Option<String> {
        self.store.script_for(run_id)
    }

    pub(crate) fn script_copy_path(&self, run_id: &str) -> Option<std::path::PathBuf> {
        self.store.script_copy_path(run_id)
    }

    pub(crate) fn args_copy_for(&self, run_id: &str) -> serde_json::Value {
        self.store
            .args_for(run_id)
            .unwrap_or(serde_json::Value::Null)
    }
}

/// `workflow_name` is already privacy-filtered by `launch`; both lifecycle events must carry the same value.
fn log_run_started(
    run_id: &str,
    parent_session_id: &str,
    source: WorkflowSourceKind,
    workflow_name: Option<&str>,
    state: &crate::session::workflow::tracker::WorkflowRunState,
    max_concurrent_agents: usize,
    resumed: bool,
) {
    xai_grok_telemetry::session_ctx::log_event(WorkflowRunStarted {
        run_id: run_id.to_owned(),
        parent_session_id: parent_session_id.to_owned(),
        source,
        workflow_name: workflow_name.map(str::to_owned),
        agent_budget: state.agent_budget,
        max_concurrent_agents: u32::try_from(max_concurrent_agents).unwrap_or(u32::MAX),
        resumed,
    });
}

struct RunEndMetadata<'a> {
    run_id: &'a str,
    parent_session_id: &'a str,
    source: WorkflowSourceKind,
    workflow_name: Option<&'a str>,
    status: xai_grok_telemetry::events::WorkflowRunEndStatus,
    duration_ms: u64,
    agents_used: u64,
    agent_budget: Option<u64>,
}

fn log_run_ended(episode: RunEndMetadata<'_>, stats: &super::host_service::WorkflowAgentStats) {
    xai_grok_telemetry::session_ctx::log_event(xai_grok_telemetry::events::WorkflowRunEnded {
        run_id: episode.run_id.to_owned(),
        parent_session_id: episode.parent_session_id.to_owned(),
        source: episode.source,
        workflow_name: episode.workflow_name.map(str::to_owned),
        status: episode.status,
        duration_ms: episode.duration_ms,
        agents_used: episode.agents_used,
        agent_budget: episode.agent_budget,
        agents_failed: stats.agents_failed.load(Ordering::Relaxed),
        peak_concurrent_agents: stats.peak_concurrent.load(Ordering::Relaxed),
        slot_waits: stats.slot_waits.load(Ordering::Relaxed),
        slot_wait_ms_total: stats.slot_wait_ms_total.load(Ordering::Relaxed),
        slot_wait_ms_max: stats.slot_wait_ms_max.load(Ordering::Relaxed),
    });
}

/// Exhaustive so a new tracker status forces a decision here.
fn run_ended_status(
    status: crate::session::workflow::tracker::WorkflowRunStatus,
) -> xai_grok_telemetry::events::WorkflowRunEndStatus {
    use crate::session::workflow::tracker::WorkflowRunStatus as S;
    use xai_grok_telemetry::events::WorkflowRunEndStatus as E;
    match status {
        S::Active => E::Active,
        S::UserPaused => E::UserPaused,
        S::BackOffPaused => E::BackOffPaused,
        S::NoProgressPaused => E::NoProgressPaused,
        S::InfraPaused => E::InfraPaused,
        S::Blocked => E::Blocked,
        S::BudgetLimited => E::BudgetLimited,
        S::Interrupted => E::Interrupted,
        S::Complete => E::Complete,
        S::Failed => E::Failed,
        S::Cancelled => E::Cancelled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::persistence::PersistenceMsg;
    use crate::session::workflow::registry::resolve_inline;

    type SubagentEventRx = mpsc::UnboundedReceiver<
        xai_grok_tools::implementations::grok_build::task::types::SubagentEvent,
    >;
    type CancelLog = Arc<
        parking_lot::Mutex<
            Vec<xai_grok_tools::implementations::grok_build::task::types::SubagentCancelTarget>,
        >,
    >;

    fn test_manager(session_dir: Option<PathBuf>) -> (WorkflowManager, SubagentEventRx) {
        let (manager, events, _cancels) = test_manager_with_cancels(session_dir);
        (manager, events)
    }

    fn test_manager_with_cancels(
        session_dir: Option<PathBuf>,
    ) -> (WorkflowManager, SubagentEventRx, CancelLog) {
        use xai_grok_tools::implementations::grok_build::task::types::{
            SubagentCancelOutcome, SubagentEvent,
        };

        let (subagent_tx, mut raw_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let cancels: CancelLog = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let cancels_stub = cancels.clone();
        tokio::spawn(async move {
            while let Some(event) = raw_rx.recv().await {
                match event {
                    SubagentEvent::Cancel(request) => {
                        cancels_stub.lock().push(request.target.clone());
                        let _ = request.respond_to.send(SubagentCancelOutcome::Cancelled);
                    }
                    other => {
                        if event_tx.send(other).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let (persist_tx, mut persist_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            use crate::session::persistence::store_actor::StepStoreOp;
            use xai_grok_session_kernel::{
                frame::{Blake3Hash, Frame, Payload},
                step_fold::{StepFoldState, apply_step_frame},
            };

            let mut fold = StepFoldState::default();
            let mut blobs: HashMap<Blake3Hash, Vec<u8>> = HashMap::new();
            let mut seq = 0u64;
            while let Some(message) = persist_rx.recv().await {
                match message {
                    PersistenceMsg::WorkflowRunStateAndAck { respond_to, .. } => {
                        let _ = respond_to.send(Ok(()));
                    }
                    PersistenceMsg::StepStore(op) => match *op {
                        StepStoreOp::PutBlob { bytes, reply } => {
                            let hash = *blake3::hash(&bytes).as_bytes();
                            blobs.insert(hash, bytes);
                            let _ = reply.send(Ok(hash));
                        }
                        StepStoreOp::GetBlob { hash, reply } => {
                            let res = blobs.get(&hash).cloned().ok_or_else(|| {
                                std::io::Error::new(std::io::ErrorKind::NotFound, "missing blob")
                            });
                            let _ = reply.send(res);
                        }
                        StepStoreOp::ResolvePayload { payload, reply } => {
                            let res = match payload {
                                Payload::Inline(b) => Ok(b),
                                Payload::Cas(reference) => blake3::Hash::from_hex(&reference.blake3)
                                    .ok()
                                    .and_then(|h| blobs.get(h.as_bytes()).cloned())
                                    .ok_or_else(|| {
                                        std::io::Error::new(
                                            std::io::ErrorKind::NotFound,
                                            "missing cas payload",
                                        )
                                    }),
                            };
                            let _ = reply.send(res);
                        }
                        StepStoreOp::AppendFrame {
                            class,
                            entry,
                            max_crash_restarts,
                            reply,
                        } => {
                            seq += 1;
                            let res = Frame::with_class(1, seq, class, *entry)
                                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
                                .and_then(|frame| {
                                    apply_step_frame(&mut fold, &frame, max_crash_restarts)
                                        .map_err(|e| {
                                            std::io::Error::new(std::io::ErrorKind::InvalidData, e)
                                        })
                                })
                                .map(|()| fold.clone());
                            let _ = reply.send(res);
                        }
                        StepStoreOp::ReadState { reply } => {
                            let _ = reply.send(Ok(fold.clone()));
                        }
                    },
                    _ => {}
                }
            }
        });
        let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
        let store = WorkflowRunStore::with_replay_host(session_dir.clone(), persist_tx.clone());
        let notify = WorkflowNotifySender::new(
            agent_client_protocol::SessionId::new("test-session"),
            xai_acp_lib::AcpAgentGatewaySender::new(gateway_tx),
            persist_tx,
            store.clone(),
        );
        let tracker = Arc::new(parking_lot::Mutex::new(WorkflowTracker::default()));
        let manager = WorkflowManager::new(
            "test-session".into(),
            session_dir,
            std::env::temp_dir(),
            tracker,
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            store,
            notify,
            subagent_tx,
            Arc::new(|_, _, _| {}),
            mpsc::unbounded_channel().0,
            HashMap::new(),
            crate::session::workflow::host_service::DEFAULT_WORKFLOW_MAX_CONCURRENT_AGENTS,
            LatchedTaskModelSelection::default(),
        );
        (manager, event_rx, cancels)
    }

    fn spec() -> LaunchSpec {
        LaunchSpec {
            objective: "obj".into(),
            args: serde_json::json!({}),
            agent_budget: None,
            effort: None,
            resume_run_id: None,
        }
    }

    fn parallel_n_script(n: usize) -> String {
        format!(
            "let meta = #{{ name: \"t\", description: \"d\" }};\n\
             let jobs = [];\n\
             let i = 0;\n\
             while i < {n} {{\n\
                 jobs.push(#{{ prompt: \"work \" + i.to_string() }});\n\
                 i += 1;\n\
             }}\n\
             let results = parallel(jobs);\n\
             complete(results.len());"
        )
    }

    async fn recv_spawn(
        rx: &mut SubagentEventRx,
    ) -> xai_grok_tools::implementations::grok_build::task::types::SubagentSpawnRequest {
        use xai_grok_tools::implementations::grok_build::task::types::SubagentEvent;
        match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await {
            Ok(Some(SubagentEvent::Spawn(req))) => req,
            Ok(Some(_)) => panic!("expected spawn, got a non-spawn event"),
            Ok(None) => panic!("expected spawn, channel closed"),
            Err(_) => panic!("expected spawn, timed out"),
        }
    }

    fn complete_spawn(
        req: xai_grok_tools::implementations::grok_build::task::types::SubagentSpawnRequest,
    ) {
        use xai_grok_tools::implementations::grok_build::task::types::SubagentResult;
        let id = req.id.clone();
        let _ = req.result_tx.send(SubagentResult {
            success: true,
            output: std::sync::Arc::from("ok"),
            subagent_id: id.clone(),
            child_session_id: id,
            ..Default::default()
        });
    }

    #[tokio::test]
    async fn launch_completes_and_updates_tracker() {
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, _rx) = test_manager(Some(dir.path().to_path_buf()));
        let resolved = resolve_inline(
            "let meta = #{ name: \"t\", description: \"d\" };\ncomplete(\"done\");".into(),
        )
        .unwrap();
        let (run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

        let outcome = outcome_rx.await.unwrap();
        assert!(matches!(outcome, WorkflowOutcome::Completed { .. }));
        let state = manager.tracker.lock().get(&run_id).unwrap();
        assert_eq!(
            state.status,
            crate::session::workflow::tracker::WorkflowRunStatus::Complete
        );
        assert_eq!(state.result_summary.as_deref(), Some("done"));
        assert!(
            dir.path()
                .join("workflows")
                .join(&run_id)
                .join("script.rhai")
                .exists()
        );
    }

    #[tokio::test]
    async fn running_workflow_keeps_session_active_work_nonzero() {
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut rx) = test_manager(Some(dir.path().to_path_buf()));

        assert_eq!(
            manager.active_work.load(Ordering::Acquire),
            0,
            "no active work before any run launches"
        );

        let (_run_id, outcome_rx) = manager
            .launch(resolve_inline(parallel_n_script(1)).unwrap(), spec())
            .unwrap();
        let req = recv_spawn(&mut rx).await;
        assert!(
            manager.active_work.load(Ordering::Acquire) > 0,
            "a running workflow must count toward the session's active work (GBT-6282)"
        );

        complete_spawn(req);
        assert!(matches!(
            outcome_rx.await.unwrap(),
            WorkflowOutcome::Completed { .. }
        ));
        for _ in 0..200 {
            if manager.active_work.load(Ordering::Acquire) == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            manager.active_work.load(Ordering::Acquire),
            0,
            "active work returns to zero once the run completes"
        );
    }

    #[tokio::test]
    async fn plain_resume_uses_immutable_script_not_edited_projection() {
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, _rx) = test_manager(Some(dir.path().to_path_buf()));
        let script = "let meta = #{ name: \"t\", description: \"d\" };\nawait_user(\"user\", \"pause\");\ncomplete(\"original\");";
        let (run_id, outcome_rx) = manager
            .launch(resolve_inline(script.into()).unwrap(), spec())
            .unwrap();
        assert!(matches!(
            outcome_rx.await.unwrap(),
            WorkflowOutcome::Paused { .. }
        ));
        std::fs::write(
            manager.script_copy_path(&run_id).unwrap(),
            "let meta = #{ name: \"t\", description: \"d\" };\ncomplete(\"edited\");",
        )
        .unwrap();

        let (_same_id, outcome_rx) = manager
            .launch(
                resolve_inline(
                    "let meta = #{ name: \"t\", description: \"d\" };\ncomplete(\"caller copy\");"
                        .into(),
                )
                .unwrap(),
                LaunchSpec {
                    resume_run_id: Some(run_id),
                    ..spec()
                },
            )
            .unwrap();
        match outcome_rx.await.unwrap() {
            WorkflowOutcome::Completed { result } => {
                assert_eq!(result, serde_json::json!("original"));
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn resume_reuses_immutable_launch_effort() {
        use xai_grok_tools::implementations::grok_build::task::types::SubagentEvent;

        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                      await_user(\"user\", \"pause\");\n\
                      let r = agent(\"after resume\");\n\
                      complete(r.output);";
        let (run_id, first_outcome) = manager
            .launch(
                resolve_inline(script.into()).unwrap(),
                LaunchSpec {
                    effort: Some(ReasoningEffort::High),
                    ..spec()
                },
            )
            .unwrap();
        assert!(matches!(
            first_outcome.await.unwrap(),
            WorkflowOutcome::Paused { .. }
        ));

        let (_same_id, resumed_outcome) = manager
            .launch(
                resolve_inline(script.into()).unwrap(),
                LaunchSpec {
                    effort: None,
                    resume_run_id: Some(run_id),
                    ..spec()
                },
            )
            .unwrap();
        let SubagentEvent::Spawn(req) = subagent_rx.recv().await.expect("resumed spawn") else {
            panic!("expected resumed spawn event");
        };
        assert_eq!(
            req.runtime_overrides.reasoning_effort.as_deref(),
            Some("high")
        );
        complete_spawn(req);
        assert!(matches!(
            resumed_outcome.await.unwrap(),
            WorkflowOutcome::Completed { .. }
        ));
    }

    #[tokio::test]
    async fn pause_eagerly_marks_user_paused() {
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, _rx) = test_manager(Some(dir.path().to_path_buf()));
        let run_id = "wf_pause_eager".to_string();
        manager
            .store
            .register(
                &run_id,
                "let meta = #{ name: \"t\", description: \"d\" };",
                &serde_json::json!({}),
                None,
            )
            .unwrap();
        manager.tracker.lock().start_run(
            run_id.clone(),
            "t".into(),
            "obj".into(),
            Vec::new(),
            None,
            None,
        );
        let (_done_tx, done_rx) = oneshot::channel();
        manager.test_insert_active_run(run_id.clone(), done_rx);

        assert_eq!(
            manager.tracker.lock().get(&run_id).unwrap().status,
            crate::session::workflow::tracker::WorkflowRunStatus::Active,
        );
        assert!(manager.pause(&run_id));
        let state = manager.tracker.lock().get(&run_id).unwrap();
        assert_eq!(
            state.status,
            crate::session::workflow::tracker::WorkflowRunStatus::UserPaused,
            "pause() must eagerly mark UserPaused so status is not still Active"
        );
        assert!(!manager.active.contains_key(&run_id));
    }

    #[tokio::test]
    async fn resume_reconciles_agents_used_from_journal_no_double_charge() {
        use xai_grok_tools::implementations::grok_build::task::types::{
            SubagentCancelOutcome, SubagentEvent, SubagentResult,
        };

        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let script = "let meta = #{ name: \"t\", description: \"d\" };\nlet r = agent(\"work\");\ncomplete(r.output);";
        let (run_id, outcome_rx) = manager
            .launch(resolve_inline(script.into()).unwrap(), spec())
            .unwrap();

        let SubagentEvent::Spawn(_first) = subagent_rx.recv().await.expect("first spawn") else {
            panic!("expected spawn event");
        };
        assert_eq!(
            manager.tracker.lock().get(&run_id).unwrap().agents_used,
            1,
            "the live agent reserves one slot before it spawns"
        );

        assert!(manager.pause(&run_id));
        assert!(matches!(
            outcome_rx.await.unwrap(),
            WorkflowOutcome::Cancelled
        ));
        assert_eq!(
            manager.tracker.lock().get(&run_id).unwrap().agents_used,
            1,
            "cancel tears the host down before the release lands, so the reserved slot leaks in memory"
        );

        let (_resumed_id, outcome_rx) = manager
            .launch(
                resolve_inline(script.into()).unwrap(),
                LaunchSpec {
                    resume_run_id: Some(run_id.clone()),
                    ..spec()
                },
            )
            .unwrap();
        let SubagentEvent::Spawn(req) = subagent_rx.recv().await.expect("respawned agent") else {
            panic!("expected respawn event");
        };
        let id = req.id.clone();
        let _ = req.result_tx.send(SubagentResult {
            success: true,
            output: std::sync::Arc::from("resumed output"),
            subagent_id: id,
            ..Default::default()
        });
        assert!(matches!(
            outcome_rx.await.unwrap(),
            WorkflowOutcome::Completed { .. }
        ));

        assert_eq!(
            manager.tracker.lock().get(&run_id).unwrap().agents_used,
            1,
            "resume reconciles agents_used from the journal (0 journaled) then re-reserves once; \
             without the reconcile the leaked slot double-charges to 2"
        );
    }

    #[tokio::test]
    async fn failed_run_resumes_and_reexecutes_failed_host_call_live() {
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, _rx) = test_manager(Some(dir.path().to_path_buf()));
        let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                      let content = read_scratch_file(\"data.txt\");\n\
                      complete(content);";
        let (run_id, outcome_rx) = manager
            .launch(resolve_inline(script.into()).unwrap(), spec())
            .unwrap();
        match outcome_rx.await.unwrap() {
            WorkflowOutcome::Failed { error } => {
                assert!(error.contains("scratch"), "{error}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            manager.tracker.lock().get(&run_id).unwrap().status,
            crate::session::workflow::tracker::WorkflowRunStatus::Failed
        );
        let legacy_journal_path = dir
            .path()
            .join("workflows")
            .join(&run_id)
            .join("journal.jsonl");
        assert!(
            !legacy_journal_path.exists(),
            "workflows/<id>/journal.jsonl must be retired"
        );
        let fold_after_fail = manager.current_fold_state().unwrap();
        assert!(
            fold_after_fail
                .steps
                .keys()
                .any(|id| id.0.starts_with(&format!("wf-err:{run_id}:0:"))),
            "uncaught host error must be durably logged as a failed audit step without advancing workflow_seq"
        );
        assert!(
            !fold_after_fail.workflows.contains_key(&run_id),
            "uncaught trailing host error must not consume workflow_seq"
        );

        let scratch = dir.path().join("workflows").join(&run_id).join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("data.txt"), "hello").unwrap();

        let (_same_id, outcome_rx) = manager
            .launch(
                resolve_inline(script.into()).unwrap(),
                LaunchSpec {
                    resume_run_id: Some(run_id.clone()),
                    ..spec()
                },
            )
            .unwrap();
        match outcome_rx.await.unwrap() {
            WorkflowOutcome::Completed { result } => {
                assert_eq!(
                    result,
                    serde_json::json!("hello"),
                    "the failed host call must go live instead of replaying the sentinel"
                );
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        assert_eq!(
            manager.tracker.lock().get(&run_id).unwrap().status,
            crate::session::workflow::tracker::WorkflowRunStatus::Complete
        );
        assert!(
            !legacy_journal_path.exists(),
            "no legacy journal.jsonl file may be written on resume"
        );
        let fold_after_complete = manager.current_fold_state().unwrap();
        assert_eq!(
            fold_after_complete.workflows[&run_id].next_seq, 1,
            "resumed host call must commit durably at seq 0"
        );
    }

    #[tokio::test]
    async fn completed_and_interrupted_runs_are_not_resumable() {
        use xai_grok_tools::implementations::grok_build::task::types::{
            SubagentCancelOutcome, SubagentEvent, SubagentResult,
        };

        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let script = "let meta = #{ name: \"t\", description: \"d\" };\nlet a = agent(\"step one\");\ncomplete(a.output);";
        let (run_id, outcome_rx) = manager
            .launch(resolve_inline(script.into()).unwrap(), spec())
            .unwrap();
        let SubagentEvent::Spawn(req) = subagent_rx.recv().await.expect("first spawn") else {
            panic!("expected spawn event");
        };
        let id = req.id.clone();
        let _ = req.result_tx.send(SubagentResult {
            success: true,
            output: std::sync::Arc::from("one"),
            subagent_id: id,
            ..Default::default()
        });
        assert!(matches!(
            outcome_rx.await.unwrap(),
            WorkflowOutcome::Completed { .. }
        ));

        let state = manager.tracker.lock().get(&run_id).unwrap();
        for status in [
            crate::session::workflow::tracker::WorkflowRunStatus::Complete,
            crate::session::workflow::tracker::WorkflowRunStatus::Interrupted,
        ] {
            let mut restored = state.clone();
            restored.status = status;
            let original_tracker = manager.tracker.clone();
            manager.tracker = Arc::new(parking_lot::Mutex::new(WorkflowTracker::from_snapshot(
                vec![restored],
            )));
            let err = manager
                .launch(
                    resolve_inline(script.into()).unwrap(),
                    LaunchSpec {
                        resume_run_id: Some(run_id.clone()),
                        ..spec()
                    },
                )
                .unwrap_err();
            manager.tracker = original_tracker;
            assert!(
                matches!(err, LaunchError::NotResumable(_)),
                "{status:?}: {err}"
            );
        }

        let mut cancelled = state.clone();
        cancelled.status = crate::session::workflow::tracker::WorkflowRunStatus::Cancelled;
        manager.tracker = Arc::new(parking_lot::Mutex::new(WorkflowTracker::from_snapshot(
            vec![cancelled],
        )));
        manager
            .launch(
                resolve_inline(script.into()).unwrap(),
                LaunchSpec {
                    resume_run_id: Some(run_id.clone()),
                    ..spec()
                },
            )
            .expect("cancelled /workflow stop runs stay resumable from the journal");
    }

    #[tokio::test]
    async fn shutdown_timeout_marks_active_run_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, _rx) = test_manager(Some(dir.path().to_path_buf()));
        let run_id = "wf_timeout".to_string();
        manager
            .store
            .register(
                &run_id,
                "let meta = #{ name: \"t\", description: \"d\" };",
                &serde_json::json!({}),
                None,
            )
            .unwrap();
        manager.tracker.lock().start_run(
            run_id.clone(),
            "t".into(),
            "obj".into(),
            Vec::new(),
            None,
            None,
        );
        let (_done_tx, done_rx) = oneshot::channel();
        manager.test_insert_active_run(run_id.clone(), done_rx);

        let result = manager
            .cancel_all_and_drain(std::time::Duration::from_millis(1))
            .await;
        assert_eq!(result.unwrap_err(), vec![run_id.clone()]);
        let state = manager.tracker.lock().get(&run_id).unwrap();
        assert_eq!(
            state.status,
            crate::session::workflow::tracker::WorkflowRunStatus::Interrupted
        );
        assert!(!state.status.is_paused());
    }

    #[tokio::test]
    async fn workflow_spawns_await_to_completion() {
        use xai_grok_tools::implementations::grok_build::task::types::{
            ModelOverrideProvenance, SubagentEvent, SubagentResult,
        };

        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let resolved = resolve_inline(
            "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"work\");\n\
             complete(r.output);"
                .into(),
        )
        .unwrap();
        let (_run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

        let spawn_req = subagent_rx.recv().await.expect("spawn event");
        let SubagentEvent::Spawn(req) = spawn_req else {
            panic!("expected spawn event");
        };
        assert!(
            req.await_to_completion,
            "workflow agent spawns must disable the ordinary task-tool await budget"
        );
        assert!(
            req.owner.is_workflow(),
            "workflow agent spawns must carry run lifecycle ownership"
        );
        assert_eq!(
            req.runtime_overrides.model_override_provenance,
            ModelOverrideProvenance::Tool {
                selection: Default::default(),
            },
            "script model overrides are untrusted tool provenance"
        );
        assert_eq!(req.runtime_overrides.reasoning_effort, None);
        let id = req.id.clone();
        let _ = req.result_tx.send(SubagentResult {
            success: true,
            output: std::sync::Arc::from("slow but done"),
            subagent_id: id,
            ..Default::default()
        });
        let outcome = outcome_rx.await.unwrap();
        assert!(matches!(outcome, WorkflowOutcome::Completed { .. }));
    }

    #[tokio::test]
    async fn launch_effort_applies_to_children_and_child_override_wins() {
        use xai_grok_tools::implementations::grok_build::task::types::SubagentEvent;

        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let resolved = resolve_inline(
            "let meta = #{ name: \"t\", description: \"d\" };\n\
             let results = parallel([\n\
                 #{ prompt: \"inherits\" },\n\
                 #{ prompt: \"overrides\", effort: \"LoW\" },\n\
             ]);\n\
             complete(results.len());"
                .into(),
        )
        .unwrap();
        let (_run_id, outcome_rx) = manager
            .launch(
                resolved,
                LaunchSpec {
                    effort: Some(ReasoningEffort::High),
                    ..spec()
                },
            )
            .unwrap();

        let mut efforts = HashMap::new();
        for _ in 0..2 {
            let SubagentEvent::Spawn(req) = subagent_rx.recv().await.expect("spawn") else {
                panic!("expected spawn event");
            };
            efforts.insert(
                req.request.prompt.clone(),
                req.request.runtime_overrides.reasoning_effort.clone(),
            );
            complete_spawn(req);
        }
        assert_eq!(
            efforts.get("inherits").and_then(Option::as_deref),
            Some("high")
        );
        assert_eq!(
            efforts.get("overrides").and_then(Option::as_deref),
            Some("low")
        );
        assert!(matches!(
            outcome_rx.await.unwrap(),
            WorkflowOutcome::Completed { .. }
        ));
    }

    #[tokio::test]
    async fn agent_rejects_invalid_effort_before_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let resolved = resolve_inline(
            "let meta = #{ name: \"t\", description: \"d\" };\n\
             agent(\"work\", #{ effort: \"turbo\" });"
                .into(),
        )
        .unwrap();
        let (_run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

        match outcome_rx.await.unwrap() {
            WorkflowOutcome::Failed { error } => {
                assert!(error.contains("invalid workflow agent effort"), "{error}");
                assert!(error.contains("turbo"), "{error}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(
            subagent_rx.try_recv().is_err(),
            "invalid effort must not reach the coordinator"
        );
    }

    #[tokio::test]
    async fn parallel_nulls_invalid_child_effort_without_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let resolved = resolve_inline(
            "let meta = #{ name: \"t\", description: \"d\" };\n\
             let results = parallel([#{ prompt: \"work\", effort: \"turbo\" }]);\n\
             complete(results);"
                .into(),
        )
        .unwrap();
        let (_run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

        match outcome_rx.await.unwrap() {
            WorkflowOutcome::Completed { result } => {
                assert_eq!(result, serde_json::json!([null]));
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        assert!(
            subagent_rx.try_recv().is_err(),
            "invalid effort must not reach the coordinator"
        );
    }

    #[tokio::test]
    async fn active_run_admission_is_bounded_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                      let r = agent(\"work\");\ncomplete(r.output);";
        let mut outcomes = Vec::new();
        let mut spawned = Vec::new();
        for _ in 0..WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION {
            let (_, outcome) = manager
                .launch(resolve_inline(script.into()).unwrap(), spec())
                .unwrap();
            outcomes.push(outcome);
            spawned.push(subagent_rx.recv().await.expect("spawn event"));
        }
        let error = manager
            .launch(resolve_inline(script.into()).unwrap(), spec())
            .unwrap_err();
        assert!(matches!(error, LaunchError::TooManyActiveRuns));
        drop(spawned);
        let _ = manager
            .cancel_all_and_drain(std::time::Duration::from_secs(1))
            .await;
        drop(outcomes);
    }

    #[tokio::test]
    async fn retiring_runs_still_consume_session_admission() {
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, _subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let mut done_senders = Vec::new();
        for index in 0..WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION {
            let (done_tx, done_rx) = oneshot::channel();
            manager
                .retiring
                .push((format!("retiring-{index}"), done_rx));
            done_senders.push(done_tx);
            assert_eq!(manager.retiring.len(), index + 1);
        }

        let resolved = resolve_inline(
            "let meta = #{ name: \"t\", description: \"d\" };\ncomplete(\"done\");".into(),
        )
        .unwrap();
        assert!(matches!(
            manager.launch(resolved, spec()).unwrap_err(),
            LaunchError::TooManyActiveRuns
        ));

        done_senders.pop().unwrap().send(()).unwrap();
        manager.reap_terminal_runs();
        assert_eq!(
            manager.retiring.len(),
            WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION - 1
        );
        assert!(
            manager.active.len().saturating_add(manager.retiring.len())
                < WORKFLOW_MAX_ACTIVE_RUNS_PER_SESSION
        );
        drop(done_senders);
    }

    #[tokio::test]
    async fn untrusted_workflow_cannot_fork_parent_context() {
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let resolved = resolve_inline(
            "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"work\", #{ fork_context: true });\n\
             complete(r.output);"
                .into(),
        )
        .unwrap();
        let (_run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

        match outcome_rx.await.unwrap() {
            WorkflowOutcome::Failed { error } => {
                assert!(error.contains("fork_context is restricted to built-in workflows"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(
            subagent_rx.try_recv().is_err(),
            "rejected fork_context must not reach the coordinator"
        );
    }

    #[tokio::test]
    async fn output_schema_stays_host_side_with_one_corrective_retry() {
        use xai_grok_tools::implementations::grok_build::task::types::{
            SubagentCancelOutcome, SubagentEvent, SubagentResult,
        };

        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let resolved = resolve_inline(
            "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"scan\", #{ output_schema: #{ \"type\": \"object\", \
             \"required\": [\"ok\"], \"properties\": #{ \"ok\": #{ \"type\": \"boolean\" } } } });\n\
             complete(r.output.ok);"
                .into(),
        )
        .unwrap();
        let (_run_id, outcome_rx) = manager
            .launch(
                resolved,
                LaunchSpec {
                    agent_budget: Some(5),
                    ..spec()
                },
            )
            .unwrap();

        let SubagentEvent::Spawn(req) = subagent_rx.recv().await.expect("first spawn") else {
            panic!("expected spawn event");
        };
        assert!(
            req.runtime_overrides.output_schema.is_none(),
            "schema must not be passed to the child runtime"
        );
        assert!(
            req.prompt.contains("<output-contract>"),
            "prompt must carry the schema contract"
        );
        assert!(req.resume_from.is_none());
        assert_eq!(req.runtime_overrides.output_token_budget, None);
        let first_id = req.id.clone();
        let _ = req.result_tx.send(SubagentResult {
            success: true,
            output: std::sync::Arc::from("All files scanned, nothing found."),
            subagent_id: first_id.clone(),
            child_session_id: first_id.clone(),
            tokens_used: 100,
            output_tokens_used: 100,
            total_tokens_used: 100,
            ..Default::default()
        });

        let SubagentEvent::Spawn(retry) = subagent_rx.recv().await.expect("corrective retry")
        else {
            panic!("expected retry spawn event");
        };
        assert_eq!(retry.resume_from.as_deref(), Some(first_id.as_str()));
        assert!(retry.prompt.contains("did not satisfy the output contract"));
        assert_eq!(retry.runtime_overrides.output_token_budget, None);
        let retry_id = retry.id.clone();
        let _ = retry.result_tx.send(SubagentResult {
            success: true,
            output: std::sync::Arc::from("```json\n{\"ok\": true}\n```"),
            subagent_id: retry_id.clone(),
            child_session_id: retry_id,
            tokens_used: 50,
            output_tokens_used: 50,
            total_tokens_used: 50,
            ..Default::default()
        });

        let outcome = outcome_rx.await.unwrap();
        match outcome {
            WorkflowOutcome::Completed { result } => {
                assert_eq!(result, serde_json::json!(true));
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        let state = manager.tracker.lock().list().into_iter().next().unwrap();
        assert_eq!(state.agents_used, 1, "schema retry is one logical agent");
        assert_eq!(state.agent_budget, Some(5));
    }

    #[tokio::test]
    async fn explicit_max_output_tokens_is_ignored_and_run_charges_totals() {
        use xai_grok_tools::implementations::grok_build::task::types::{
            SubagentCancelOutcome, SubagentEvent, SubagentResult,
        };

        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let resolved = resolve_inline(
            "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"work\", #{ max_output_tokens: 900 });\n\
             complete(r.output);"
                .into(),
        )
        .unwrap();
        let (run_id, outcome_rx) = manager
            .launch(
                resolved,
                LaunchSpec {
                    agent_budget: Some(2),
                    ..spec()
                },
            )
            .unwrap();
        let SubagentEvent::Spawn(req) = subagent_rx.recv().await.expect("spawn") else {
            panic!("expected spawn");
        };
        assert_eq!(req.runtime_overrides.output_token_budget, None);
        let id = req.id.clone();
        let _ = req.result_tx.send(SubagentResult {
            success: true,
            output: std::sync::Arc::from("done"),
            subagent_id: id.clone(),
            child_session_id: id,
            output_tokens_used: 120,
            total_tokens_used: 120,
            ..Default::default()
        });
        assert!(matches!(
            outcome_rx.await.unwrap(),
            WorkflowOutcome::Completed { .. }
        ));
        let state = manager.tracker.lock().get(&run_id).unwrap();
        assert_eq!(state.agents_used, 1);
        assert_eq!(state.agent_budget, Some(2));
    }

    #[tokio::test]
    async fn children_spawn_without_output_clamp() {
        use xai_grok_tools::implementations::grok_build::task::types::{
            SubagentCancelOutcome, SubagentEvent, SubagentResult,
        };

        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let resolved = resolve_inline(
            "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"work\");\ncomplete(r.output);"
                .into(),
        )
        .unwrap();
        let (_run_id, _outcome_rx) = manager.launch(resolved, spec()).unwrap();
        let SubagentEvent::Spawn(req) = subagent_rx.recv().await.expect("spawn") else {
            panic!("expected spawn");
        };
        assert_eq!(req.runtime_overrides.output_token_budget, None);
        let id = req.id.clone();
        let _ = req.result_tx.send(SubagentResult {
            success: true,
            output: std::sync::Arc::from("done"),
            subagent_id: id.clone(),
            child_session_id: id,
            output_tokens_used: 1,
            ..Default::default()
        });
    }

    #[tokio::test]
    async fn control_run_refuses_to_stop_a_budget_limited_run_so_resume_still_needs_a_raised_cap() {
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                      let r = agent(\"work\");\ncomplete(r.output);";
        let (run_id, _outcome) = manager
            .launch(resolve_inline(script.into()).unwrap(), spec())
            .unwrap();
        let _child = recv_spawn(&mut subagent_rx).await;
        manager.tracker.lock().apply_outcome(
            &run_id,
            &WorkflowOutcome::BudgetExceeded {
                message: "budget".into(),
            },
        );

        assert_eq!(
            manager
                .control_run(&run_id, WorkflowControl::Stop)
                .unwrap_err(),
            ControlError::NotApplicable {
                name: "t".to_owned(),
                status: WorkflowRunStatus::BudgetLimited,
                control: WorkflowControl::Stop,
            }
        );
        assert_eq!(
            manager.tracker.lock().get(&run_id).unwrap().status,
            WorkflowRunStatus::BudgetLimited
        );
        let resume = LaunchSpec {
            resume_run_id: Some(run_id.clone()),
            ..spec()
        };
        assert!(matches!(
            manager
                .launch(resolve_inline(script.into()).unwrap(), resume)
                .unwrap_err(),
            LaunchError::BudgetNotRaised { .. }
        ));
    }

    #[tokio::test]
    async fn control_run_refuses_to_pause_an_engine_paused_run() {
        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let script = "let meta = #{ name: \"t\", description: \"d\" };\n\
                      let r = agent(\"work\");\ncomplete(r.output);";
        let (run_id, _outcome) = manager
            .launch(resolve_inline(script.into()).unwrap(), spec())
            .unwrap();
        let _child = recv_spawn(&mut subagent_rx).await;
        manager.tracker.lock().apply_outcome(
            &run_id,
            &WorkflowOutcome::Paused {
                kind: xai_workflow::PauseKind::BackOff,
                message: "backing off".into(),
            },
        );

        // The run is still in `active`, so a bare pause() would report success without changing anything.
        assert_eq!(
            manager
                .control_run(&run_id, WorkflowControl::Pause)
                .unwrap_err(),
            ControlError::NotApplicable {
                name: "t".to_owned(),
                status: WorkflowRunStatus::BackOffPaused,
                control: WorkflowControl::Pause,
            }
        );
        assert_eq!(
            manager.tracker.lock().get(&run_id).unwrap().status,
            WorkflowRunStatus::BackOffPaused
        );
    }

    #[tokio::test]
    async fn backgrounded_stub_fails_loudly() {
        use xai_grok_tools::implementations::grok_build::task::types::{
            SubagentCancelOutcome, SubagentEvent, SubagentResult,
        };

        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        let resolved = resolve_inline(
            "let meta = #{ name: \"t\", description: \"d\" };\n\
             let r = agent(\"work\");\n\
             complete(r.output);"
                .into(),
        )
        .unwrap();
        let (run_id, outcome_rx) = manager.launch(resolved, spec()).unwrap();

        let spawn_req = subagent_rx.recv().await.expect("spawn event");
        let SubagentEvent::Spawn(req) = spawn_req else {
            panic!("expected spawn event");
        };
        let id = req.id.clone();
        let _ = req.result_tx.send(SubagentResult {
            backgrounded: true,
            subagent_id: id,
            ..Default::default()
        });
        let outcome = outcome_rx.await.unwrap();
        match outcome {
            WorkflowOutcome::Failed { error } => {
                assert!(
                    error.contains("auto-backgrounded"),
                    "distinct engine-bug message expected, got: {error}"
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        let state = manager.tracker.lock().get(&run_id).unwrap();
        assert_eq!(
            state.status,
            crate::session::workflow::tracker::WorkflowRunStatus::Failed
        );
    }

    #[tokio::test]
    async fn parallel_panel_respects_concurrency_cap() {
        const CAP: usize = 2;
        const N: usize = 6;

        let dir = tempfile::tempdir().unwrap();
        let (mut manager, mut subagent_rx) = test_manager(Some(dir.path().to_path_buf()));
        manager.test_set_max_concurrent_agents(CAP);
        let (_run_id, outcome_rx) = manager
            .launch(resolve_inline(parallel_n_script(N)).unwrap(), spec())
            .unwrap();

        let mut live = Vec::new();
        for _ in 0..CAP {
            live.push(recv_spawn(&mut subagent_rx).await);
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(150), subagent_rx.recv())
                .await
                .is_err(),
            "more than {CAP} children were live"
        );

        let mut completed = 0usize;
        while completed + live.len() < N {
            complete_spawn(live.remove(0));
            completed += 1;
            live.push(recv_spawn(&mut subagent_rx).await);
        }
        for req in live {
            complete_spawn(req);
        }

        match outcome_rx.await.unwrap() {
            WorkflowOutcome::Completed { result } => assert_eq!(result, serde_json::json!(N)),
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn layer4a_workflow_persists_cas_state_doc_and_warm_schema_retry_without_double_budget_charge() {
        use crate::session::persistence::{
            TestGrokHomeGuard,
            store_actor::tests::test_store,
        };
        use xai_grok_tools::implementations::grok_build::task::types::{
            SubagentCancelOutcome, SubagentEvent, SubagentResult,
        };

        let (home, handle, _chat, dir) = test_store().await;
        let _guard = TestGrokHomeGuard::set(home.path());
        let persist_tx = handle.tx.clone();
        let (subagent_tx, mut raw_rx) = mpsc::unbounded_channel();
        let (event_tx, mut subagent_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(event) = raw_rx.recv().await {
                match event {
                    SubagentEvent::Cancel(request) => {
                        let _ = request.respond_to.send(SubagentCancelOutcome::Cancelled);
                    }
                    other => {
                        if event_tx.send(other).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
        let store = WorkflowRunStore::with_replay_host(Some(dir.clone()), persist_tx.clone());
        let notify = WorkflowNotifySender::new(
            agent_client_protocol::SessionId::new("test-session"),
            xai_acp_lib::AcpAgentGatewaySender::new(gateway_tx),
            persist_tx.clone(),
            store.clone(),
        );
        let tracker = Arc::new(parking_lot::Mutex::new(WorkflowTracker::default()));
        let mut manager = WorkflowManager::new(
            "test-session".into(),
            Some(dir.clone()),
            std::env::temp_dir(),
            tracker.clone(),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            store.clone(),
            notify,
            subagent_tx,
            Arc::new(|_, _, _| {}),
            mpsc::unbounded_channel().0,
            HashMap::new(),
            crate::session::workflow::host_service::DEFAULT_WORKFLOW_MAX_CONCURRENT_AGENTS,
            LatchedTaskModelSelection::default(),
        );

        let script = r#"
            let meta = #{ name: "schema-retry", description: "d" };
            let r = agent("produce json", #{
                capability_mode: "read-only",
                output_schema: #{
                    type: "object",
                    properties: #{ answer: #{ type: "string" } },
                    required: ["answer"]
                }
            });
            complete(r.output.answer);
        "#;
        let (run_id, outcome_rx) = manager
            .launch(resolve_inline(script.into()).unwrap(), spec())
            .unwrap();

        // Attempt 1 returns invalid JSON -> triggers warm schema-retry follow-up.
        let first = recv_spawn(&mut subagent_rx).await;
        let first_child_id = first.request.id.clone();
        assert!(first.request.resume_from.is_none());
        let _ = first.result_tx.send(SubagentResult {
            subagent_id: first_child_id.clone(),
            child_session_id: first_child_id.clone(),
            output: "not valid json".into(),
            success: true,
            ..Default::default()
        });

        // Attempt 2 must resume the same child_session_id and NOT re-fork.
        let second = recv_spawn(&mut subagent_rx).await;
        assert_eq!(
            second.request.resume_from.as_deref(),
            Some(first_child_id.as_str()),
            "warm schema-retry follow-up must preserve resume_child"
        );
        assert!(!second.request.fork_context);
        let second_id = second.request.id.clone();
        let _ = second.result_tx.send(SubagentResult {
            subagent_id: second_id.clone(),
            child_session_id: second_id,
            output: "```json\n{\"answer\":\"ok\"}\n```".into(),
            success: true,
            ..Default::default()
        });

        match outcome_rx.await.unwrap() {
            WorkflowOutcome::Completed { result } => assert_eq!(result, serde_json::json!("ok")),
            other => panic!("expected Completed, got {other:?}"),
        }

        // Verify zero legacy workflows/<run_id>/journal.jsonl exists.
        assert!(!dir.join("workflows").join(&run_id).join("journal.jsonl").exists());

        // Verify Layer 4A step_fold state on disk:
        // 1) Agent step has attempts == 2, checkpointed resume_child, and 1 BudgetLease (no double-charge).
        // 2) WorkflowHostCall seq 0 is settled in fold.workflows[&run_id].
        // 3) StateDocUpdated for workflow:<run_id> + CAS blobs are durably persisted.
        let final_state = tracker.lock().get(&run_id).unwrap();
        store.persist_state_doc_durable(&final_state).await.unwrap();
        let fold = crate::session::storage::journal_v2::read_step_state(
            &dir,
            crate::session::storage::journal_v2::DEFAULT_MAX_CRASH_RESTARTS,
        )
        .unwrap();
        assert_eq!(folded_agents_used(&run_id, &fold), 1);
        let agent_step = fold
            .steps
            .values()
            .find(|s| s.step_id.0.starts_with(&format!("wf:{run_id}:agent:")))
            .expect("agent step must be recorded in Layer 4A");
        assert_eq!(agent_step.attempts, 2, "warm schema retry must be attempt 2 on same step");
        assert!(
            agent_step.last_checkpoint_blob.is_some(),
            "attempt 1 must checkpoint resume_child before retry"
        );
        let ckpt_bytes = crate::session::storage::journal_v2::read_cas_blob(
            &dir,
            &agent_step.last_checkpoint_blob.unwrap(),
        )
        .unwrap();
        let ckpt_json: serde_json::Value = serde_json::from_slice(&ckpt_bytes).unwrap();
        assert_eq!(ckpt_json["resume_child"], first_child_id);
        assert_eq!(fold.workflows[&run_id].next_seq, 1);
        assert!(
            fold.state_docs
                .contains_key(&crate::session::workflow::store::workflow_state_doc_key(
                    &run_id
                ))
        );
        // Drain any trailing subagent cancel events cleanly.
        while let Ok(SubagentEvent::Cancel(req)) = subagent_rx.try_recv() {
            let _ = req.respond_to.send(SubagentCancelOutcome::Cancelled);
        }
    }

    #[test]
    fn f01_hydrate_entries_from_fold_refuses_interrupted_workflow_call() {
        let mut fold = StepFoldState::default();
        let req_hash = *blake3::hash(b"req").as_bytes();
        let lane_key = xai_grok_session_kernel::frame::workflow_lane_key(
            xai_grok_session_kernel::frame::workflow_root_lane_key("wf-int"),
            0,
            "spawn_agent",
            req_hash,
        );
        fold.workflows.insert(
            "wf-int".into(),
            xai_grok_session_kernel::step_fold::WorkflowReplayState {
                next_seq: 1,
                lane_key,
                settled_calls: std::collections::BTreeMap::from([(
                    0,
                    xai_grok_session_kernel::step_fold::WorkflowCallRecord {
                        step_id: StepId::new("wf:wf-int:seq:0"),
                        workflow_seq: 0,
                        call_kind: "spawn_agent".into(),
                        request_hash: req_hash,
                        lane_key,
                        outcome: Some(StepOutcome::Interrupted {
                            partial_blob: None,
                            attempts: 1,
                        }),
                    },
                )]),
            },
        );
        let err = hydrate_entries_from_fold("wf-int", &fold, None, &HashMap::new()).unwrap_err();
        assert!(matches!(err, LaunchError::Journal(_)));
    }

    #[test]
    fn r14_folded_agents_used_excludes_cancelled_released_but_keeps_charged_and_succeeded() {
        use xai_grok_session_kernel::frame::{BudgetLease, ReplayPolicy};
        use xai_grok_session_kernel::step_fold::{LeaseStatus, StepPhase, StepRecord};

        let mut fold = StepFoldState::default();
        let mk_record = |id: &str, lease_id: &str, lease_status: LeaseStatus, outcome: StepOutcome| {
            StepRecord {
                step_id: StepId::new(id),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::SubagentInvocation {
                    child_session_id: id.into(),
                    detached: false,
                },
                replay: ReplayPolicy::Never,
                phase: StepPhase::Settled,
                attempts: 1,
                active_attempt: None,
                crash_restarts: 0,
                output_count: 0,
                cancel_requested: false,
                budget_lease: Some(BudgetLease {
                    lease_id: lease_id.into(),
                    agent_spawn_grant: 1,
                }),
                lease_status,
                args_digest: [0u8; 32],
                park_reason: None,
                wake_at_ms: None,
                signal_keys: Vec::new(),
                ready_to_resume: false,
                last_checkpoint_blob: None,
                pending_outcome: None,
                outcome: Some(outcome),
            }
        };
        // Cancelled + Released must NOT count against resumed budget.
        fold.steps.insert(
            StepId::new("wf:r1:agent:c1"),
            mk_record(
                "wf:r1:agent:c1",
                "wf:r1:lease:c1",
                LeaseStatus::Released,
                StepOutcome::Cancelled,
            ),
        );
        // Succeeded + Released counts once.
        fold.steps.insert(
            StepId::new("wf:r1:agent:s1"),
            mk_record(
                "wf:r1:agent:s1",
                "wf:r1:lease:s1",
                LeaseStatus::Released,
                StepOutcome::Succeeded { result: None },
            ),
        );
        // Interrupted + Charged counts once.
        fold.steps.insert(
            StepId::new("wf:r1:agent:i1"),
            mk_record(
                "wf:r1:agent:i1",
                "wf:r1:lease:i1",
                LeaseStatus::Charged,
                StepOutcome::Interrupted {
                    partial_blob: None,
                    attempts: 1,
                },
            ),
        );
        assert_eq!(folded_agents_used("r1", &fold), 2);
    }
}
