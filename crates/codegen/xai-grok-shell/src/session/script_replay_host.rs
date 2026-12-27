//! Language-agnostic Layer 4A durable step execution host (`DIN-77`).
//!
//! Backs `xai-workflow` Rhai replay, all 5 interactive `PendingKind` human-in-the-loop
//! gates, parent-correlated subagent parking, and the `DIN-56` JS custom code-mode seam
//! through the single-writer `SessionStoreActor` and frozen `xai-grok-session-kernel`
//! `step_fold` transition engine.

use std::io;

use tokio::sync::mpsc;
use xai_grok_session_kernel::{
    frame::{
        AttemptId, Blake3Hash, BudgetLease, CasBlobRef, FrameClass, INLINE_LIMIT,
        JournalEntryKind, ParkReason, Payload, PendingKind, ReplayPolicy, SignalKey, StepEffect,
        StepId, StepOutcome, WakeReason, resolve_replay_policy, workflow_lane_key,
        workflow_root_lane_key,
    },
    step_fold::{StepFoldState, StepPhase},
};

use crate::session::persistence::{PersistenceMsg, store_actor};
use crate::session::storage::journal_v2::DEFAULT_MAX_CRASH_RESTARTS;

/// Deterministic domain-separated BLAKE3 seed for a sequential or parallel replay lane.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplayLaneSeed {
    pub lane_id: String,
    pub root_key: Blake3Hash,
}

impl ReplayLaneSeed {
    /// Seed the root lane for a workflow run (`blake3::derive_key("session-v2 workflow-root", ...)`).
    pub fn for_workflow_run(workflow_run_id: impl Into<String>) -> Self {
        let lane_id = workflow_run_id.into();
        let root_key = workflow_root_lane_key(&lane_id);
        Self { lane_id, root_key }
    }

    /// Derive an independent child lane key for a `parallel()` branch.
    pub fn for_parallel_lane(
        parent_lane_id: &str,
        parent_lane_key: Blake3Hash,
        lane_index: usize,
    ) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key("session-v2 parallel-lane");
        hasher.update(&parent_lane_key);
        hasher.update(&(lane_index as u64).to_le_bytes());
        let root_key = *hasher.finalize().as_bytes();
        Self {
            lane_id: format!("{parent_lane_id}:lane:{lane_index}"),
            root_key,
        }
    }

    /// Derive the next chained BLAKE3 `WorkflowHostCall` effect from `previous_lane_key`.
    pub fn next_workflow_call(
        workflow_run_id: impl Into<String>,
        previous_lane_key: Blake3Hash,
        workflow_seq: u64,
        call_kind: impl Into<String>,
        request_hash: Blake3Hash,
    ) -> StepEffect {
        StepEffect::workflow_host_call(
            workflow_run_id.into(),
            previous_lane_key,
            workflow_seq,
            call_kind.into(),
            request_hash,
        )
    }

    /// Advance a chained lane key without constructing a full `StepEffect`.
    pub fn advance_lane_key(
        previous_lane_key: Blake3Hash,
        workflow_seq: u64,
        call_kind: &str,
        request_hash: Blake3Hash,
    ) -> Blake3Hash {
        workflow_lane_key(previous_lane_key, workflow_seq, call_kind, request_hash)
    }
}

/// Request to durably intend and dispatch a Layer 4A step.
#[derive(Clone, Debug)]
pub struct StepIntentRequest {
    pub step_id: StepId,
    pub turn_id: u64,
    pub parent_step_id: Option<StepId>,
    pub detached: bool,
    pub effect: StepEffect,
    /// Tool contract opt-in (`ReplayPolicy::Safe` on the tool contract).
    pub tool_allows_safe: bool,
    /// Caller opt-in; resolved with double-keyed `resolve_replay_policy`.
    pub caller_requests_safe: bool,
    pub budget_lease: Option<BudgetLease>,
    pub args_bytes: Vec<u8>,
}

impl StepIntentRequest {
    pub fn resolved_replay_policy(&self) -> ReplayPolicy {
        resolve_replay_policy(self.tool_allows_safe, self.caller_requests_safe)
    }
}

/// Outcome of `ScriptReplayHost::intend_and_start`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StepDispatchDecision {
    /// Step was already durably settled; caller returns memoized outcome without re-executing.
    ReplaySettled(StepOutcome),
    /// Step is durably parked (e.g. human interaction, timer, signal, child steps); caller re-parks.
    ResumeParked {
        reason: ParkReason,
        wake_at_ms: Option<u64>,
        checkpoint_blob: Option<Blake3Hash>,
    },
    /// Step attempt was durably recorded; caller executes side effect live.
    ExecuteLive {
        step_id: StepId,
        attempt_id: AttemptId,
        attempt_no: u32,
    },
}

