//! Pure Layer 4A step-execution fold and bounded recovery semantics.

use std::collections::BTreeMap;

use thiserror::Error;

use crate::frame::{
    AttemptId, Blake3Hash, BudgetLease, Frame, FrameClass, JournalEntryKind, ParkReason, Payload,
    ReplayPolicy, SignalKey, StepEffect, StepId, StepOutcome, WaitPolicy, WakeReason,
    entry_allows_out_of_band, workflow_lane_key, workflow_root_lane_key,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StepPhase {
    Intended,
    Running,
    Parked,
    Completing,
    Settled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaseStatus {
    None,
    Active,
    Released,
    Charged,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SignalSlot {
    #[default]
    None,
    Buffered,
    Consumed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalOp {
    Deliver,
    Consume,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CrashSettlement {
    None,
    Interrupted,
    RestartLimitExceeded,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecoveryDecision {
    pub next_phase: StepPhase,
    pub next_crash_restarts: u8,
    pub settlement: CrashSettlement,
    pub charge_lease: bool,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum StepFoldError {
    #[error("driver step transition cannot be recorded out of band")]
    OutOfBandDriverTransition,
    #[error("duplicate step_id violates first-writer-wins")]
    DuplicateStepId,
    #[error("cannot spawn child under draining, cancelling, or settled parent")]
    ParentDrainingOrSettled,
    #[error("invalid step state transition")]
    InvalidTransition,
    #[error("stale or non-monotonic generation")]
    StaleGeneration,
    #[error("cannot settle parent while non-detached children remain unsettled")]
    UnsettledChildren,
    #[error("HumanInteraction park requires a non-zero CAS prompt_payload_blob")]
    MissingHumanInteractionPayload,
    #[error("workflow host call sequence number is non-dense or out of order")]
    WorkflowSeqMismatch,
    #[error("workflow host call lane_key or request does not match deterministic replay chain")]
    WorkflowLaneKeyMismatch,
    #[error("safe step exceeded max_crash_restarts")]
    RestartLimitExceeded,
    #[error("state doc revision must advance strictly by +1")]
    StateDocRevisionRegression,
}

/// Pure core guard: a `Never` step may start at most one attempt; a `Safe` step
/// may start from `Intended` (initial or post-crash) or warm-retry from `Running`.
/// Cancelled steps may never start a new attempt.
pub const fn can_start_attempt(
    replay: ReplayPolicy,
    attempts: u32,
    phase: StepPhase,
    cancel_requested: bool,
) -> bool {
    if cancel_requested {
        return false;
    }
    match replay {
        ReplayPolicy::Never => matches!(phase, StepPhase::Intended) && attempts == 0,
        ReplayPolicy::Safe => matches!(phase, StepPhase::Intended | StepPhase::Running),
    }
}

/// Pure core guard: bind side-effect execution to the current active attempt
/// so at most one effect executes per started attempt.
pub const fn can_execute_effect(
    phase: StepPhase,
    attempts: u32,
    last_effect_attempt: u32,
) -> bool {
    matches!(phase, StepPhase::Running) && attempts >= 1 && last_effect_attempt < attempts
}

/// Pure core guard: crash recovery transition for a single step.
pub const fn recover_step_phase(
    phase: StepPhase,
    replay: ReplayPolicy,
    crash_restarts: u8,
    max_crash_restarts: u8,
    has_live_non_detached_child: bool,
    cancel_requested: bool,
) -> RecoveryDecision {
    match phase {
        StepPhase::Parked => RecoveryDecision {
            next_phase: StepPhase::Parked,
            next_crash_restarts: crash_restarts,
            settlement: CrashSettlement::None,
            charge_lease: false,
        },
        StepPhase::Running => {
            if cancel_requested {
                return RecoveryDecision {
                    next_phase: if has_live_non_detached_child {
                        StepPhase::Completing
                    } else {
                        StepPhase::Settled
                    },
                    next_crash_restarts: crash_restarts,
                    settlement: CrashSettlement::Cancelled,
                    charge_lease: true,
                };
            }
            match replay {
                ReplayPolicy::Never => RecoveryDecision {
                    next_phase: if has_live_non_detached_child {
                        StepPhase::Completing
                    } else {
                        StepPhase::Settled
                    },
                    next_crash_restarts: crash_restarts,
                    settlement: CrashSettlement::Interrupted,
                    charge_lease: true,
                },
                ReplayPolicy::Safe => {
                    if crash_restarts >= max_crash_restarts {
                        RecoveryDecision {
                            next_phase: if has_live_non_detached_child {
                                StepPhase::Completing
                            } else {
                                StepPhase::Settled
                            },
                            next_crash_restarts: crash_restarts,
                            settlement: CrashSettlement::RestartLimitExceeded,
                            charge_lease: true,
                        }
                    } else {
                        RecoveryDecision {
                            next_phase: StepPhase::Intended,
                            next_crash_restarts: crash_restarts.saturating_add(1),
                            settlement: CrashSettlement::None,
                            charge_lease: true,
                        }
                    }
                }
            }
        }
        StepPhase::Intended | StepPhase::Completing | StepPhase::Settled => RecoveryDecision {
            next_phase: phase,
            next_crash_restarts: crash_restarts,
            settlement: CrashSettlement::None,
            charge_lease: false,
        },
    }
}

/// Pure core guard: unresolved active leases on interrupted running steps are charged
/// on crash recovery and never leaked back to available budget.
pub const fn recover_lease_status(status: LeaseStatus, step_was_running: bool) -> LeaseStatus {
    match (status, step_was_running) {
        (LeaseStatus::Active, true) => LeaseStatus::Charged,
        _ => status,
    }
}

/// Pure core guard: single-use `(step_id, signal_key)` slot transition,
/// ignoring `delivery_id`.
pub const fn advance_signal_slot(slot: SignalSlot, op: SignalOp) -> Result<SignalSlot, StepFoldError> {
    match (slot, op) {
        (SignalSlot::None, SignalOp::Deliver) => Ok(SignalSlot::Buffered),
        (SignalSlot::Buffered, SignalOp::Deliver) => Ok(SignalSlot::Buffered),
        (SignalSlot::Consumed, SignalOp::Deliver) => Ok(SignalSlot::Consumed),
        (SignalSlot::Buffered, SignalOp::Consume) => Ok(SignalSlot::Consumed),
        (SignalSlot::None | SignalSlot::Consumed, SignalOp::Consume) => {
            Err(StepFoldError::InvalidTransition)
        }
    }
}

/// Pure core guard: reject child spawns under draining, cancelling, or settled parents.
pub const fn can_spawn_child(parent_phase: StepPhase, parent_cancel_requested: bool) -> bool {
    !parent_cancel_requested
        && matches!(
            parent_phase,
            StepPhase::Intended | StepPhase::Running | StepPhase::Parked
        )
}

/// Pure core guard: bottom-up child settlement blocks parent settlement while
/// any non-detached child remains unsettled.
pub const fn can_settle_parent(has_live_non_detached_child: bool) -> bool {
    !has_live_non_detached_child
}

/// Pure core guard: `HumanInteraction` parks require a non-zero BLAKE3 CAS digest.
pub fn has_valid_human_payload(blob: &Blake3Hash) -> bool {
    *blob != [0u8; 32]
}

/// Pure core guard: workflow host call sequences are dense and 0-based.
pub const fn check_workflow_seq(expected_next: u64, actual_seq: u64) -> bool {
    actual_seq == expected_next
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StepRecord {
    pub step_id: StepId,
    pub turn_id: u64,
    pub parent_step_id: Option<StepId>,
    pub detached: bool,
    pub effect: StepEffect,
    pub replay: ReplayPolicy,
    pub phase: StepPhase,
    pub attempts: u32,
    pub active_attempt: Option<AttemptId>,
    pub crash_restarts: u8,
    pub output_count: u32,
    pub cancel_requested: bool,
    pub budget_lease: Option<BudgetLease>,
    pub lease_status: LeaseStatus,
    pub args_digest: Blake3Hash,
    pub park_reason: Option<ParkReason>,
    pub wake_at_ms: Option<u64>,
    pub signal_keys: Vec<SignalKey>,
    pub ready_to_resume: bool,
    pub last_checkpoint_blob: Option<Blake3Hash>,
    pub pending_outcome: Option<StepOutcome>,
    pub outcome: Option<StepOutcome>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowCallRecord {
    pub step_id: StepId,
    pub workflow_seq: u64,
    pub call_kind: String,
    pub request_hash: Blake3Hash,
    pub lane_key: Blake3Hash,
    pub outcome: Option<StepOutcome>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowReplayState {
    pub next_seq: u64,
    pub lane_key: Blake3Hash,
    pub settled_calls: BTreeMap<u64, WorkflowCallRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StateDocHead {
    pub revision: u64,
    pub payload: Payload,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StepFoldState {
    pub steps: BTreeMap<StepId, StepRecord>,
    pub children: BTreeMap<StepId, Vec<StepId>>,
    pub signals: BTreeMap<(StepId, SignalKey), SignalSlot>,
    pub workflows: BTreeMap<String, WorkflowReplayState>,
    pub state_docs: BTreeMap<String, StateDocHead>,
    pub active_gen: u64,
    pub charged_leases: Vec<BudgetLease>,
}

impl StepFoldState {
    /// Optionally seed a workflow lane with a derived root key before folding its calls.
    pub fn seed_workflow_lane(&mut self, workflow_run_id: impl Into<String>, root_key: Blake3Hash) {
        self.workflows
            .entry(workflow_run_id.into())
            .or_insert_with(|| WorkflowReplayState {
                next_seq: 0,
                lane_key: root_key,
                settled_calls: BTreeMap::new(),
            });
    }

    pub fn has_live_non_detached_children(&self, parent_id: &StepId) -> bool {
        self.children.get(parent_id).is_some_and(|kids| {
            kids.iter().any(|child_id| {
                self.steps.get(child_id).is_some_and(|child| {
                    !child.detached && child.phase != StepPhase::Settled
                })
            })
        })
    }

    /// Deterministic workflow replay check against recorded memoized calls.
    pub fn verify_workflow_replay(
        &self,
        workflow_run_id: &str,
        workflow_seq: u64,
        call_kind: &str,
        request_hash: Blake3Hash,
        lane_key: Blake3Hash,
    ) -> Result<Option<&StepOutcome>, StepFoldError> {
        let wf = self
            .workflows
            .get(workflow_run_id)
            .ok_or(StepFoldError::WorkflowSeqMismatch)?;
        let record = wf
            .settled_calls
            .get(&workflow_seq)
            .ok_or(StepFoldError::WorkflowSeqMismatch)?;
        if record.call_kind != call_kind
            || record.request_hash != request_hash
            || record.lane_key != lane_key
        {
            return Err(StepFoldError::WorkflowLaneKeyMismatch);
        }
        Ok(record.outcome.as_ref())
    }
}

fn run_crash_recovery(state: &mut StepFoldState, max_crash_restarts: u8) {
    // Compute post-crash decisions bottom-up via fixed point so multi-level parent-child
    // trees (depth >= 2) never settle an ancestor while any non-detached descendant remains
    // unsettled (e.g., grandparent Running -> child Running -> grandchild Parked).
    let mut decisions: BTreeMap<StepId, RecoveryDecision> = state
        .steps
        .iter()
        .map(|(step_id, step)| {
            (
                step_id.clone(),
                recover_step_phase(
                    step.phase,
                    step.replay,
                    step.crash_restarts,
                    max_crash_restarts,
                    false,
                    step.cancel_requested,
                ),
            )
        })
        .collect();

    loop {
        let mut changed = false;
        for (step_id, step) in &state.steps {
            if decisions
                .get(step_id)
                .is_none_or(|d| d.next_phase != StepPhase::Settled)
            {
                continue;
            }
            let has_surviving_child = state.children.get(step_id).is_some_and(|kids| {
                kids.iter().any(|child_id| {
                    state.steps.get(child_id).is_some_and(|child| {
                        !child.detached
                            && decisions
                                .get(child_id)
                                .is_some_and(|d| d.next_phase != StepPhase::Settled)
                    })
                })
            });
            if has_surviving_child {
                let updated = recover_step_phase(
                    step.phase,
                    step.replay,
                    step.crash_restarts,
                    max_crash_restarts,
                    true,
                    step.cancel_requested,
                );
                if decisions.get(step_id) != Some(&updated) {
                    decisions.insert(step_id.clone(), updated);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    let step_ids: Vec<StepId> = state.steps.keys().cloned().collect();
    for step_id in step_ids {
        let decision = decisions[&step_id];
        let step = state.steps.get_mut(&step_id).expect("step exists");
        let was_running = step.phase == StepPhase::Running;

        let next_lease = recover_lease_status(step.lease_status, was_running && decision.charge_lease);
        if step.lease_status == LeaseStatus::Active
            && next_lease == LeaseStatus::Charged
            && let Some(lease) = &step.budget_lease
        {
            state.charged_leases.push(lease.clone());
        }
        step.lease_status = next_lease;
        step.crash_restarts = decision.next_crash_restarts;
        step.phase = decision.next_phase;
        if was_running && decision.next_phase != StepPhase::Parked {
            step.active_attempt = None;
        }

        let settled_outcome = match decision.settlement {
            CrashSettlement::None => None,
            CrashSettlement::Interrupted => Some(StepOutcome::Interrupted {
                partial_blob: step.last_checkpoint_blob,
                attempts: step.attempts.min(u32::from(u8::MAX)) as u8,
            }),
            CrashSettlement::RestartLimitExceeded => Some(StepOutcome::RestartLimitExceeded {
                crash_restarts: step.crash_restarts.saturating_add(1),
            }),
            CrashSettlement::Cancelled => Some(StepOutcome::Cancelled),
        };

        if let Some(outcome) = settled_outcome {
            if decision.next_phase == StepPhase::Completing {
                step.pending_outcome = Some(outcome);
            } else {
                step.outcome = Some(outcome.clone());
                step.pending_outcome = None;
                if let StepEffect::WorkflowHostCall {
                    workflow_run_id,
                    workflow_seq,
                    ..
                } = &step.effect
                    && let Some(wf) = state.workflows.get_mut(workflow_run_id)
                    && let Some(rec) = wf.settled_calls.get_mut(workflow_seq)
                {
                    rec.outcome = Some(outcome);
                }
            }
        }
    }
}

pub fn fold_step_frames(
    frames: &[Frame],
    max_crash_restarts: u8,
) -> Result<StepFoldState, StepFoldError> {
    let mut state = StepFoldState::default();
    for frame in frames {
        apply_step_frame(&mut state, frame, max_crash_restarts)?;
    }
    Ok(state)
}

pub fn apply_step_frame(
    state: &mut StepFoldState,
    frame: &Frame,
    max_crash_restarts: u8,
) -> Result<(), StepFoldError> {
    if frame.class() == FrameClass::OutOfBand && !entry_allows_out_of_band(frame.entry()) {
        return Err(StepFoldError::OutOfBandDriverTransition);
    }

    if let JournalEntryKind::LeaseAcquired(_) = frame.entry() {
        if frame.generation() <= state.active_gen {
            return Err(StepFoldError::StaleGeneration);
        }
        if state.active_gen > 0 {
            run_crash_recovery(state, max_crash_restarts);
        }
        state.active_gen = frame.generation();
        return Ok(());
    }

    if state.active_gen == 0 {
        state.active_gen = frame.generation();
    } else if frame.generation() != state.active_gen {
        return Err(StepFoldError::StaleGeneration);
    }

    match frame.entry() {
        JournalEntryKind::StepIntended {
            step_id,
            turn_id,
            parent_step_id,
            detached,
            effect,
            replay,
            budget_lease,
            args,
        } => {
            if state.steps.contains_key(step_id) {
                return Err(StepFoldError::DuplicateStepId);
            }
            if matches!(
                effect,
                StepEffect::NestedToolCall { parent_step, .. }
                    if parent_step_id.as_ref() != Some(parent_step)
            ) || matches!(
                effect,
                StepEffect::SubagentInvocation {
                    detached: effect_detached,
                    ..
                } if *detached != *effect_detached
            ) {
                return Err(StepFoldError::InvalidTransition);
            }
            if let Some(parent_id) = parent_step_id {
                let parent = state
                    .steps
                    .get(parent_id)
                    .ok_or(StepFoldError::InvalidTransition)?;
                if !can_spawn_child(parent.phase, parent.cancel_requested) {
                    return Err(StepFoldError::ParentDrainingOrSettled);
                }
            } else if *detached {
                return Err(StepFoldError::InvalidTransition);
            }

            if let StepEffect::WorkflowHostCall {
                workflow_run_id,
                workflow_seq,
                call_kind,
                request_hash,
                lane_key,
            } = effect
            {
                // Validate without mutating `state.workflows` so rejected frames leave state untouched.
                let (expected_next, prev_lane_key) = state
                    .workflows
                    .get(workflow_run_id)
                    .map_or_else(
                        || (0, workflow_root_lane_key(workflow_run_id)),
                        |wf| (wf.next_seq, wf.lane_key),
                    );
                if !check_workflow_seq(expected_next, *workflow_seq) {
                    return Err(StepFoldError::WorkflowSeqMismatch);
                }
                let next_seq = workflow_seq
                    .checked_add(1)
                    .ok_or(StepFoldError::WorkflowSeqMismatch)?;
                let expected =
                    workflow_lane_key(prev_lane_key, *workflow_seq, call_kind, *request_hash);
                if *lane_key != expected {
                    return Err(StepFoldError::WorkflowLaneKeyMismatch);
                }
                let wf = state
                    .workflows
                    .entry(workflow_run_id.clone())
                    .or_insert_with(|| WorkflowReplayState {
                        next_seq: 0,
                        lane_key: prev_lane_key,
                        settled_calls: BTreeMap::new(),
                    });
                wf.next_seq = next_seq;
                wf.lane_key = *lane_key;
                wf.settled_calls.insert(
                    *workflow_seq,
                    WorkflowCallRecord {
                        step_id: step_id.clone(),
                        workflow_seq: *workflow_seq,
                        call_kind: call_kind.clone(),
                        request_hash: *request_hash,
                        lane_key: *lane_key,
                        outcome: None,
                    },
                );
            }

            let lease_status = if budget_lease.is_some() {
                LeaseStatus::Active
            } else {
                LeaseStatus::None
            };
            let args_digest = match args {
                Payload::Inline(bytes) => *blake3::hash(bytes).as_bytes(),
                Payload::Cas(reference) => blake3::Hash::from_hex(&reference.blake3)
                    .map(|hash| *hash.as_bytes())
                    .unwrap_or([0u8; 32]),
            };
            state.steps.insert(
                step_id.clone(),
                StepRecord {
                    step_id: step_id.clone(),
                    turn_id: *turn_id,
                    parent_step_id: parent_step_id.clone(),
                    detached: *detached,
                    effect: effect.clone(),
                    replay: *replay,
                    phase: StepPhase::Intended,
                    attempts: 0,
                    active_attempt: None,
                    crash_restarts: 0,
                    output_count: 0,
                    cancel_requested: false,
                    budget_lease: budget_lease.clone(),
                    lease_status,
                    args_digest,
                    park_reason: None,
                    wake_at_ms: None,
                    signal_keys: Vec::new(),
                    ready_to_resume: false,
                    last_checkpoint_blob: None,
                    pending_outcome: None,
                    outcome: None,
                },
            );
            if let Some(parent_id) = parent_step_id {
                state
                    .children
                    .entry(parent_id.clone())
                    .or_default()
                    .push(step_id.clone());
            }
            Ok(())
        }
        JournalEntryKind::StepAttemptStarted {
            step_id,
            attempt_id,
            attempt_no,
        } => {
            let step = state
                .steps
                .get_mut(step_id)
                .ok_or(StepFoldError::InvalidTransition)?;
            if step.crash_restarts > max_crash_restarts {
                return Err(StepFoldError::RestartLimitExceeded);
            }
            if !can_start_attempt(
                step.replay,
                step.attempts,
                step.phase,
                step.cancel_requested,
            ) {
                return Err(StepFoldError::InvalidTransition);
            }
            if Some(*attempt_no) != step.attempts.checked_add(1) {
                return Err(StepFoldError::InvalidTransition);
            }
            step.attempts = *attempt_no;
            step.active_attempt = Some(*attempt_id);
            step.phase = StepPhase::Running;
            Ok(())
        }
        JournalEntryKind::StepProgressCheckpointed {
            step_id,
            attempt_id,
            checkpoint_blob,
        } => {
            let step = state
                .steps
                .get_mut(step_id)
                .ok_or(StepFoldError::InvalidTransition)?;
            if step.phase != StepPhase::Running || step.active_attempt != Some(*attempt_id) {
                return Err(StepFoldError::InvalidTransition);
            }
            step.crash_restarts = 0;
            step.last_checkpoint_blob = Some(*checkpoint_blob);
            Ok(())
        }
        JournalEntryKind::StepOutputRecorded {
            step_id, ordinal, ..
        } => {
            let step = state
                .steps
                .get_mut(step_id)
                .ok_or(StepFoldError::InvalidTransition)?;
            if !matches!(step.phase, StepPhase::Running | StepPhase::Completing)
                || *ordinal != step.output_count
            {
                return Err(StepFoldError::InvalidTransition);
            }
            step.output_count = step
                .output_count
                .checked_add(1)
                .ok_or(StepFoldError::InvalidTransition)?;
            Ok(())
        }
        JournalEntryKind::StepParked {
            step_id,
            reason,
            wake_at_ms,
            signal_keys,
            checkpoint_blob,
        } => {
            if let ParkReason::HumanInteraction {
                prompt_payload_blob,
                ..
            } = reason
                && !has_valid_human_payload(prompt_payload_blob)
            {
                return Err(StepFoldError::MissingHumanInteractionPayload);
            }
            let ready = if signal_keys.is_empty() && matches!(reason, ParkReason::ExternalSignal) {
                state
                    .signals
                    .iter()
                    .any(|((sid, _), slot)| sid == step_id && *slot == SignalSlot::Buffered)
            } else {
                signal_keys.iter().any(|key| {
                    state.signals.get(&(step_id.clone(), key.clone()))
                        == Some(&SignalSlot::Buffered)
                })
            };
            let step = state
                .steps
                .get_mut(step_id)
                .ok_or(StepFoldError::InvalidTransition)?;
            if step.phase != StepPhase::Running {
                return Err(StepFoldError::InvalidTransition);
            }
            step.crash_restarts = 0;
            if let Some(blob) = checkpoint_blob {
                step.last_checkpoint_blob = Some(*blob);
            }
            step.phase = StepPhase::Parked;
            step.park_reason = Some(reason.clone());
            step.wake_at_ms = *wake_at_ms;
            step.signal_keys = signal_keys.clone();
            step.ready_to_resume = ready;
            Ok(())
        }
        JournalEntryKind::SignalDelivered {
            target_step_id,
            key,
            ..
        } => {
            let step = state
                .steps
                .get(target_step_id)
                .ok_or(StepFoldError::InvalidTransition)?;
            if matches!(step.phase, StepPhase::Completing | StepPhase::Settled) {
                return Err(StepFoldError::InvalidTransition);
            }
            let slot_key = (target_step_id.clone(), key.clone());
            let prev = state.signals.get(&slot_key).copied().unwrap_or_default();
            let next = advance_signal_slot(prev, SignalOp::Deliver)?;
            state.signals.insert(slot_key, next);
            if next == SignalSlot::Buffered {
                let step = state.steps.get_mut(target_step_id).expect("step exists");
                if step.phase == StepPhase::Parked
                    && (step.signal_keys.contains(key)
                        || (step.signal_keys.is_empty()
                            && matches!(step.park_reason, Some(ParkReason::ExternalSignal))))
                {
                    step.ready_to_resume = true;
                }
            }
            Ok(())
        }
        JournalEntryKind::StepResumed { step_id, wake } => {
            let step = state
                .steps
                .get(step_id)
                .ok_or(StepFoldError::InvalidTransition)?;
            if step.phase != StepPhase::Parked {
                return Err(StepFoldError::InvalidTransition);
            }
            let consume_signal_key: Option<SignalKey> = match wake {
                WakeReason::Signal { key, .. } => {
                    let key_registered = step.signal_keys.contains(key)
                        || (step.signal_keys.is_empty()
                            && matches!(step.park_reason, Some(ParkReason::ExternalSignal)));
                    if !key_registered {
                        return Err(StepFoldError::InvalidTransition);
                    }
                    let slot_key = (step_id.clone(), key.clone());
                    let prev = state.signals.get(&slot_key).copied().unwrap_or_default();
                    advance_signal_slot(prev, SignalOp::Consume)?;
                    Some(key.clone())
                }
                WakeReason::HumanResponse { interaction_id } => {
                    match &step.park_reason {
                        Some(ParkReason::HumanInteraction {
                            interaction_id: parked_id,
                            ..
                        }) if parked_id == interaction_id => {}
                        _ => return Err(StepFoldError::InvalidTransition),
                    }
                    let sig_key = SignalKey::new(interaction_id.clone());
                    let slot_key = (step_id.clone(), sig_key.clone());
                    match state.signals.get(&slot_key).copied().unwrap_or_default() {
                        SignalSlot::Buffered => Some(sig_key),
                        SignalSlot::Consumed => return Err(StepFoldError::InvalidTransition),
                        SignalSlot::None => None,
                    }
                }
                WakeReason::ChildSettled { child_step_id } => {
                    let Some(ParkReason::ChildSteps { wait_on, policy }) = &step.park_reason else {
                        return Err(StepFoldError::InvalidTransition);
                    };
                    if !wait_on.is_empty() && !wait_on.contains(child_step_id) {
                        return Err(StepFoldError::InvalidTransition);
                    }
                    let child = state
                        .steps
                        .get(child_step_id)
                        .ok_or(StepFoldError::InvalidTransition)?;
                    if child.parent_step_id.as_ref() != Some(step_id)
                        || child.phase != StepPhase::Settled
                    {
                        return Err(StepFoldError::InvalidTransition);
                    }
                    if matches!(policy, WaitPolicy::AllSettled) {
                        let all_settled = if wait_on.is_empty() {
                            !state.has_live_non_detached_children(step_id)
                        } else {
                            wait_on.iter().all(|cid| {
                                state
                                    .steps
                                    .get(cid)
                                    .is_some_and(|c| c.phase == StepPhase::Settled)
                            })
                        };
                        if !all_settled {
                            return Err(StepFoldError::InvalidTransition);
                        }
                    }
                    None
                }
                WakeReason::TimerElapsed => {
                    if !matches!(step.park_reason, Some(ParkReason::Timer))
                        && step.wake_at_ms.is_none()
                    {
                        return Err(StepFoldError::InvalidTransition);
                    }
                    None
                }
                WakeReason::QuotaRestored => {
                    if !matches!(step.park_reason, Some(ParkReason::QuotaReset)) {
                        return Err(StepFoldError::InvalidTransition);
                    }
                    None
                }
                WakeReason::WorkflowResumed => {
                    if !matches!(step.park_reason, Some(ParkReason::WorkflowPause { .. })) {
                        return Err(StepFoldError::InvalidTransition);
                    }
                    None
                }
                WakeReason::Interrupted { .. } => None,
            };
            if let Some(key) = consume_signal_key {
                let slot_key = (step_id.clone(), key);
                let prev = state.signals.get(&slot_key).copied().unwrap_or_default();
                let next = advance_signal_slot(prev, SignalOp::Consume)?;
                state.signals.insert(slot_key, next);
            }
            let step = state.steps.get_mut(step_id).expect("step exists");
            step.phase = StepPhase::Running;
            step.park_reason = None;
            step.wake_at_ms = None;
            step.signal_keys.clear();
            step.ready_to_resume = false;
            Ok(())
        }
        JournalEntryKind::StepCancelRequested { step_id, .. } => {
            let has_live_child = state.has_live_non_detached_children(step_id);
            let step = state
                .steps
                .get_mut(step_id)
                .ok_or(StepFoldError::InvalidTransition)?;
            if step.phase == StepPhase::Settled {
                return Err(StepFoldError::InvalidTransition);
            }
            step.cancel_requested = true;
            if has_live_child && step.phase != StepPhase::Completing {
                step.phase = StepPhase::Completing;
                step.park_reason = None;
                step.wake_at_ms = None;
                step.signal_keys.clear();
                step.ready_to_resume = false;
                if step.pending_outcome.is_none() {
                    step.pending_outcome = Some(StepOutcome::Cancelled);
                }
            }
            Ok(())
        }
        JournalEntryKind::StepDraining {
            step_id,
            pending_outcome,
        } => {
            let step = state
                .steps
                .get_mut(step_id)
                .ok_or(StepFoldError::InvalidTransition)?;
            if matches!(step.phase, StepPhase::Completing | StepPhase::Settled) {
                return Err(StepFoldError::InvalidTransition);
            }
            step.phase = StepPhase::Completing;
            step.park_reason = None;
            step.wake_at_ms = None;
            step.signal_keys.clear();
            step.ready_to_resume = false;
            step.pending_outcome = Some(pending_outcome.clone());
            Ok(())
        }
        JournalEntryKind::StepSettled { step_id, outcome } => {
            let step = state
                .steps
                .get(step_id)
                .ok_or(StepFoldError::InvalidTransition)?;
            if step.phase == StepPhase::Settled {
                return Err(StepFoldError::InvalidTransition);
            }
            if !can_settle_parent(state.has_live_non_detached_children(step_id)) {
                return Err(StepFoldError::UnsettledChildren);
            }
            if step
                .pending_outcome
                .as_ref()
                .is_some_and(|expected| expected != outcome)
            {
                return Err(StepFoldError::InvalidTransition);
            }
            let workflow_key = {
                let step = state.steps.get_mut(step_id).expect("step exists");
                step.phase = StepPhase::Settled;
                step.active_attempt = None;
                step.park_reason = None;
                step.wake_at_ms = None;
                step.signal_keys.clear();
                step.ready_to_resume = false;
                step.pending_outcome = None;
                step.outcome = Some(outcome.clone());
                if step.lease_status == LeaseStatus::Active {
                    step.lease_status = LeaseStatus::Released;
                }
                match &step.effect {
                    StepEffect::WorkflowHostCall {
                        workflow_run_id,
                        workflow_seq,
                        ..
                    } => Some((workflow_run_id.clone(), *workflow_seq)),
                    _ => None,
                }
            };
            if let Some((run_id, seq)) = workflow_key
                && let Some(wf) = state.workflows.get_mut(&run_id)
                && let Some(rec) = wf.settled_calls.get_mut(&seq)
            {
                rec.outcome = Some(outcome.clone());
            }
            Ok(())
        }
        JournalEntryKind::StateDocUpdated {
            doc_key,
            revision,
            payload,
        } => {
            let prev = state
                .state_docs
                .get(doc_key)
                .map_or(0, |head| head.revision);
            if Some(*revision) != prev.checked_add(1) {
                return Err(StepFoldError::StateDocRevisionRegression);
            }
            state.state_docs.insert(
                doc_key.clone(),
                StateDocHead {
                    revision: *revision,
                    payload: payload.clone(),
                },
            );
            Ok(())
        }
        // Layer 4B records are orthogonal to the step fold.
        JournalEntryKind::LeaseAcquired(_)
        | JournalEntryKind::LeaseReleased
        | JournalEntryKind::BindingRegistered(_)
        | JournalEntryKind::TurnOpened { .. }
        | JournalEntryKind::TurnCommitted
        | JournalEntryKind::TurnClosed
        | JournalEntryKind::TxBatch(_)
        | JournalEntryKind::Standalone
        | JournalEntryKind::BranchHeadMoved(_)
        | JournalEntryKind::ToolResult(_)
        | JournalEntryKind::DeferredToolsLoaded(_)
        | JournalEntryKind::CompactionCommitted(_)
        | JournalEntryKind::ShakeOverlayCommitted(_)
        | JournalEntryKind::ReplayOverlayCommitted(_)
        | JournalEntryKind::RejectedSignature(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{
        LeaseAcquired, PendingKind, WaitInterruptCause, WaitPolicy, resolve_replay_policy,
    };

    fn lease_frame(generation: u64, seq: u64) -> Frame {
        Frame::new(
            generation,
            seq,
            JournalEntryKind::LeaseAcquired(LeaseAcquired {
                writer_uuid: [generation as u8; 16],
                prev_cut: None,
            }),
        )
        .unwrap()
    }

    fn intend(
        generation: u64,
        seq: u64,
        step_id: &str,
        parent: Option<&str>,
        detached: bool,
        replay: ReplayPolicy,
        lease_id: Option<&str>,
    ) -> Frame {
        Frame::new(
            generation,
            seq,
            JournalEntryKind::StepIntended {
                step_id: StepId::from(step_id),
                turn_id: 1,
                parent_step_id: parent.map(StepId::from),
                detached,
                effect: StepEffect::HostTool {
                    call_id: format!("call-{step_id}"),
                    tool_name: "tool".into(),
                },
                replay,
                budget_lease: lease_id.map(|id| BudgetLease {
                    lease_id: id.into(),
                    agent_spawn_grant: 1,
                }),
                args: Payload::new(b"{}"),
            },
        )
        .unwrap()
    }

    #[test]
    fn never_step_settles_interrupted_and_charges_active_lease_on_crash() {
        let frames = vec![
            lease_frame(1, 1),
            intend(
                1,
                2,
                "s1",
                None,
                false,
                resolve_replay_policy(false, true),
                Some("lease-1"),
            ),
            Frame::new(
                1,
                3,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("s1"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            lease_frame(2, 4),
        ];
        let mut state = fold_step_frames(&frames, 2).unwrap();
        let step = &state.steps[&StepId::from("s1")];
        assert_eq!(step.phase, StepPhase::Settled);
        assert_eq!(step.lease_status, LeaseStatus::Charged);
        assert_eq!(state.charged_leases.len(), 1);
        assert_eq!(
            step.outcome,
            Some(StepOutcome::Interrupted {
                partial_blob: None,
                attempts: 1,
            })
        );
        // Late stale-gen settlement and second attempt are both rejected.
        let late = Frame::new(
            1,
            5,
            JournalEntryKind::StepSettled {
                step_id: StepId::from("s1"),
                outcome: StepOutcome::Succeeded { result: None },
            },
        )
        .unwrap();
        assert_eq!(
            apply_step_frame(&mut state, &late, 2),
            Err(StepFoldError::StaleGeneration)
        );
        let retry = Frame::new(
            2,
            5,
            JournalEntryKind::StepAttemptStarted {
                step_id: StepId::from("s1"),
                attempt_id: AttemptId(2),
                attempt_no: 2,
            },
        )
        .unwrap();
        assert_eq!(
            apply_step_frame(&mut state, &retry, 2),
            Err(StepFoldError::InvalidTransition)
        );
    }

    #[test]
    fn safe_step_bounded_crash_restarts_and_checkpoint_reset() {
        let mut frames = vec![
            lease_frame(1, 1),
            intend(
                1,
                2,
                "s1",
                None,
                false,
                resolve_replay_policy(true, true),
                None,
            ),
            Frame::new(
                1,
                3,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("s1"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            lease_frame(2, 4), // restart 1
            Frame::new(
                2,
                5,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("s1"),
                    attempt_id: AttemptId(2),
                    attempt_no: 2,
                },
            )
            .unwrap(),
            Frame::new(
                2,
                6,
                JournalEntryKind::StepProgressCheckpointed {
                    step_id: StepId::from("s1"),
                    attempt_id: AttemptId(2),
                    checkpoint_blob: [7; 32],
                },
            )
            .unwrap(),
            lease_frame(3, 7), // reset -> restart 1 again
            Frame::new(
                3,
                8,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("s1"),
                    attempt_id: AttemptId(3),
                    attempt_no: 3,
                },
            )
            .unwrap(),
            lease_frame(4, 9), // restart 2 (exceeds max=1)
        ];
        let state = fold_step_frames(&frames, 1).unwrap();
        let step = &state.steps[&StepId::from("s1")];
        assert_eq!(step.phase, StepPhase::Settled);
        assert_eq!(
            step.outcome,
            Some(StepOutcome::RestartLimitExceeded { crash_restarts: 2 })
        );
        // Without checkpoint, 2nd crash immediately exceeds max=1.
        frames.truncate(5);
        frames.push(lease_frame(3, 6));
        let state2 = fold_step_frames(&frames, 1).unwrap();
        assert_eq!(
            state2.steps[&StepId::from("s1")].outcome,
            Some(StepOutcome::RestartLimitExceeded { crash_restarts: 2 })
        );
    }

    #[test]
    fn parked_step_survives_crash_and_enforces_human_payload_and_single_use_signal() {
        let mut state = StepFoldState::default();
        for frame in [
            lease_frame(1, 1),
            intend(1, 2, "s1", None, false, ReplayPolicy::Never, None),
            Frame::new(
                1,
                3,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("s1"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
        ] {
            apply_step_frame(&mut state, &frame, 2).unwrap();
        }
        // Zero digest rejected on HumanInteraction.
        let bad_park = Frame::new(
            1,
            4,
            JournalEntryKind::StepParked {
                step_id: StepId::from("s1"),
                reason: ParkReason::HumanInteraction {
                    kind: PendingKind::Permission,
                    interaction_id: "i1".into(),
                    call_id: "c1".into(),
                    hook_name: None,
                    prompt_payload_blob: [0; 32],
                },
                wake_at_ms: None,
                signal_keys: Vec::new(),
                checkpoint_blob: None,
            },
        )
        .unwrap();
        assert_eq!(
            apply_step_frame(&mut state, &bad_park, 2),
            Err(StepFoldError::MissingHumanInteractionPayload)
        );
        // Pre-buffered signal marks parked step ready immediately and is single-use.
        let sig1 = Frame::with_class(
            1,
            4,
            FrameClass::OutOfBand,
            JournalEntryKind::SignalDelivered {
                target_step_id: StepId::from("s1"),
                key: SignalKey::from("k1"),
                delivery_id: "d1".into(),
                payload: None,
            },
        )
        .unwrap();
        apply_step_frame(&mut state, &sig1, 2).unwrap();
        let good_park = Frame::new(
            1,
            5,
            JournalEntryKind::StepParked {
                step_id: StepId::from("s1"),
                reason: ParkReason::HumanInteraction {
                    kind: PendingKind::Question,
                    interaction_id: "i1".into(),
                    call_id: "c1".into(),
                    hook_name: None,
                    prompt_payload_blob: *blake3::hash(b"prompt").as_bytes(),
                },
                wake_at_ms: None,
                signal_keys: vec![SignalKey::from("k1")],
                checkpoint_blob: None,
            },
        )
        .unwrap();
        apply_step_frame(&mut state, &good_park, 2).unwrap();
        assert!(state.steps[&StepId::from("s1")].ready_to_resume);
        // Survives crash uninterrupted.
        apply_step_frame(&mut state, &lease_frame(2, 6), 2).unwrap();
        assert_eq!(state.steps[&StepId::from("s1")].phase, StepPhase::Parked);
        // Consume signal once.
        let resume = Frame::new(
            2,
            7,
            JournalEntryKind::StepResumed {
                step_id: StepId::from("s1"),
                wake: WakeReason::Signal {
                    key: SignalKey::from("k1"),
                    delivery_id: "d1".into(),
                },
            },
        )
        .unwrap();
        apply_step_frame(&mut state, &resume, 2).unwrap();
        // Re-park and re-deliver same key with fresh delivery_id: single-use no-op.
        let park2 = Frame::new(
            2,
            8,
            JournalEntryKind::StepParked {
                step_id: StepId::from("s1"),
                reason: ParkReason::ExternalSignal,
                wake_at_ms: None,
                signal_keys: vec![SignalKey::from("k1")],
                checkpoint_blob: None,
            },
        )
        .unwrap();
        apply_step_frame(&mut state, &park2, 2).unwrap();
        let sig2 = Frame::with_class(
            2,
            9,
            FrameClass::OutOfBand,
            JournalEntryKind::SignalDelivered {
                target_step_id: StepId::from("s1"),
                key: SignalKey::from("k1"),
                delivery_id: "d2".into(),
                payload: None,
            },
        )
        .unwrap();
        apply_step_frame(&mut state, &sig2, 2).unwrap();
        let resume2 = Frame::new(
            2,
            10,
            JournalEntryKind::StepResumed {
                step_id: StepId::from("s1"),
                wake: WakeReason::Signal {
                    key: SignalKey::from("k1"),
                    delivery_id: "d2".into(),
                },
            },
        )
        .unwrap();
        assert_eq!(
            apply_step_frame(&mut state, &resume2, 2),
            Err(StepFoldError::InvalidTransition)
        );
    }

    #[test]
    fn child_spawn_rejection_non_destructive_wait_and_bottom_up_settlement() {
        let mut state = StepFoldState::default();
        for frame in [
            lease_frame(1, 1),
            intend(1, 2, "p", None, false, ReplayPolicy::Never, None),
            Frame::new(
                1,
                3,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("p"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            intend(1, 4, "c1", Some("p"), false, ReplayPolicy::Never, None),
            Frame::new(
                1,
                5,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("c1"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            Frame::new(
                1,
                6,
                JournalEntryKind::StepParked {
                    step_id: StepId::from("p"),
                    reason: ParkReason::ChildSteps {
                        wait_on: vec![StepId::from("c1")],
                        policy: WaitPolicy::AllSettled,
                    },
                    wake_at_ms: None,
                    signal_keys: Vec::new(),
                    checkpoint_blob: None,
                },
            )
            .unwrap(),
            Frame::new(
                1,
                7,
                JournalEntryKind::StepResumed {
                    step_id: StepId::from("p"),
                    wake: WakeReason::Interrupted {
                        cause: WaitInterruptCause::HumanInterjection,
                    },
                },
            )
            .unwrap(),
        ] {
            apply_step_frame(&mut state, &frame, 2).unwrap();
        }
        // Non-destructive wait interrupt left child running and uncancelled.
        assert_eq!(state.steps[&StepId::from("c1")].phase, StepPhase::Running);
        assert!(!state.steps[&StepId::from("c1")].cancel_requested);
        // Settling parent while child is live fails bottom-up check.
        let bad_settle = Frame::new(
            1,
            8,
            JournalEntryKind::StepSettled {
                step_id: StepId::from("p"),
                outcome: StepOutcome::Succeeded { result: None },
            },
        )
        .unwrap();
        assert_eq!(
            apply_step_frame(&mut state, &bad_settle, 2),
            Err(StepFoldError::UnsettledChildren)
        );
        // Drain parent; new child spawns must be rejected.
        let drain = Frame::new(
            1,
            8,
            JournalEntryKind::StepDraining {
                step_id: StepId::from("p"),
                pending_outcome: StepOutcome::Cancelled,
            },
        )
        .unwrap();
        apply_step_frame(&mut state, &drain, 2).unwrap();
        assert_eq!(
            apply_step_frame(
                &mut state,
                &intend(1, 9, "c2", Some("p"), false, ReplayPolicy::Never, None),
                2
            ),
            Err(StepFoldError::ParentDrainingOrSettled)
        );
        // Settle child first, then parent succeeds.
        for frame in [
            Frame::new(
                1,
                9,
                JournalEntryKind::StepSettled {
                    step_id: StepId::from("c1"),
                    outcome: StepOutcome::Cancelled,
                },
            )
            .unwrap(),
            Frame::new(
                1,
                10,
                JournalEntryKind::StepSettled {
                    step_id: StepId::from("p"),
                    outcome: StepOutcome::Cancelled,
                },
            )
            .unwrap(),
        ] {
            apply_step_frame(&mut state, &frame, 2).unwrap();
        }
        assert_eq!(state.steps[&StepId::from("p")].phase, StepPhase::Settled);
    }

    #[test]
    fn workflow_seq_replay_and_monotonic_state_doc_revisions() {
        let root = workflow_root_lane_key("wf-1");
        let req0 = *blake3::hash(b"req0").as_bytes();
        let eff0 = StepEffect::workflow_host_call("wf-1".into(), root, 0, "ask".into(), req0);
        let StepEffect::WorkflowHostCall { lane_key: k0, .. } = eff0 else {
            unreachable!();
        };
        let req1 = *blake3::hash(b"req1").as_bytes();
        let eff1 = StepEffect::workflow_host_call("wf-1".into(), k0, 1, "tool".into(), req1);
        let StepEffect::WorkflowHostCall { lane_key: k1, .. } = eff1 else {
            unreachable!();
        };

        let mut state = StepFoldState::default();
        for frame in [
            lease_frame(1, 1),
            Frame::new(
                1,
                2,
                JournalEntryKind::StepIntended {
                    step_id: StepId::from("wf0"),
                    turn_id: 1,
                    parent_step_id: None,
                    detached: false,
                    effect: eff0,
                    replay: ReplayPolicy::Never,
                    budget_lease: None,
                    args: Payload::new(b"{}"),
                },
            )
            .unwrap(),
            Frame::new(
                1,
                3,
                JournalEntryKind::StepSettled {
                    step_id: StepId::from("wf0"),
                    outcome: StepOutcome::Succeeded {
                        result: Some(Payload::new(b"ok")),
                    },
                },
            )
            .unwrap(),
            Frame::new(
                1,
                4,
                JournalEntryKind::StepIntended {
                    step_id: StepId::from("wf1"),
                    turn_id: 1,
                    parent_step_id: None,
                    detached: false,
                    effect: eff1,
                    replay: ReplayPolicy::Never,
                    budget_lease: None,
                    args: Payload::new(b"{}"),
                },
            )
            .unwrap(),
            Frame::new(
                1,
                5,
                JournalEntryKind::StateDocUpdated {
                    doc_key: "workflow:wf-1".into(),
                    revision: 1,
                    payload: Payload::new(b"v1"),
                },
            )
            .unwrap(),
        ] {
            apply_step_frame(&mut state, &frame, 2).unwrap();
        }
        assert!(state.verify_workflow_replay("wf-1", 0, "ask", req0, k0).is_ok());
        assert!(state.verify_workflow_replay("wf-1", 1, "tool", req1, k1).is_ok());
        assert_eq!(
            state.verify_workflow_replay("wf-1", 1, "tool", req0, k1),
            Err(StepFoldError::WorkflowLaneKeyMismatch)
        );
        // Gap in workflow_seq rejected.
        let gap = Frame::new(
            1,
            6,
            JournalEntryKind::StepIntended {
                step_id: StepId::from("wf3"),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::workflow_host_call("wf-1".into(), k1, 3, "ask".into(), req0),
                replay: ReplayPolicy::Never,
                budget_lease: None,
                args: Payload::new(b"{}"),
            },
        )
        .unwrap();
        assert_eq!(
            apply_step_frame(&mut state, &gap, 2),
            Err(StepFoldError::WorkflowSeqMismatch)
        );
        // Non-monotonic StateDocUpdated revision rejected.
        let bad_doc = Frame::new(
            1,
            6,
            JournalEntryKind::StateDocUpdated {
                doc_key: "workflow:wf-1".into(),
                revision: 1,
                payload: Payload::new(b"dup"),
            },
        )
        .unwrap();
        assert_eq!(
            apply_step_frame(&mut state, &bad_doc, 2),
            Err(StepFoldError::StateDocRevisionRegression)
        );
    }

    #[test]
    fn crash_recovery_propagates_bottom_up_across_multi_level_grandchild_trees() {
        let frames = vec![
            lease_frame(1, 1),
            intend(1, 2, "gp", None, false, ReplayPolicy::Never, Some("lease-gp")),
            Frame::new(
                1,
                3,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("gp"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            intend(1, 4, "child", Some("gp"), false, ReplayPolicy::Never, None),
            Frame::new(
                1,
                5,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("child"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            intend(1, 6, "gc", Some("child"), false, ReplayPolicy::Never, None),
            Frame::new(
                1,
                7,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("gc"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            Frame::new(
                1,
                8,
                JournalEntryKind::StepParked {
                    step_id: StepId::from("gc"),
                    reason: ParkReason::HumanInteraction {
                        kind: PendingKind::Permission,
                        interaction_id: "i-gc".into(),
                        call_id: "c-gc".into(),
                        hook_name: None,
                        prompt_payload_blob: *blake3::hash(b"gc-prompt").as_bytes(),
                    },
                    wake_at_ms: None,
                    signal_keys: Vec::new(),
                    checkpoint_blob: None,
                },
            )
            .unwrap(),
            // Process crash and successor lease acquisition.
            lease_frame(2, 9),
        ];

        let mut state = fold_step_frames(&frames, 2).unwrap();
        assert_eq!(state.steps[&StepId::from("gc")].phase, StepPhase::Parked);
        assert_eq!(state.steps[&StepId::from("child")].phase, StepPhase::Completing);
        assert_eq!(state.steps[&StepId::from("gp")].phase, StepPhase::Completing);
        assert_eq!(state.steps[&StepId::from("gp")].lease_status, LeaseStatus::Charged);
        assert_eq!(state.steps[&StepId::from("gp")].active_attempt, None);
        assert_eq!(state.steps[&StepId::from("child")].active_attempt, None);
        // Settling grandparent before child settles must be rejected.
        let bad_gp_settle = Frame::new(
            2,
            10,
            JournalEntryKind::StepSettled {
                step_id: StepId::from("gp"),
                outcome: StepOutcome::Interrupted {
                    partial_blob: None,
                    attempts: 1,
                },
            },
        )
        .unwrap();
        assert_eq!(
            apply_step_frame(&mut state, &bad_gp_settle, 2),
            Err(StepFoldError::UnsettledChildren)
        );
        // Settle bottom-up: gc -> child -> gp.
        for frame in [
            Frame::new(
                2,
                10,
                JournalEntryKind::StepResumed {
                    step_id: StepId::from("gc"),
                    wake: WakeReason::HumanResponse {
                        interaction_id: "i-gc".into(),
                    },
                },
            )
            .unwrap(),
            Frame::new(
                2,
                11,
                JournalEntryKind::StepSettled {
                    step_id: StepId::from("gc"),
                    outcome: StepOutcome::Succeeded { result: None },
                },
            )
            .unwrap(),
            Frame::new(
                2,
                12,
                JournalEntryKind::StepSettled {
                    step_id: StepId::from("child"),
                    outcome: StepOutcome::Interrupted {
                        partial_blob: None,
                        attempts: 1,
                    },
                },
            )
            .unwrap(),
            Frame::new(
                2,
                13,
                JournalEntryKind::StepSettled {
                    step_id: StepId::from("gp"),
                    outcome: StepOutcome::Interrupted {
                        partial_blob: None,
                        attempts: 1,
                    },
                },
            )
            .unwrap(),
        ] {
            apply_step_frame(&mut state, &frame, 2).unwrap();
        }
        assert_eq!(state.steps[&StepId::from("gp")].phase, StepPhase::Settled);
    }

    #[test]
    fn rejected_workflow_intent_leaves_state_workflows_unmodified() {
        let mut state = StepFoldState::default();
        apply_step_frame(&mut state, &lease_frame(1, 1), 2).unwrap();
        let req0 = *blake3::hash(b"req0").as_bytes();
        let bad_seq = Frame::new(
            1,
            2,
            JournalEntryKind::StepIntended {
                step_id: StepId::from("wf-gap"),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::workflow_host_call(
                    "wf-fresh".into(),
                    workflow_root_lane_key("wf-fresh"),
                    1,
                    "ask".into(),
                    req0,
                ),
                replay: ReplayPolicy::Never,
                budget_lease: None,
                args: Payload::new(b"{}"),
            },
        )
        .unwrap();
        assert_eq!(
            apply_step_frame(&mut state, &bad_seq, 2),
            Err(StepFoldError::WorkflowSeqMismatch)
        );
        assert!(!state.workflows.contains_key("wf-fresh"));
        // Subsequent custom seed must take effect cleanly.
        let custom_root = *blake3::hash(b"custom-seed").as_bytes();
        state.seed_workflow_lane("wf-fresh", custom_root);
        let good = Frame::new(
            1,
            3,
            JournalEntryKind::StepIntended {
                step_id: StepId::from("wf-0"),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::workflow_host_call(
                    "wf-fresh".into(),
                    custom_root,
                    0,
                    "ask".into(),
                    req0,
                ),
                replay: ReplayPolicy::Never,
                budget_lease: None,
                args: Payload::new(b"{}"),
            },
        )
        .unwrap();
        apply_step_frame(&mut state, &good, 2).unwrap();
        assert_eq!(state.workflows["wf-fresh"].next_seq, 1);
    }

    #[test]
    fn cancel_on_settled_step_is_rejected_and_signal_keys_clear_on_resume() {
        let mut state = StepFoldState::default();
        for frame in [
            lease_frame(1, 1),
            intend(1, 2, "s1", None, false, ReplayPolicy::Never, None),
            Frame::new(
                1,
                3,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("s1"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            Frame::new(
                1,
                4,
                JournalEntryKind::StepParked {
                    step_id: StepId::from("s1"),
                    reason: ParkReason::HumanInteraction {
                        kind: PendingKind::Permission,
                        interaction_id: "i1".into(),
                        call_id: "c1".into(),
                        hook_name: None,
                        prompt_payload_blob: *blake3::hash(b"p").as_bytes(),
                    },
                    wake_at_ms: None,
                    signal_keys: Vec::new(),
                    checkpoint_blob: None,
                },
            )
            .unwrap(),
            // Unrelated signal must not flip ready_to_resume on a HumanInteraction park.
            Frame::with_class(
                1,
                5,
                FrameClass::OutOfBand,
                JournalEntryKind::SignalDelivered {
                    target_step_id: StepId::from("s1"),
                    key: SignalKey::from("k-unrelated"),
                    delivery_id: "d1".into(),
                    payload: None,
                },
            )
            .unwrap(),
        ] {
            apply_step_frame(&mut state, &frame, 2).unwrap();
        }
        assert!(!state.steps[&StepId::from("s1")].ready_to_resume);
        for frame in [
            Frame::new(
                1,
                6,
                JournalEntryKind::StepResumed {
                    step_id: StepId::from("s1"),
                    wake: WakeReason::HumanResponse {
                        interaction_id: "i1".into(),
                    },
                },
            )
            .unwrap(),
            Frame::new(
                1,
                7,
                JournalEntryKind::StepSettled {
                    step_id: StepId::from("s1"),
                    outcome: StepOutcome::Succeeded { result: None },
                },
            )
            .unwrap(),
        ] {
            apply_step_frame(&mut state, &frame, 2).unwrap();
        }
        assert!(state.steps[&StepId::from("s1")].signal_keys.is_empty());
        assert_eq!(state.steps[&StepId::from("s1")].active_attempt, None);
        let late_cancel = Frame::with_class(
            1,
            8,
            FrameClass::OutOfBand,
            JournalEntryKind::StepCancelRequested {
                step_id: StepId::from("s1"),
                reason: "late".into(),
            },
        )
        .unwrap();
        assert_eq!(
            apply_step_frame(&mut state, &late_cancel, 2),
            Err(StepFoldError::InvalidTransition)
        );
        assert!(!state.steps[&StepId::from("s1")].cancel_requested);
    }

    #[test]
    fn wake_reason_must_match_park_reason_and_human_response_consumes_signal_slot() {
        // R01 & F-22: Wrong signal key, wrong interaction_id, wrong TimerElapsed, or
        // ChildSettled for a still-running child must be rejected without mutating state.
        let mut state = StepFoldState::default();
        for frame in [
            lease_frame(1, 1),
            intend(1, 2, "p", None, false, ReplayPolicy::Never, None),
            Frame::new(
                1,
                3,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("p"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            Frame::new(
                1,
                4,
                JournalEntryKind::StepParked {
                    step_id: StepId::from("p"),
                    reason: ParkReason::HumanInteraction {
                        kind: PendingKind::Permission,
                        interaction_id: "A".into(),
                        call_id: "c1".into(),
                        hook_name: None,
                        prompt_payload_blob: *blake3::hash(b"perm-A").as_bytes(),
                    },
                    wake_at_ms: None,
                    signal_keys: vec![SignalKey::from("A")],
                    checkpoint_blob: None,
                },
            )
            .unwrap(),
            Frame::with_class(
                1,
                5,
                FrameClass::OutOfBand,
                JournalEntryKind::SignalDelivered {
                    target_step_id: StepId::from("p"),
                    key: SignalKey::from("B"),
                    delivery_id: "d-b".into(),
                    payload: None,
                },
            )
            .unwrap(),
        ] {
            apply_step_frame(&mut state, &frame, 2).unwrap();
        }
        let snapshot = state.clone();
        for bad_wake in [
            WakeReason::Signal {
                key: SignalKey::from("B"),
                delivery_id: "d-b".into(),
            },
            WakeReason::HumanResponse {
                interaction_id: "B".into(),
            },
            WakeReason::TimerElapsed,
            WakeReason::ChildSettled {
                child_step_id: StepId::from("nonexistent"),
            },
        ] {
            let f = Frame::new(
                1,
                6,
                JournalEntryKind::StepResumed {
                    step_id: StepId::from("p"),
                    wake: bad_wake,
                },
            )
            .unwrap();
            assert_eq!(
                apply_step_frame(&mut state, &f, 2),
                Err(StepFoldError::InvalidTransition)
            );
            assert_eq!(state, snapshot, "rejected wake must leave fold state unchanged");
        }

        // Deliver matching signal "A" and wake via HumanResponse("A"): must consume slot "A".
        apply_step_frame(
            &mut state,
            &Frame::with_class(
                1,
                6,
                FrameClass::OutOfBand,
                JournalEntryKind::SignalDelivered {
                    target_step_id: StepId::from("p"),
                    key: SignalKey::from("A"),
                    delivery_id: "d-a".into(),
                    payload: None,
                },
            )
            .unwrap(),
            2,
        )
        .unwrap();
        apply_step_frame(
            &mut state,
            &Frame::new(
                1,
                7,
                JournalEntryKind::StepResumed {
                    step_id: StepId::from("p"),
                    wake: WakeReason::HumanResponse {
                        interaction_id: "A".into(),
                    },
                },
            )
            .unwrap(),
            2,
        )
        .unwrap();
        assert_eq!(
            state.signals.get(&(StepId::from("p"), SignalKey::from("A"))),
            Some(&SignalSlot::Consumed)
        );
    }

    #[test]
    fn step_settled_enforces_pending_outcome_from_recovery_or_drain() {
        // R02 / F-05: A Never parent crashing with a parked child recovers to Completing
        // with pending_outcome = Interrupted; finalizing with Succeeded must be rejected.
        let mut state = StepFoldState::default();
        for frame in [
            lease_frame(1, 1),
            intend(1, 2, "p", None, false, ReplayPolicy::Never, Some("l1")),
            Frame::new(
                1,
                3,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("p"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            intend(1, 4, "c", Some("p"), false, ReplayPolicy::Never, None),
            Frame::new(
                1,
                5,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("c"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            Frame::new(
                1,
                6,
                JournalEntryKind::StepParked {
                    step_id: StepId::from("c"),
                    reason: ParkReason::HumanInteraction {
                        kind: PendingKind::Question,
                        interaction_id: "ic".into(),
                        call_id: "cc".into(),
                        hook_name: None,
                        prompt_payload_blob: *blake3::hash(b"q").as_bytes(),
                    },
                    wake_at_ms: None,
                    signal_keys: Vec::new(),
                    checkpoint_blob: None,
                },
            )
            .unwrap(),
            lease_frame(2, 7),
            Frame::new(
                2,
                8,
                JournalEntryKind::StepResumed {
                    step_id: StepId::from("c"),
                    wake: WakeReason::HumanResponse {
                        interaction_id: "ic".into(),
                    },
                },
            )
            .unwrap(),
            Frame::new(
                2,
                9,
                JournalEntryKind::StepSettled {
                    step_id: StepId::from("c"),
                    outcome: StepOutcome::Succeeded { result: None },
                },
            )
            .unwrap(),
        ] {
            apply_step_frame(&mut state, &frame, 2).unwrap();
        }
        assert_eq!(state.steps[&StepId::from("p")].phase, StepPhase::Completing);
        // Conflicting Succeeded must fail.
        let wrong_settle = Frame::new(
            2,
            10,
            JournalEntryKind::StepSettled {
                step_id: StepId::from("p"),
                outcome: StepOutcome::Succeeded { result: None },
            },
        )
        .unwrap();
        assert_eq!(
            apply_step_frame(&mut state, &wrong_settle, 2),
            Err(StepFoldError::InvalidTransition)
        );
        // Matching Interrupted succeeds.
        let right_settle = Frame::new(
            2,
            10,
            JournalEntryKind::StepSettled {
                step_id: StepId::from("p"),
                outcome: StepOutcome::Interrupted {
                    partial_blob: None,
                    attempts: 1,
                },
            },
        )
        .unwrap();
        apply_step_frame(&mut state, &right_settle, 2).unwrap();
        assert_eq!(state.steps[&StepId::from("p")].phase, StepPhase::Settled);
    }

    #[test]
    fn cancelled_safe_step_never_reverts_to_intended_or_reexecutes_after_crash() {
        // R03 / F-06: Cancelled Safe step (both childless and with live child) must never
        // recover to Intended or allow a new attempt after crash.
        let mut state = StepFoldState::default();
        for frame in [
            lease_frame(1, 1),
            intend(1, 2, "solo", None, false, ReplayPolicy::Safe, Some("l-solo")),
            Frame::new(
                1,
                3,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("solo"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            Frame::with_class(
                1,
                4,
                FrameClass::OutOfBand,
                JournalEntryKind::StepCancelRequested {
                    step_id: StepId::from("solo"),
                    reason: "user cancel".into(),
                },
            )
            .unwrap(),
            // Parent with live child cancelled out-of-band immediately enters Completing.
            intend(1, 5, "p", None, false, ReplayPolicy::Safe, Some("l-p")),
            Frame::new(
                1,
                6,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("p"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            intend(1, 7, "c", Some("p"), false, ReplayPolicy::Never, None),
            Frame::new(
                1,
                8,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from("c"),
                    attempt_id: AttemptId(1),
                    attempt_no: 1,
                },
            )
            .unwrap(),
            Frame::with_class(
                1,
                9,
                FrameClass::OutOfBand,
                JournalEntryKind::StepCancelRequested {
                    step_id: StepId::from("p"),
                    reason: "user cancel".into(),
                },
            )
            .unwrap(),
        ] {
            apply_step_frame(&mut state, &frame, 2).unwrap();
        }
        assert_eq!(state.steps[&StepId::from("p")].phase, StepPhase::Completing);
        assert_eq!(
            state.steps[&StepId::from("p")].pending_outcome,
            Some(StepOutcome::Cancelled)
        );
        // Crash & recover: solo must settle Cancelled (not Intended); p stays Completing.
        apply_step_frame(&mut state, &lease_frame(2, 10), 2).unwrap();
        assert_eq!(state.steps[&StepId::from("solo")].phase, StepPhase::Settled);
        assert_eq!(
            state.steps[&StepId::from("solo")].outcome,
            Some(StepOutcome::Cancelled)
        );
        assert_eq!(state.steps[&StepId::from("p")].phase, StepPhase::Completing);
        // Attempt 2 on either must be rejected.
        for sid in ["solo", "p"] {
            let retry = Frame::new(
                2,
                11,
                JournalEntryKind::StepAttemptStarted {
                    step_id: StepId::from(sid),
                    attempt_id: AttemptId(2),
                    attempt_no: 2,
                },
            )
            .unwrap();
            assert_eq!(
                apply_step_frame(&mut state, &retry, 2),
                Err(StepFoldError::InvalidTransition)
            );
        }
        // R04 pure helper: second effect on same active attempt must be rejected.
        assert!(can_execute_effect(StepPhase::Running, 2, 0));
        assert!(!can_execute_effect(StepPhase::Running, 2, 2));
    }
}