/// Rehydrated parked human interaction recovered from `StepFoldState` + CAS.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParkedHumanInteraction {
    pub step_id: StepId,
    pub kind: PendingKind,
    pub interaction_id: String,
    pub call_id: String,
    pub hook_name: Option<String>,
    pub prompt_payload_blob: Blake3Hash,
    pub prompt_payload_bytes: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum ScriptHostError {
    #[error("step store io: {0}")]
    Io(#[from] io::Error),
    #[error("replay divergence for step `{step_id}`: {reason}")]
    ReplayDivergence { step_id: String, reason: String },
    #[error("invalid step state for `{step_id}`: {reason}")]
    InvalidState { step_id: String, reason: String },
    #[error("invalid step input: {0}")]
    InvalidInput(String),
}

/// Language-agnostic durable step execution and replay host.
///
/// Serves both `xai-workflow` Rhai scripts and future `DIN-56` JS custom code-mode tools
/// (`CustomCodeModeTool`, `NestedToolCall`, `record_intermediate_output` for `notify()`,
/// and `park_step` for `Timer` / `ExternalSignal` / `ChildSteps`) over identical Layer 4A frames.
#[async_trait::async_trait]
pub trait ScriptReplayHost: Send + Sync {
    async fn intend_and_start(
        &self,
        intent: StepIntentRequest,
    ) -> Result<StepDispatchDecision, ScriptHostError>;

    async fn checkpoint_progress(
        &self,
        step_id: StepId,
        attempt_id: AttemptId,
        checkpoint_bytes: &[u8],
    ) -> Result<Blake3Hash, ScriptHostError>;

    async fn record_intermediate_output(
        &self,
        step_id: StepId,
        ordinal: u32,
        output_bytes: &[u8],
    ) -> Result<(), ScriptHostError>;

    async fn park_step(
        &self,
        step_id: StepId,
        reason: ParkReason,
        wake_at_ms: Option<u64>,
        signal_keys: Vec<SignalKey>,
        checkpoint_bytes: Option<&[u8]>,
    ) -> Result<(), ScriptHostError>;

    async fn park_human_interaction(
        &self,
        step_id: StepId,
        kind: PendingKind,
        interaction_id: String,
        call_id: String,
        hook_name: Option<String>,
        prompt_payload_json: &[u8],
    ) -> Result<Blake3Hash, ScriptHostError>;

    async fn deliver_signal(
        &self,
        target_step_id: StepId,
        key: SignalKey,
        delivery_id: String,
        payload_bytes: Option<&[u8]>,
    ) -> Result<(), ScriptHostError>;

    async fn settle_or_drain(
        &self,
        step_id: StepId,
        outcome: StepOutcome,
    ) -> Result<(), ScriptHostError>;
}

/// Session-scoped `ScriptReplayHost` backed by `SessionStoreActor` and `LocalJsonlCasStore`.
#[derive(Clone, Debug)]
pub struct SessionScriptReplayHost {
    persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
    max_crash_restarts: u8,
}

impl SessionScriptReplayHost {
    pub fn new(persistence_tx: mpsc::UnboundedSender<PersistenceMsg>) -> Self {
        Self {
            persistence_tx,
            max_crash_restarts: DEFAULT_MAX_CRASH_RESTARTS,
        }
    }

    pub fn persistence_tx(&self) -> &mpsc::UnboundedSender<PersistenceMsg> {
        &self.persistence_tx
    }

    /// Persist bytes as an immutable CAS blob and return its 32-byte BLAKE3 hash.
    pub async fn put_blob(&self, bytes: &[u8]) -> Result<Blake3Hash, ScriptHostError> {
        Ok(store_actor::put_cas_blob(&self.persistence_tx, bytes.to_vec()).await?)
    }

    /// Resolve an immutable CAS blob by its 32-byte BLAKE3 hash.
    pub async fn get_blob(&self, hash: Blake3Hash) -> Result<Vec<u8>, ScriptHostError> {
        Ok(store_actor::get_cas_blob(&self.persistence_tx, hash).await?)
    }

    /// Persist payload bytes into CAS if they exceed `INLINE_LIMIT`, otherwise inline them.
    pub async fn persist_payload(&self, bytes: &[u8]) -> Result<Payload, ScriptHostError> {
        if bytes.len() <= INLINE_LIMIT {
            Ok(Payload::Inline(bytes.to_vec()))
        } else {
            let _ = store_actor::put_cas_blob(&self.persistence_tx, bytes.to_vec()).await?;
            Ok(Payload::Cas(CasBlobRef::new(bytes)))
        }
    }

    /// Resolve either an inline or CAS-backed `Payload`.
    pub async fn resolve_payload(&self, payload: &Payload) -> Result<Vec<u8>, ScriptHostError> {
        Ok(store_actor::resolve_step_payload(&self.persistence_tx, payload.clone()).await?)
    }

    /// Read the current folded Layer 4A step state from the single-writer store actor.
    pub async fn fold_state(&self) -> Result<StepFoldState, ScriptHostError> {
        Ok(store_actor::step_fold_state(&self.persistence_tx).await?)
    }

    /// Commit `StepResumed` for a parked step.
    pub async fn resume_step(
        &self,
        step_id: StepId,
        wake: WakeReason,
    ) -> Result<StepFoldState, ScriptHostError> {
        Ok(store_actor::append_step_frame(
            &self.persistence_tx,
            FrameClass::InBand,
            JournalEntryKind::StepResumed { step_id, wake },
            self.max_crash_restarts,
        )
        .await?)
    }

    /// Start an additional attempt on a live/resumable step (for example, warm schema-retry
    /// follow-up on the same `WorkflowHostCall` step without double-charging `BudgetLease`).
    pub async fn start_retry_attempt(&self, step_id: StepId) -> Result<(AttemptId, u32), ScriptHostError> {
        let state = self.fold_state().await?;
        let record = state.steps.get(&step_id).ok_or_else(|| ScriptHostError::InvalidState {
            step_id: step_id.0.clone(),
            reason: "cannot start retry attempt for unknown step".to_owned(),
        })?;
        let attempt_no = record
            .attempts
            .checked_add(1)
            .ok_or_else(|| ScriptHostError::InvalidState {
                step_id: step_id.0.clone(),
                reason: "attempt counter overflow".to_owned(),
            })?;
        let attempt_id = AttemptId(u64::from(attempt_no));
        store_actor::append_step_frame(
            &self.persistence_tx,
            FrameClass::InBand,
            JournalEntryKind::StepAttemptStarted {
                step_id,
                attempt_id,
                attempt_no,
            },
            self.max_crash_restarts,
        )
        .await?;
        Ok((attempt_id, attempt_no))
    }

    /// Commit an out-of-band `StepCancelRequested` frame (`FrameClass::OutOfBand`).
    pub async fn request_cancel(
        &self,
        step_id: StepId,
        reason: impl Into<String>,
    ) -> Result<StepFoldState, ScriptHostError> {
        Ok(store_actor::append_step_frame(
            &self.persistence_tx,
            FrameClass::OutOfBand,
            JournalEntryKind::StepCancelRequested {
                step_id,
                reason: reason.into(),
            },
            self.max_crash_restarts,
        )
        .await?)
    }

    /// Persist a monotonically versioned state document (`StateDocUpdated`, `FrameClass::InBand`).
    pub async fn update_state_doc(
        &self,
        doc_key: impl Into<String>,
        bytes: &[u8],
    ) -> Result<u64, ScriptHostError> {
        let doc_key = doc_key.into();
        if doc_key.is_empty() {
            return Err(ScriptHostError::InvalidInput(
                "state doc key must not be empty".to_owned(),
            ));
        }
        let state = self.fold_state().await?;
        let next_revision = state
            .state_docs
            .get(&doc_key)
            .map_or(1, |head| head.revision.saturating_add(1));
        let payload = self.persist_payload(bytes).await?;
        store_actor::append_step_frame(
            &self.persistence_tx,
            FrameClass::InBand,
            JournalEntryKind::StateDocUpdated {
                doc_key,
                revision: next_revision,
                payload,
            },
            self.max_crash_restarts,
        )
        .await?;
        Ok(next_revision)
    }

    /// Read the latest revision and resolved payload bytes of a `StateDocUpdated` document.
    pub async fn read_state_doc(
        &self,
        doc_key: &str,
    ) -> Result<Option<(u64, Vec<u8>)>, ScriptHostError> {
        let state = self.fold_state().await?;
        let Some(head) = state.state_docs.get(doc_key) else {
            return Ok(None);
        };
        let bytes = self.resolve_payload(&head.payload).await?;
        Ok(Some((head.revision, bytes)))
    }

    /// Rehydrate every parked `ParkReason::HumanInteraction` step (including parent-correlated
    /// subagent dialogs) along with its full CAS-backed prompt display payload.
    pub async fn parked_human_interactions(
        &self,
    ) -> Result<Vec<ParkedHumanInteraction>, ScriptHostError> {
        let state = self.fold_state().await?;
        let mut parked = Vec::new();
        for record in state.steps.values() {
            if record.phase != StepPhase::Parked {
                continue;
            }
            if let Some(ParkReason::HumanInteraction {
                kind,
                interaction_id,
                call_id,
                hook_name,
                prompt_payload_blob,
            }) = &record.park_reason
            {
                let prompt_payload_bytes = self.get_blob(*prompt_payload_blob).await?;
                parked.push(ParkedHumanInteraction {
                    step_id: record.step_id.clone(),
                    kind: *kind,
                    interaction_id: interaction_id.clone(),
                    call_id: call_id.clone(),
                    hook_name: hook_name.clone(),
                    prompt_payload_blob: *prompt_payload_blob,
                    prompt_payload_bytes,
                });
            }
        }
        Ok(parked)
    }

    /// Ensure any `Payload::Cas` embedded inside a `StepOutcome` has its blob written durably
    /// before referencing it from a journal frame.
    pub async fn prepare_outcome(
        &self,
        outcome: StepOutcome,
    ) -> Result<StepOutcome, ScriptHostError> {
        match outcome {
            StepOutcome::Succeeded {
                result: Some(Payload::Inline(bytes)),
            } if bytes.len() > INLINE_LIMIT => {
                let payload = self.persist_payload(&bytes).await?;
                Ok(StepOutcome::Succeeded {
                    result: Some(payload),
                })
            }
            other => Ok(other),
        }
    }

    /// Convenience helper for recording a `StepOutcome::Succeeded` from raw bytes with
    /// automatic CAS spillover above `INLINE_LIMIT`.
    pub async fn succeeded_outcome(&self, bytes: &[u8]) -> Result<StepOutcome, ScriptHostError> {
        let payload = self.persist_payload(bytes).await?;
        Ok(StepOutcome::Succeeded {
            result: Some(payload),
        })
    }

    async fn finalize_draining_ancestors(
        &self,
        mut state: StepFoldState,
        mut child_id: StepId,
    ) -> Result<(), ScriptHostError> {
        while let Some(parent_id) = state
            .steps
            .get(&child_id)
            .and_then(|record| record.parent_step_id.clone())
        {
            let Some(parent) = state.steps.get(&parent_id) else {
                break;
            };
            if parent.phase != StepPhase::Completing
                || state.has_live_non_detached_children(&parent_id)
            {
                break;
            }
            let pending_outcome = parent
                .pending_outcome
                .clone()
                .unwrap_or(StepOutcome::Cancelled);
            state = store_actor::append_step_frame(
                &self.persistence_tx,
                FrameClass::InBand,
                JournalEntryKind::StepSettled {
                    step_id: parent_id.clone(),
                    outcome: pending_outcome,
                },
                self.max_crash_restarts,
            )
            .await?;
            child_id = parent_id;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ScriptReplayHost for SessionScriptReplayHost {
    async fn intend_and_start(
        &self,
        intent: StepIntentRequest,
    ) -> Result<StepDispatchDecision, ScriptHostError> {
        if intent.step_id.is_empty() {
            return Err(ScriptHostError::InvalidInput(
                "step_id must not be empty".to_owned(),
            ));
        }
        let state = self.fold_state().await?;
        if let Some(existing) = state.steps.get(&intent.step_id) {
            let expected_args_digest = *blake3::hash(&intent.args_bytes).as_bytes();
            let requested_replay = intent.resolved_replay_policy();
            if existing.effect != intent.effect
                || existing.turn_id != intent.turn_id
                || existing.parent_step_id != intent.parent_step_id
                || existing.detached != intent.detached
                || existing.budget_lease != intent.budget_lease
                || existing.args_digest != expected_args_digest
            {
                return Err(ScriptHostError::ReplayDivergence {
                    step_id: intent.step_id.0,
                    reason: "step identity mismatch (effect, args, parent, turn, detachment, or lease changed)".to_owned(),
                });
            }

            return match existing.phase {
                StepPhase::Settled => Ok(StepDispatchDecision::ReplaySettled(
                    existing
                        .outcome
                        .clone()
                        .unwrap_or(StepOutcome::Cancelled),
                )),
                StepPhase::Parked => Ok(StepDispatchDecision::ResumeParked {
                    reason: existing
                        .park_reason
                        .clone()
                        .unwrap_or(ParkReason::ExternalSignal),
                    wake_at_ms: existing.wake_at_ms,
                    checkpoint_blob: existing.last_checkpoint_blob,
                }),
                StepPhase::Intended => {
                    if existing.cancel_requested {
                        return Err(ScriptHostError::InvalidState {
                            step_id: intent.step_id.0,
                            reason: "cancelled step cannot start a new attempt".to_owned(),
                        });
                    }
                    if existing.attempts > 0
                        && (existing.replay != ReplayPolicy::Safe
                            || requested_replay != ReplayPolicy::Safe)
                    {
                        return Err(ScriptHostError::InvalidState {
                            step_id: intent.step_id.0,
                            reason: "retrying step requires ReplayPolicy::Safe on both original and current invocation".to_owned(),
                        });
                    }
                    let (attempt_id, attempt_no) =
                        self.start_retry_attempt(intent.step_id.clone()).await?;
                    Ok(StepDispatchDecision::ExecuteLive {
                        step_id: intent.step_id,
                        attempt_id,
                        attempt_no,
                    })
                }
                StepPhase::Running => {
                    if existing.cancel_requested {
                        return Err(ScriptHostError::InvalidState {
                            step_id: intent.step_id.0,
                            reason: "cancelled step cannot start a retry attempt".to_owned(),
                        });
                    }
                    if existing.replay == ReplayPolicy::Safe
                        && requested_replay == ReplayPolicy::Safe
                    {
                        let (attempt_id, attempt_no) =
                            self.start_retry_attempt(intent.step_id.clone()).await?;
                        Ok(StepDispatchDecision::ExecuteLive {
                            step_id: intent.step_id,
                            attempt_id,
                            attempt_no,
                        })
                    } else {
                        Err(ScriptHostError::InvalidState {
                            step_id: intent.step_id.0,
                            reason: "step is already running and current invocation does not permit Safe retry".to_owned(),
                        })
                    }
                }
                StepPhase::Completing => Err(ScriptHostError::InvalidState {
                    step_id: intent.step_id.0,
                    reason: "step is draining non-detached children".to_owned(),
                }),
            };
        }

        let replay = intent.resolved_replay_policy();
        let args = self.persist_payload(&intent.args_bytes).await?;
        store_actor::append_step_frame(
            &self.persistence_tx,
            FrameClass::InBand,
            JournalEntryKind::StepIntended {
                step_id: intent.step_id.clone(),
                turn_id: intent.turn_id,
                parent_step_id: intent.parent_step_id,
                detached: intent.detached,
                effect: intent.effect,
                replay,
                budget_lease: intent.budget_lease,
                args,
            },
            self.max_crash_restarts,
        )
        .await?;
        let attempt_id = AttemptId(1);
        let attempt_no = 1;
        store_actor::append_step_frame(
            &self.persistence_tx,
            FrameClass::InBand,
            JournalEntryKind::StepAttemptStarted {
                step_id: intent.step_id.clone(),
                attempt_id,
                attempt_no,
            },
            self.max_crash_restarts,
        )
        .await?;
        Ok(StepDispatchDecision::ExecuteLive {
            step_id: intent.step_id,
            attempt_id,
            attempt_no,
        })
    }

    async fn checkpoint_progress(
        &self,
        step_id: StepId,
        attempt_id: AttemptId,
        checkpoint_bytes: &[u8],
    ) -> Result<Blake3Hash, ScriptHostError> {
        let checkpoint_blob = self.put_blob(checkpoint_bytes).await?;
        store_actor::append_step_frame(
            &self.persistence_tx,
            FrameClass::InBand,
            JournalEntryKind::StepProgressCheckpointed {
                step_id,
                attempt_id,
                checkpoint_blob,
            },
            self.max_crash_restarts,
        )
        .await?;
        Ok(checkpoint_blob)
    }

    async fn record_intermediate_output(
        &self,
        step_id: StepId,
        ordinal: u32,
        output_bytes: &[u8],
    ) -> Result<(), ScriptHostError> {
        let output = self.persist_payload(output_bytes).await?;
        store_actor::append_step_frame(
            &self.persistence_tx,
            FrameClass::InBand,
            JournalEntryKind::StepOutputRecorded {
                step_id,
                ordinal,
                output,
            },
            self.max_crash_restarts,
        )
        .await?;
        Ok(())
    }

    async fn park_step(
        &self,
        step_id: StepId,
        reason: ParkReason,
        wake_at_ms: Option<u64>,
        signal_keys: Vec<SignalKey>,
        checkpoint_bytes: Option<&[u8]>,
    ) -> Result<(), ScriptHostError> {
        let checkpoint_blob = match checkpoint_bytes {
            Some(bytes) => Some(self.put_blob(bytes).await?),
            None => None,
        };
        store_actor::append_step_frame(
            &self.persistence_tx,
            FrameClass::InBand,
            JournalEntryKind::StepParked {
                step_id,
                reason,
                wake_at_ms,
                signal_keys,
                checkpoint_blob,
            },
            self.max_crash_restarts,
        )
        .await?;
        Ok(())
    }

    async fn park_human_interaction(
        &self,
        step_id: StepId,
        kind: PendingKind,
        interaction_id: String,
        call_id: String,
        hook_name: Option<String>,
        prompt_payload_json: &[u8],
    ) -> Result<Blake3Hash, ScriptHostError> {
        if prompt_payload_json.is_empty() {
            return Err(ScriptHostError::InvalidInput(
                "human interaction prompt payload must not be empty".to_owned(),
            ));
        }
        // Persist display payload to CAS durably BEFORE committing StepParked.
        let prompt_payload_blob = self.put_blob(prompt_payload_json).await?;
        let signal_key = SignalKey::new(interaction_id.clone());
        let reason = ParkReason::HumanInteraction {
            kind,
            interaction_id,
            call_id,
            hook_name,
            prompt_payload_blob,
        };
        store_actor::append_step_frame(
            &self.persistence_tx,
            FrameClass::InBand,
            JournalEntryKind::StepParked {
                step_id,
                reason,
                wake_at_ms: None,
                signal_keys: vec![signal_key],
                checkpoint_blob: None,
            },
            self.max_crash_restarts,
        )
        .await?;
        Ok(prompt_payload_blob)
    }

    async fn deliver_signal(
        &self,
        target_step_id: StepId,
        key: SignalKey,
        delivery_id: String,
        payload_bytes: Option<&[u8]>,
    ) -> Result<(), ScriptHostError> {
        let payload = match payload_bytes {
            Some(bytes) => Some(self.persist_payload(bytes).await?),
            None => None,
        };
        store_actor::append_step_frame(
            &self.persistence_tx,
            FrameClass::OutOfBand,
            JournalEntryKind::SignalDelivered {
                target_step_id,
                key,
                delivery_id,
                payload,
            },
            self.max_crash_restarts,
        )
        .await?;
        Ok(())
    }

    async fn settle_or_drain(
        &self,
        step_id: StepId,
        outcome: StepOutcome,
    ) -> Result<(), ScriptHostError> {
        let outcome = self.prepare_outcome(outcome).await?;
        let state = self.fold_state().await?;
        if state.has_live_non_detached_children(&step_id) {
            let post_drain = store_actor::append_step_frame(
                &self.persistence_tx,
                FrameClass::InBand,
                JournalEntryKind::StepDraining {
                    step_id: step_id.clone(),
                    pending_outcome: outcome.clone(),
                },
                self.max_crash_restarts,
            )
            .await?;
            // F-23: Close the TOCTOU window where the last non-detached child settled
            // between our fold read and StepDraining commit.
            if !post_drain.has_live_non_detached_children(&step_id) {
                let next = store_actor::append_step_frame(
                    &self.persistence_tx,
                    FrameClass::InBand,
                    JournalEntryKind::StepSettled {
                        step_id: step_id.clone(),
                        outcome,
                    },
                    self.max_crash_restarts,
                )
                .await?;
                return self.finalize_draining_ancestors(next, step_id).await;
            }
            return Ok(());
        }
        let next = store_actor::append_step_frame(
            &self.persistence_tx,
            FrameClass::InBand,
            JournalEntryKind::StepSettled {
                step_id: step_id.clone(),
                outcome,
            },
            self.max_crash_restarts,
        )
        .await?;
        self.finalize_draining_ancestors(next, step_id).await
    }
}

impl SessionScriptReplayHost {
    /// Validate that `attempt_id` is still the active attempt on `step_id` before
    /// recording an intermediate output (R09).
    pub async fn record_intermediate_output_for_attempt(
        &self,
        step_id: StepId,
        attempt_id: AttemptId,
        ordinal: u32,
        output_bytes: &[u8],
    ) -> Result<(), ScriptHostError> {
        let state = self.fold_state().await?;
        let active = state.steps.get(&step_id).and_then(|s| s.active_attempt);
        if active != Some(attempt_id) {
            return Err(ScriptHostError::InvalidState {
                step_id: step_id.0,
                reason: format!(
                    "stale attempt {} cannot record output (active attempt is {:?})",
                    attempt_id.0,
                    active.map(|a| a.0)
                ),
            });
        }
        self.record_intermediate_output(step_id, ordinal, output_bytes)
            .await
    }

    /// Validate that `attempt_id` is still the active attempt on `step_id` before
    /// settling or draining the step (R09).
    pub async fn settle_attempt_or_drain(
        &self,
        step_id: StepId,
        attempt_id: AttemptId,
        outcome: StepOutcome,
    ) -> Result<(), ScriptHostError> {
        let state = self.fold_state().await?;
        let active = state.steps.get(&step_id).and_then(|s| s.active_attempt);
        if active != Some(attempt_id) {
            return Err(ScriptHostError::InvalidState {
                step_id: step_id.0,
                reason: format!(
                    "stale attempt {} cannot settle step (active attempt is {:?})",
                    attempt_id.0,
                    active.map(|a| a.0)
                ),
            });
        }
        self.settle_or_drain(step_id, outcome).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::persistence::{
        TestGrokHomeGuard,
        store_actor::{self, tests::test_store},
    };
    use crate::session::storage::journal_v2;
    use xai_grok_session_kernel::{
        frame::{WaitPolicy, WakeReason},
        step_fold::{LeaseStatus, StepPhase},
    };

    #[tokio::test]
    async fn double_keyed_replay_policy_and_memoized_replay_hit() {
        let (home, handle, _chat, _dir) = test_store().await;
        let _guard = TestGrokHomeGuard::set(home.path());
        let host = SessionScriptReplayHost::new(handle.tx.clone());

        // Tool allows safe, caller does NOT -> Never.
        let req_never = StepIntentRequest {
            step_id: StepId::new("step-never"),
            turn_id: 1,
            parent_step_id: None,
            detached: false,
            effect: StepEffect::HostTool {
                call_id: "c1".into(),
                tool_name: "read_file".into(),
            },
            tool_allows_safe: true,
            caller_requests_safe: false,
            budget_lease: None,
            args_bytes: br#"{"path":"a.rs"}"#.to_vec(),
        };
        assert_eq!(req_never.resolved_replay_policy(), ReplayPolicy::Never);
        let decision = host.intend_and_start(req_never.clone()).await.unwrap();
        assert_eq!(
            decision,
            StepDispatchDecision::ExecuteLive {
                step_id: StepId::new("step-never"),
                attempt_id: AttemptId(1),
                attempt_no: 1,
            }
        );

        let outcome = host.succeeded_outcome(b"file-body").await.unwrap();
        host.settle_or_drain(StepId::new("step-never"), outcome.clone())
            .await
            .unwrap();

        // Re-intending the settled step returns ReplaySettled without a new attempt.
        let replayed = host.intend_and_start(req_never).await.unwrap();
        assert_eq!(replayed, StepDispatchDecision::ReplaySettled(outcome));

        // Both tool and caller agree -> Safe.
        let req_safe = StepIntentRequest {
            step_id: StepId::new("step-safe"),
            turn_id: 1,
            parent_step_id: None,
            detached: false,
            effect: StepEffect::HostTool {
                call_id: "c2".into(),
                tool_name: "read_file".into(),
            },
            tool_allows_safe: true,
            caller_requests_safe: true,
            budget_lease: None,
            args_bytes: br#"{"path":"b.rs"}"#.to_vec(),
        };
        assert_eq!(req_safe.resolved_replay_policy(), ReplayPolicy::Safe);
        let _ = host.intend_and_start(req_safe).await.unwrap();
        let state = host.fold_state().await.unwrap();
        assert_eq!(
            state.steps[&StepId::new("step-safe")].replay,
            ReplayPolicy::Safe
        );
    }

    #[tokio::test]
    async fn out_of_band_fencing_rejects_driver_transitions_and_allows_signal_and_cancel() {
        let (home, handle, _chat, _dir) = test_store().await;
        let _guard = TestGrokHomeGuard::set(home.path());
        let host = SessionScriptReplayHost::new(handle.tx.clone());

        // Attempting StepIntended OutOfBand must fail closed.
        let bad = store_actor::append_step_frame(
            &handle.tx,
            FrameClass::OutOfBand,
            JournalEntryKind::StepIntended {
                step_id: StepId::new("oob-bad"),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::HostTool {
                    call_id: "c".into(),
                    tool_name: "read_file".into(),
                },
                replay: ReplayPolicy::Never,
                budget_lease: None,
                args: Payload::Inline(b"{}".to_vec()),
            },
            DEFAULT_MAX_CRASH_RESTARTS,
        )
        .await;
        assert!(bad.is_err(), "OutOfBand StepIntended must be rejected");

        // In-band intent + park, then OutOfBand SignalDelivered and StepCancelRequested succeed.
        host.intend_and_start(StepIntentRequest {
            step_id: StepId::new("oob-ok"),
            turn_id: 1,
            parent_step_id: None,
            detached: false,
            effect: StepEffect::HostTool {
                call_id: "c1".into(),
                tool_name: "ask_user_question".into(),
            },
            tool_allows_safe: false,
            caller_requests_safe: false,
            budget_lease: None,
            args_bytes: b"{}".to_vec(),
        })
        .await
        .unwrap();
        let blob = host
            .park_human_interaction(
                StepId::new("oob-ok"),
                PendingKind::Question,
                "q-1".into(),
                "c1".into(),
                None,
                br#"{"question":"Proceed?"}"#,
            )
            .await
            .unwrap();
        assert_eq!(
            host.get_blob(blob).await.unwrap(),
            br#"{"question":"Proceed?"}"#
        );
        host.deliver_signal(
            StepId::new("oob-ok"),
            SignalKey::new("q-1"),
            "delivery-1".into(),
            Some(br#"{"answer":"yes"}"#),
        )
        .await
        .unwrap();
        let state = host
            .request_cancel(StepId::new("oob-ok"), "user cancelled")
            .await
            .unwrap();
        assert!(state.steps[&StepId::new("oob-ok")].cancel_requested);
    }

    #[tokio::test]
    async fn din56_js_seam_nested_calls_notify_park_and_bottom_up_drain() {
        let (home, handle, _chat, _dir) = test_store().await;
        let _guard = TestGrokHomeGuard::set(home.path());
        let host = SessionScriptReplayHost::new(handle.tx.clone());

        // Start a CustomCodeModeTool parent step.
        let parent_id = StepId::new("js-tool-1");
        let StepDispatchDecision::ExecuteLive { attempt_id, .. } = host
            .intend_and_start(StepIntentRequest {
                step_id: parent_id.clone(),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::CustomCodeModeTool {
                    call_id: "call-js-1".into(),
                    tool_name: "my_js_tool".into(),
                },
                tool_allows_safe: true,
                caller_requests_safe: true,
                budget_lease: None,
                args_bytes: br#"{"x":42}"#.to_vec(),
            })
            .await
            .unwrap()
        else {
            panic!("expected live dispatch");
        };

        // Intermediate notify() output + progress checkpoint.
        host.record_intermediate_output(parent_id.clone(), 0, br#"{"notify":"step 1"}"#)
            .await
            .unwrap();
        let ckpt = host
            .checkpoint_progress(parent_id.clone(), attempt_id, br#"{"cursor":1}"#)
            .await
            .unwrap();
        assert_eq!(host.get_blob(ckpt).await.unwrap(), br#"{"cursor":1}"#);

        // Spawn two NestedToolCall children: park parent on child_1, wake once child_1
        // settles, then request parent settlement while child_2 is still live -> enters StepDraining.
        let child_id = StepId::new("js-child-1");
        let child2_id = StepId::new("js-child-2");
        for (cid, key) in [(&child_id, "fetch-1"), (&child2_id, "fetch-2")] {
            host.intend_and_start(StepIntentRequest {
                step_id: cid.clone(),
                turn_id: 1,
                parent_step_id: Some(parent_id.clone()),
                detached: false,
                effect: StepEffect::NestedToolCall {
                    parent_step: parent_id.clone(),
                    key: key.into(),
                    tool_name: "read_file".into(),
                },
                tool_allows_safe: false,
                caller_requests_safe: false,
                budget_lease: None,
                args_bytes: b"{}".to_vec(),
            })
            .await
            .unwrap();
        }

        host.park_step(
            parent_id.clone(),
            ParkReason::ChildSteps {
                wait_on: vec![child_id.clone()],
                policy: WaitPolicy::AllSettled,
            },
            None,
            vec![],
            Some(br#"{"waiting":true}"#),
        )
        .await
        .unwrap();

        // Settle child_1 so AllSettled wake is legal, then resume parent while child_2 is still live.
        let child1_outcome = host.succeeded_outcome(b"child1-ok").await.unwrap();
        host.settle_or_drain(child_id.clone(), child1_outcome)
            .await
            .unwrap();
        host.resume_step(
            parent_id.clone(),
            WakeReason::ChildSettled {
                child_step_id: child_id.clone(),
            },
        )
        .await
        .unwrap();
        let _ = host.start_retry_attempt(parent_id.clone()).await.unwrap();
        let parent_outcome = host.succeeded_outcome(br#"{"done":true}"#).await.unwrap();
        host.settle_or_drain(parent_id.clone(), parent_outcome)
            .await
            .unwrap();
        let draining = host.fold_state().await.unwrap();
        assert_eq!(draining.steps[&parent_id].phase, StepPhase::Completing);

        // Settling child_2 bottom-up automatically finalizes draining parent.
        let child2_outcome = host.succeeded_outcome(b"child2-ok").await.unwrap();
        host.settle_or_drain(child2_id.clone(), child2_outcome)
            .await
            .unwrap();
        let final_state = host.fold_state().await.unwrap();
        assert_eq!(final_state.steps[&child_id].phase, StepPhase::Settled);
        assert_eq!(final_state.steps[&child2_id].phase, StepPhase::Settled);
        assert_eq!(final_state.steps[&parent_id].phase, StepPhase::Settled);
    }

    #[tokio::test]
    async fn crash_handover_preserves_parked_human_interaction_and_charges_running_lease() {
        let (home, handle, _chat, dir) = test_store().await;
        let _guard = TestGrokHomeGuard::set(home.path());
        let host = SessionScriptReplayHost::new(handle.tx.clone());

        // Step 1: Running Never step with active BudgetLease (simulates crash mid-execution).
        let running_id = StepId::new("wf-running-1");
        let seed = ReplayLaneSeed::for_workflow_run("run-crash");
        let req_hash = *blake3::hash(b"spawn-agent").as_bytes();
        let effect = ReplayLaneSeed::next_workflow_call(
            "run-crash",
            seed.root_key,
            0,
            "agent",
            req_hash,
        );
        host.intend_and_start(StepIntentRequest {
            step_id: running_id.clone(),
            turn_id: 1,
            parent_step_id: None,
            detached: false,
            effect,
            tool_allows_safe: false,
            caller_requests_safe: false,
            budget_lease: Some(BudgetLease {
                lease_id: "lease-1".into(),
                agent_spawn_grant: 1,
            }),
            args_bytes: b"{}".to_vec(),
        })
        .await
        .unwrap();

        // Step 2: Parked human interaction with CAS payload.
        let parked_id = StepId::new("perm-1");
        host.intend_and_start(StepIntentRequest {
            step_id: parked_id.clone(),
            turn_id: 1,
            parent_step_id: None,
            detached: false,
            effect: StepEffect::HostTool {
                call_id: "call-perm".into(),
                tool_name: "bash".into(),
            },
            tool_allows_safe: false,
            caller_requests_safe: false,
            budget_lease: None,
            args_bytes: b"{}".to_vec(),
        })
        .await
        .unwrap();
        let payload_json = br#"{"tool_call_id":"call-perm","title":"Run bash"}"#;
        let blob = host
            .park_human_interaction(
                parked_id.clone(),
                PendingKind::Permission,
                "call-perm".into(),
                "call-perm".into(),
                None,
                payload_json,
            )
            .await
            .unwrap();

        // Write a StateDocUpdated and verify monotonic revisions.
        let rev1 = host.update_state_doc("workflow:run-crash", b"v1").await.unwrap();
        let rev2 = host.update_state_doc("workflow:run-crash", b"v2").await.unwrap();
        assert_eq!((rev1, rev2), (1, 2));
        assert_eq!(
            host.read_state_doc("workflow:run-crash").await.unwrap(),
            Some((2, b"v2".to_vec()))
        );

        // Close writer and re-acquire Journal directly to simulate process restart / handover!
        store_actor::retire_writer(&handle.tx);
        drop(handle);
        tokio::task::yield_now().await;

        let recovered_journal = journal_v2::Journal::acquire(&dir).unwrap();
        let recovered = recovered_journal.lock().unwrap().step_state();

        // Running Never step settled Interrupted and charged its BudgetLease!
        let r = &recovered.steps[&running_id];
        assert_eq!(r.phase, StepPhase::Settled);
        assert_eq!(r.lease_status, LeaseStatus::Charged);
        assert_eq!(recovered.charged_leases.len(), 1);
        assert_eq!(recovered.charged_leases[0].lease_id, "lease-1");

        // Parked human interaction survived crash intact with CAS blob readable!
        let p = &recovered.steps[&parked_id];
        assert_eq!(p.phase, StepPhase::Parked);
        assert_eq!(
            journal_v2::read_cas_blob(&dir, &blob).unwrap(),
            payload_json
        );
    }

    #[tokio::test]
    async fn r09_step_reuse_validates_identity_policy_and_active_attempt() {
        let (home, handle, _chat, _dir) = test_store().await;
        let _guard = TestGrokHomeGuard::set(home.path());
        let host = SessionScriptReplayHost::new(handle.tx.clone());

        let step_id = StepId::new("read-file-1");
        let decision = host
            .intend_and_start(StepIntentRequest {
                step_id: step_id.clone(),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::HostTool {
                    call_id: "call-1".into(),
                    tool_name: "read_file".into(),
                },
                tool_allows_safe: true,
                caller_requests_safe: true,
                budget_lease: None,
                args_bytes: br#"{"path":"a.rs"}"#.to_vec(),
            })
            .await
            .unwrap();
        let attempt1 = match decision {
            StepDispatchDecision::ExecuteLive { attempt_id, .. } => attempt_id,
            other => panic!("expected ExecuteLive, got {other:?}"),
        };

        // Changed arguments on same step_id must be rejected with ReplayDivergence.
        let err = host
            .intend_and_start(StepIntentRequest {
                step_id: step_id.clone(),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::HostTool {
                    call_id: "call-1".into(),
                    tool_name: "read_file".into(),
                },
                tool_allows_safe: true,
                caller_requests_safe: true,
                budget_lease: None,
                args_bytes: br#"{"path":"b.rs"}"#.to_vec(),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, ScriptHostError::ReplayDivergence { .. }));

        // Dropping caller_requests_safe on retry of running Safe step must be rejected.
        let err = host
            .intend_and_start(StepIntentRequest {
                step_id: step_id.clone(),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::HostTool {
                    call_id: "call-1".into(),
                    tool_name: "read_file".into(),
                },
                tool_allows_safe: true,
                caller_requests_safe: false,
                budget_lease: None,
                args_bytes: br#"{"path":"a.rs"}"#.to_vec(),
            })
            .await
            .unwrap_err();
        assert!(matches!(err, ScriptHostError::InvalidState { .. }));

        // Valid Safe retry starts attempt 2; stale attempt 1 cannot settle or emit output.
        let attempt2 = match host
            .intend_and_start(StepIntentRequest {
                step_id: step_id.clone(),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::HostTool {
                    call_id: "call-1".into(),
                    tool_name: "read_file".into(),
                },
                tool_allows_safe: true,
                caller_requests_safe: true,
                budget_lease: None,
                args_bytes: br#"{"path":"a.rs"}"#.to_vec(),
            })
            .await
            .unwrap()
        {
            StepDispatchDecision::ExecuteLive { attempt_id, .. } => attempt_id,
            other => panic!("expected ExecuteLive for attempt 2, got {other:?}"),
        };
        assert_ne!(attempt1, attempt2);

        let stale_out = host
            .record_intermediate_output_for_attempt(step_id.clone(), attempt1, 0, b"stale")
            .await
            .unwrap_err();
        assert!(matches!(stale_out, ScriptHostError::InvalidState { .. }));

        let stale_settle = host
            .settle_attempt_or_drain(
                step_id.clone(),
                attempt1,
                StepOutcome::Succeeded { result: None },
            )
            .await
            .unwrap_err();
        assert!(matches!(stale_settle, ScriptHostError::InvalidState { .. }));

        host.settle_attempt_or_drain(
            step_id,
            attempt2,
            StepOutcome::Succeeded { result: None },
        )
        .await
        .unwrap();
    }
}
