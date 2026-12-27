//! A line is `v2 <8 hex length> <8 hex CRC32C> <JSON>\n`. Both fields cover the JSON bytes.

use crc::{CRC_32_ISCSI, Crc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::affinity::{RejectedSignature, ReplayAffinity, ReplayOverlay};
use crate::compaction::{CompactionCommitted, ShakeOverlayCommitted};
use crate::pairing::DeferredToolsLoaded;

pub const INLINE_LIMIT: usize = 16 * 1024;
pub const SEGMENT_LIMIT: usize = 16 * 1024 * 1024;
const HEADER: usize = 21;
const CRC32C: Crc<u32> = Crc::<u32>::new(&CRC_32_ISCSI);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CasBlobRef {
    pub blake3: String,
    pub len: u64,
}

impl CasBlobRef {
    pub fn new(bytes: &[u8]) -> Self {
        Self {
            blake3: blake3::hash(bytes).to_hex().to_string(),
            len: bytes.len() as u64,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.blake3.len() == 64
            && self
                .blake3
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Payload {
    Inline(Vec<u8>),
    Cas(CasBlobRef),
}

impl Payload {
    /// The caller publishes any referenced blob before appending the frame.
    pub fn new(bytes: &[u8]) -> Self {
        if bytes.len() > INLINE_LIMIT {
            Self::Cas(CasBlobRef::new(bytes))
        } else {
            Self::Inline(bytes.to_vec())
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::Inline(bytes) => bytes.len() <= INLINE_LIMIT,
            Self::Cas(blob) => blob.len > INLINE_LIMIT as u64 && blob.is_valid(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SegmentCutRef {
    pub prev_gen: u64,
    pub prev_writer_uuid: [u8; 16],
    /// Physical sequence, including out-of-band writes.
    pub accepted_through_seq: u64,
    /// Cumulative count of accepted in-band frames across generations.
    pub accepted_through_in_band_seq: u64,
    pub accepted_tail_crc32c: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseAcquired {
    pub writer_uuid: [u8; 16],
    pub prev_cut: Option<SegmentCutRef>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FrameClass {
    InBand,
    OutOfBand,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BranchHeadMoved {
    pub entry_id: u64,
    pub parent_entry_id: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnBinding {
    pub model: String,
    pub effort: String,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallRef {
    pub entry_id: u64,
    pub ordinal: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    pub ordinal: u64,
    pub input: Payload,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolResult {
    pub call: CallRef,
    pub interrupted: bool,
    pub output: Payload,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FactKind {
    Update,
    Usage,
    Edit,
    Rewind,
    Metadata,
    Import,
    ChildContract,
    Receipt,
    /// Append canonical conversation items, or replace them at a checked cut.
    ChatAppend,
    ChatSnapshot,
    UpdatesSnapshot,
    RewindPoint,
    Announcement,
    Btw,
    Event,
    Checkpoint([u8; 16]),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationFact {
    pub kind: FactKind,
    pub payload: Payload,
}

/// Facts share the entry's frame and its retry-stable operation ID.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Operation {
    V1 {
        operation_id: String,
        facts: Vec<OperationFact>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum TurnRecord {
    TurnCommitted,
    TurnClosed,
}

const COMMIT: [TurnRecord; 2] = [TurnRecord::TurnCommitted, TurnRecord::TurnClosed];

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TxBatch {
    pub entry_id: u64,
    pub parent_entry_id: u64,
    pub binding: TurnBinding,
    pub calls: Vec<ToolCall>,
    pub loads: DeferredToolsLoaded,
    pub overlays: ReplayOverlay,
    pub payloads: Vec<Payload>,
    records: [TurnRecord; 2],
}

impl TxBatch {
    pub fn new(
        entry_id: u64,
        parent_entry_id: u64,
        binding: TurnBinding,
        payloads: Vec<Payload>,
    ) -> Self {
        Self {
            entry_id,
            parent_entry_id,
            binding,
            calls: Vec::new(),
            loads: DeferredToolsLoaded::default(),
            overlays: ReplayOverlay::default(),
            payloads,
            records: COMMIT,
        }
    }

    fn valid(&self) -> bool {
        let mut ordinals = std::collections::BTreeSet::new();
        self.records == COMMIT
            && !self.binding.model.is_empty()
            && !self.binding.effort.is_empty()
            && self
                .calls
                .iter()
                .all(|call| ordinals.insert(call.ordinal) && call.input.valid())
            && self.payloads.iter().all(Payload::valid)
    }
}

pub type Blake3Hash = [u8; 32];

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StepId(pub String);

impl StepId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<&str> for StepId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for StepId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl AsRef<str> for StepId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for StepId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AttemptId(pub u64);

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SignalKey(pub String);

impl SignalKey {
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<&str> for SignalKey {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for SignalKey {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl AsRef<str> for SignalKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SignalKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayPolicy {
    #[default]
    Never,
    Safe,
}

/// Double-keyed replayability: a step is replay-safe only when both the tool contract
/// and the caller explicitly agree.
pub const fn resolve_replay_policy(
    tool_allows_safe: bool,
    caller_requests_safe: bool,
) -> ReplayPolicy {
    if tool_allows_safe && caller_requests_safe {
        ReplayPolicy::Safe
    } else {
        ReplayPolicy::Never
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetLease {
    pub lease_id: String,
    pub agent_spawn_grant: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitPolicy {
    AllSettled,
    FailFast,
    Any,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitInterruptCause {
    HumanInterjection,
    ParentInterject,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum WakeReason {
    TimerElapsed,
    Signal {
        key: SignalKey,
        delivery_id: String,
    },
    HumanResponse {
        interaction_id: String,
    },
    ChildSettled {
        child_step_id: StepId,
    },
    Interrupted {
        cause: WaitInterruptCause,
    },
    QuotaRestored,
    WorkflowResumed,
}

/// Domain-separated root lane key for a workflow run.
pub fn workflow_root_lane_key(workflow_run_id: &str) -> Blake3Hash {
    blake3::derive_key("session-v2 workflow-root", workflow_run_id.as_bytes())
}

/// Domain-separated chained lane key for a `WorkflowHostCall` step.
pub fn workflow_lane_key(
    previous_lane_key: Blake3Hash,
    workflow_seq: u64,
    call_kind: &str,
    request_hash: Blake3Hash,
) -> Blake3Hash {
    let mut hasher = blake3::Hasher::new_derive_key("session-v2 WorkflowHostCall");
    hasher.update(&previous_lane_key);
    hasher.update(&workflow_seq.to_le_bytes());
    hasher.update(&request_hash);
    hasher.update(call_kind.as_bytes());
    *hasher.finalize().as_bytes()
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum StepEffect {
    HostTool {
        call_id: String,
        tool_name: String,
    },
    CustomCodeModeTool {
        call_id: String,
        tool_name: String,
    },
    NestedToolCall {
        parent_step: StepId,
        key: String,
        tool_name: String,
    },
    SubagentInvocation {
        child_session_id: String,
        detached: bool,
    },
    WorkflowHostCall {
        workflow_run_id: String,
        workflow_seq: u64,
        call_kind: String,
        request_hash: Blake3Hash,
        lane_key: Blake3Hash,
    },
    CompactionJob {
        compaction_id: String,
    },
}

impl StepEffect {
    /// Seed each lane with its own root, then pass its preceding key on each call.
    pub fn workflow_host_call(
        workflow_run_id: String,
        previous_lane_key: Blake3Hash,
        workflow_seq: u64,
        call_kind: String,
        request_hash: Blake3Hash,
    ) -> Self {
        let lane_key = workflow_lane_key(previous_lane_key, workflow_seq, &call_kind, request_hash);
        Self::WorkflowHostCall {
            workflow_run_id,
            workflow_seq,
            call_kind,
            request_hash,
            lane_key,
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::HostTool { call_id, tool_name }
            | Self::CustomCodeModeTool { call_id, tool_name } => {
                !call_id.is_empty() && !tool_name.is_empty()
            }
            Self::NestedToolCall {
                parent_step,
                key,
                tool_name,
            } => !parent_step.is_empty() && !key.is_empty() && !tool_name.is_empty(),
            Self::SubagentInvocation {
                child_session_id, ..
            } => !child_session_id.is_empty(),
            Self::WorkflowHostCall {
                workflow_run_id,
                call_kind,
                ..
            } => !workflow_run_id.is_empty() && !call_kind.is_empty(),
            Self::CompactionJob { compaction_id } => !compaction_id.is_empty(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum StepOutcome {
    Succeeded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Payload>,
    },
    Failed {
        code: String,
        message: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_error"
        )]
        structured_error: Option<serde_json::Value>,
    },
    Interrupted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_blob: Option<Blake3Hash>,
        attempts: u8,
    },
    RestartLimitExceeded {
        crash_restarts: u8,
    },
    Denied {
        reason: String,
    },
    Cancelled,
}

impl StepOutcome {
    fn valid(&self) -> bool {
        match self {
            Self::Succeeded { result } => result.as_ref().is_none_or(Payload::valid),
            Self::Failed { code, .. } => !code.is_empty(),
            Self::Denied { reason } => !reason.is_empty(),
            Self::Interrupted { .. } | Self::RestartLimitExceeded { .. } | Self::Cancelled => true,
        }
    }

    fn canonicalize(&mut self) {
        if let Self::Failed {
            structured_error: Some(value),
            ..
        } = self
        {
            canonicalize_json_value(value);
        }
    }
}

/// Sort all nested JSON object keys so builds with `serde_json/preserve_order`
/// and default-feature builds emit and verify identical canonical frame bytes.
fn canonicalize_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                canonicalize_json_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(String, serde_json::Value)> =
                std::mem::take(map).into_iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
            for (key, mut val) in entries {
                canonicalize_json_value(&mut val);
                map.insert(key, val);
            }
        }
        _ => {}
    }
}

// A missing error and a recorded JSON null must round-trip separately.
fn present_error<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(d).map(Some)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingKind {
    Permission,
    Question,
    PlanApproval,
    McpElicitation,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ParkReason {
    HumanInteraction {
        kind: PendingKind,
        interaction_id: String,
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hook_name: Option<String>,
        prompt_payload_blob: Blake3Hash,
    },
    ClientTool {
        call_id: String,
        tool_name: String,
    },
    SubagentWait {
        child_session_id: String,
    },
    ChildSteps {
        wait_on: Vec<StepId>,
        policy: WaitPolicy,
    },
    Timer,
    QuotaReset,
    ExternalSignal,
    WorkflowPause {
        pause_kind: String,
        message: String,
    },
}

impl ParkReason {
    fn valid(&self) -> bool {
        match self {
            Self::HumanInteraction {
                interaction_id,
                call_id,
                ..
            } => !interaction_id.is_empty() && !call_id.is_empty(),
            Self::ClientTool { call_id, tool_name } => !call_id.is_empty() && !tool_name.is_empty(),
            Self::SubagentWait { child_session_id } => !child_session_id.is_empty(),
            Self::ChildSteps { wait_on, .. } => wait_on.iter().all(|id| !id.is_empty()),
            Self::WorkflowPause { pause_kind, .. } => !pause_kind.is_empty(),
            Self::Timer | Self::QuotaReset | Self::ExternalSignal => true,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", deny_unknown_fields)]
pub enum JournalEntryKind {
    LeaseAcquired(LeaseAcquired),
    LeaseReleased,
    BindingRegistered(ReplayAffinity),
    TurnOpened { prompt_id: String, input: Payload },
    TurnCommitted,
    TurnClosed,
    TxBatch(TxBatch),
    Standalone,
    BranchHeadMoved(BranchHeadMoved),
    ToolResult(ToolResult),
    DeferredToolsLoaded(DeferredToolsLoaded),
    CompactionCommitted(CompactionCommitted),
    ShakeOverlayCommitted(ShakeOverlayCommitted),
    ReplayOverlayCommitted(ReplayOverlay),
    RejectedSignature(RejectedSignature),
    // Layer 4A durable step execution records.
    StepIntended {
        step_id: StepId,
        turn_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_step_id: Option<StepId>,
        detached: bool,
        effect: StepEffect,
        replay: ReplayPolicy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget_lease: Option<BudgetLease>,
        args: Payload,
    },
    StepAttemptStarted {
        step_id: StepId,
        attempt_id: AttemptId,
        attempt_no: u32,
    },
    StepProgressCheckpointed {
        step_id: StepId,
        attempt_id: AttemptId,
        checkpoint_blob: Blake3Hash,
    },
    StepOutputRecorded {
        step_id: StepId,
        ordinal: u32,
        output: Payload,
    },
    StepParked {
        step_id: StepId,
        reason: ParkReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        signal_keys: Vec<SignalKey>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint_blob: Option<Blake3Hash>,
    },
    SignalDelivered {
        target_step_id: StepId,
        key: SignalKey,
        delivery_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<Payload>,
    },
    StepResumed {
        step_id: StepId,
        wake: WakeReason,
    },
    StepCancelRequested {
        step_id: StepId,
        reason: String,
    },
    StepDraining {
        step_id: StepId,
        pending_outcome: StepOutcome,
    },
    StepSettled {
        step_id: StepId,
        outcome: StepOutcome,
    },
    StateDocUpdated {
        doc_key: String,
        revision: u64,
        payload: Payload,
    },
}

/// Only signals and cancel requests may bypass strict in-band ordering.
pub const fn entry_allows_out_of_band(entry: &JournalEntryKind) -> bool {
    matches!(
        entry,
        JournalEntryKind::SignalDelivered { .. } | JournalEntryKind::StepCancelRequested { .. }
    )
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    r#gen: u64,
    seq: u64,
    class: FrameClass,
    #[serde(skip_serializing_if = "Option::is_none")]
    prev_seg_end_crc32c: Option<u32>,
    entry: JournalEntryKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation: Option<Operation>,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum FrameError {
    #[error("incomplete final journal line")]
    TornTail,
    #[error("corrupt v2 framing or payload")]
    CorruptFrame,
    #[error("journal checksum mismatch")]
    ChecksumMismatch,
    #[error("journal frame exceeds the segment size")]
    TooLarge,
    #[error("invalid atomic turn batch")]
    InvalidBatch,
}

/// Only validated frames can enter the fold. The encoded bytes define the seal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Frame {
    body: Envelope,
    crc32c: u32,
    line: Vec<u8>,
    unlinked_len: usize,
}

impl Frame {
    pub fn new(generation: u64, seq: u64, entry: JournalEntryKind) -> Result<Self, FrameError> {
        Self::with_class(generation, seq, FrameClass::InBand, entry)
    }

    pub fn with_class(
        generation: u64,
        seq: u64,
        class: FrameClass,
        entry: JournalEntryKind,
    ) -> Result<Self, FrameError> {
        Self::build(Envelope {
            r#gen: generation,
            seq,
            class,
            prev_seg_end_crc32c: None,
            entry,
            operation: None,
        })
    }

    pub fn with_operation(
        generation: u64,
        seq: u64,
        entry: JournalEntryKind,
        operation: Operation,
    ) -> Result<Self, FrameError> {
        Self::build(Envelope {
            r#gen: generation,
            seq,
            class: FrameClass::InBand,
            prev_seg_end_crc32c: None,
            entry,
            operation: Some(operation),
        })
    }

    fn build(mut body: Envelope) -> Result<Self, FrameError> {
        if body.r#gen == 0 || body.seq == 0 {
            return Err(FrameError::CorruptFrame);
        }
        if body.class == FrameClass::OutOfBand && !entry_allows_out_of_band(&body.entry) {
            return Err(FrameError::CorruptFrame);
        }
        let standalone = matches!(body.entry, JournalEntryKind::Standalone);
        if let Some(Operation::V1 {
            operation_id,
            facts,
        }) = &body.operation
        {
            if body.class != FrameClass::InBand
                || operation_id.is_empty()
                || (standalone && facts.is_empty())
                || facts.iter().any(|fact| !fact.payload.valid())
            {
                return Err(FrameError::CorruptFrame);
            }
        } else if standalone {
            return Err(FrameError::CorruptFrame);
        }
        match &body.entry {
            JournalEntryKind::TurnOpened { prompt_id, input }
                if prompt_id.is_empty() || !input.valid() =>
            {
                return Err(FrameError::CorruptFrame);
            }
            JournalEntryKind::ToolResult(result) if !result.output.valid() => {
                return Err(FrameError::CorruptFrame);
            }
            JournalEntryKind::TxBatch(batch) if !batch.valid() => {
                return Err(FrameError::InvalidBatch);
            }
            JournalEntryKind::CompactionCommitted(c) => {
                c.validate_shape().map_err(|_| FrameError::CorruptFrame)?
            }
            JournalEntryKind::StepIntended {
                step_id,
                parent_step_id,
                detached,
                effect,
                budget_lease,
                args,
                ..
            } if step_id.is_empty()
                || parent_step_id.as_ref().is_some_and(StepId::is_empty)
                || (*detached && parent_step_id.is_none())
                || !effect.valid()
                || matches!(
                    effect,
                    StepEffect::NestedToolCall { parent_step, .. }
                        if parent_step_id.as_ref() != Some(parent_step)
                )
                || matches!(
                    effect,
                    StepEffect::SubagentInvocation {
                        detached: effect_detached,
                        ..
                    } if *detached != *effect_detached
                )
                || budget_lease
                    .as_ref()
                    .is_some_and(|lease| lease.lease_id.is_empty())
                || !args.valid() =>
            {
                return Err(FrameError::CorruptFrame);
            }
            JournalEntryKind::StepAttemptStarted {
                step_id,
                attempt_no,
                ..
            } if step_id.is_empty() || *attempt_no == 0 => {
                return Err(FrameError::CorruptFrame);
            }
            JournalEntryKind::StepProgressCheckpointed { step_id, .. } if step_id.is_empty() => {
                return Err(FrameError::CorruptFrame);
            }
            JournalEntryKind::StepOutputRecorded {
                step_id, output, ..
            } if step_id.is_empty() || !output.valid() => {
                return Err(FrameError::CorruptFrame);
            }
            JournalEntryKind::StepParked {
                step_id,
                reason,
                signal_keys,
                ..
            } if step_id.is_empty()
                || !reason.valid()
                || signal_keys.iter().any(SignalKey::is_empty) =>
            {
                return Err(FrameError::CorruptFrame);
            }
            JournalEntryKind::SignalDelivered {
                target_step_id,
                key,
                delivery_id,
                payload,
            } if target_step_id.is_empty()
                || key.is_empty()
                || delivery_id.is_empty()
                || payload.as_ref().is_some_and(|p| !p.valid()) =>
            {
                return Err(FrameError::CorruptFrame);
            }
            JournalEntryKind::StepResumed { step_id, wake }
                if step_id.is_empty()
                    || match wake {
                        WakeReason::Signal { key, delivery_id } => {
                            key.is_empty() || delivery_id.is_empty()
                        }
                        WakeReason::HumanResponse { interaction_id } => interaction_id.is_empty(),
                        WakeReason::ChildSettled { child_step_id } => child_step_id.is_empty(),
                        WakeReason::TimerElapsed
                        | WakeReason::Interrupted { .. }
                        | WakeReason::QuotaRestored
                        | WakeReason::WorkflowResumed => false,
                    } =>
            {
                return Err(FrameError::CorruptFrame);
            }
            JournalEntryKind::StepCancelRequested { step_id, .. } if step_id.is_empty() => {
                return Err(FrameError::CorruptFrame);
            }
            JournalEntryKind::StepDraining {
                step_id,
                pending_outcome,
            } if step_id.is_empty() || !pending_outcome.valid() => {
                return Err(FrameError::CorruptFrame);
            }
            JournalEntryKind::StepSettled { step_id, outcome }
                if step_id.is_empty() || !outcome.valid() =>
            {
                return Err(FrameError::CorruptFrame);
            }
            JournalEntryKind::StateDocUpdated {
                doc_key,
                revision,
                payload,
            } if doc_key.is_empty() || *revision == 0 || !payload.valid() => {
                return Err(FrameError::CorruptFrame);
            }
            _ => {}
        }
        match &mut body.entry {
            JournalEntryKind::StepDraining {
                pending_outcome, ..
            } => pending_outcome.canonicalize(),
            JournalEntryKind::StepSettled { outcome, .. } => outcome.canonicalize(),
            _ => {}
        }
        let link = body.prev_seg_end_crc32c.take();
        let mut line = vec![0; HEADER];
        serde_json::to_writer(&mut line, &body).map_err(|_| FrameError::CorruptFrame)?;
        let unlinked_len = line.len() + 1;
        if link.is_some() {
            body.prev_seg_end_crc32c = link;
            line.truncate(HEADER);
            serde_json::to_writer(&mut line, &body).map_err(|_| FrameError::CorruptFrame)?;
        }
        if line.len() >= SEGMENT_LIMIT {
            return Err(FrameError::TooLarge);
        }
        let len = line.len() - HEADER;
        let crc32c = CRC32C.checksum(&line[HEADER..]);
        line[..HEADER].copy_from_slice(format!("v2 {len:08x} {crc32c:08x} ").as_bytes());
        line.push(b'\n');
        Ok(Self {
            body,
            crc32c,
            line,
            unlinked_len,
        })
    }

    pub fn encode(&self) -> &[u8] {
        &self.line
    }

    /// Decode exactly one line. Only a missing final newline permits tail recovery.
    pub fn decode(line: &[u8]) -> Result<Self, FrameError> {
        use FrameError::*;
        if line.len() > SEGMENT_LIMIT {
            return Err(TooLarge);
        }
        let complete = line.strip_suffix(b"\n");
        let bytes = complete.unwrap_or(line);
        if bytes.contains(&b'\n') {
            return Err(CorruptFrame);
        }
        for (i, &byte) in bytes.iter().take(HEADER).enumerate() {
            let valid = match i {
                0..=2 => byte == b"v2 "[i],
                11 | 20 => byte == b' ',
                _ => byte.is_ascii_hexdigit(),
            };
            if !valid {
                return Err(CorruptFrame);
            }
        }
        if bytes.len() < HEADER {
            return Err(if complete.is_some() {
                CorruptFrame
            } else {
                TornTail
            });
        }
        let hex = |field: &[u8]| {
            let digits = std::str::from_utf8(field).map_err(|_| CorruptFrame)?;
            u32::from_str_radix(digits, 16).map_err(|_| CorruptFrame)
        };
        let json = &bytes[HEADER..];
        let len = hex(&bytes[3..11])? as usize;
        if complete.is_none() && json.len() < len {
            if len >= SEGMENT_LIMIT - HEADER {
                return Err(TooLarge);
            }
            return Err(TornTail);
        }
        if len != json.len() {
            return Err(CorruptFrame);
        }
        if hex(&bytes[12..20])? != CRC32C.checksum(json) {
            return Err(ChecksumMismatch);
        }
        if complete.is_none() {
            return Err(TornTail);
        }
        let frame = Self::build(serde_json::from_slice(json).map_err(|_| CorruptFrame)?)?;
        if frame.encode() != line {
            return Err(CorruptFrame);
        }
        Ok(frame)
    }

    pub fn generation(&self) -> u64 {
        self.body.r#gen
    }

    pub fn seq(&self) -> u64 {
        self.body.seq
    }

    pub fn crc32c(&self) -> u32 {
        self.crc32c
    }

    pub fn prev_seg_end_crc32c(&self) -> Option<u32> {
        self.body.prev_seg_end_crc32c
    }

    pub fn entry(&self) -> &JournalEntryKind {
        &self.body.entry
    }

    pub fn operation(&self) -> Option<&Operation> {
        self.body.operation.as_ref()
    }

    pub fn class(&self) -> FrameClass {
        self.body.class
    }
}

/// An empty segment or interrupted first write contributes no generation.
/// A complete bad line must never make an orphan look like an empty lease.
pub fn decode_segment(generation: u64, bytes: &[u8]) -> Result<Vec<Frame>, FrameError> {
    decode_segment_until(generation, bytes, None)
}

/// Decode a segment, optionally stopping immediately once `accepted_through_seq`
/// is reached so trailing late or corrupt bytes after a sealed cut are never inspected.
pub fn decode_segment_until(
    generation: u64,
    bytes: &[u8],
    accepted_through_seq: Option<u64>,
) -> Result<Vec<Frame>, FrameError> {
    if accepted_through_seq.is_none() && bytes.len() > SEGMENT_LIMIT {
        return Err(FrameError::TooLarge);
    }
    let mut frames = Vec::new();
    let mut accepted_bytes = 0usize;
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        match Frame::decode(line) {
            Ok(frame) if frame.generation() == generation => {
                accepted_bytes = accepted_bytes
                    .checked_add(line.len())
                    .ok_or(FrameError::TooLarge)?;
                if accepted_bytes > SEGMENT_LIMIT {
                    return Err(FrameError::TooLarge);
                }
                let seq = frame.seq();
                frames.push(frame);
                if accepted_through_seq.is_some_and(|cut| seq >= cut) {
                    break;
                }
            }
            Ok(_) => return Err(FrameError::CorruptFrame),
            Err(FrameError::TornTail) => break,
            Err(error) => return Err(error),
        }
    }
    Ok(frames)
}

/// A fresh cursor starts each generation. Only the first frame after a roll links segments.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SegmentCursor {
    used: usize,
    last_crc32c: u32,
}

impl SegmentCursor {
    fn link(&self, frame: &Frame) -> Option<u32> {
        (self.used + frame.unlinked_len > SEGMENT_LIMIT).then_some(self.last_crc32c)
    }

    pub fn append(&mut self, mut frame: Frame) -> Result<Frame, FrameError> {
        if let Some(link) = self.link(&frame) {
            frame.body.prev_seg_end_crc32c = Some(link);
            frame = Frame::build(frame.body)?;
        }
        self.accept(&frame)?;
        Ok(frame)
    }

    pub(crate) fn accept(&mut self, frame: &Frame) -> Result<(), FrameError> {
        let link = self.link(frame);
        if frame.body.prev_seg_end_crc32c != link {
            return Err(FrameError::CorruptFrame);
        }
        self.used = if link.is_some() { 0 } else { self.used } + frame.line.len();
        self.last_crc32c = frame.crc32c;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use JournalEntryKind::*;

    fn binding() -> TurnBinding {
        TurnBinding {
            model: "model".into(),
            effort: "high".into(),
        }
    }

    fn open() -> JournalEntryKind {
        TurnOpened {
            prompt_id: "p1".into(),
            input: Payload::new(b"a"),
        }
    }

    fn round_trip(entry: JournalEntryKind) {
        let frame = Frame::new(1, 2, entry).unwrap();
        assert_eq!(Frame::decode(frame.encode()).unwrap(), frame);
    }

    #[test]
    fn workflow_keys_bind_the_previous_lane_call_and_request() {
        let call = |previous, seq, kind: &str, request| {
            StepEffect::workflow_host_call("wf-1".into(), previous, seq, kind.into(), request)
        };
        let first = call([1; 32], 0, "read", [2; 32]);
        let StepEffect::WorkflowHostCall { lane_key, .. } = first else {
            panic!("expected WorkflowHostCall");
        };
        assert_eq!(first, call([1; 32], 0, "read", [2; 32]));
        for other in [
            call(lane_key, 0, "read", [2; 32]),
            call([1; 32], 1, "read", [2; 32]),
            call([1; 32], 0, "write", [2; 32]),
            call([1; 32], 0, "read", [3; 32]),
        ] {
            let StepEffect::WorkflowHostCall { lane_key: key, .. } = other else {
                panic!("expected WorkflowHostCall");
            };
            assert_ne!(key, lane_key);
        }
        round_trip(StepIntended {
            step_id: StepId::from("s1"),
            turn_id: 1,
            parent_step_id: None,
            detached: false,
            effect: first,
            replay: resolve_replay_policy(false, true),
            budget_lease: Some(BudgetLease {
                lease_id: "l1".into(),
                agent_spawn_grant: 1,
            }),
            args: Payload::new(b"{}"),
        });
        for structured_error in [
            None,
            Some(serde_json::Value::Null),
            Some(serde_json::json!({"__xai_workflow_host_error": "quota exceeded"})),
        ] {
            round_trip(StepSettled {
                step_id: StepId::from("s1"),
                outcome: StepOutcome::Failed {
                    code: "host_error".into(),
                    message: "failed".into(),
                    structured_error,
                },
            });
        }
    }

    #[test]
    fn every_parked_dialog_requires_a_prompt_digest() {
        use PendingKind::*;
        for kind in [Permission, Question, PlanApproval, McpElicitation] {
            let reason = ParkReason::HumanInteraction {
                kind,
                interaction_id: "i-1".into(),
                call_id: "c-1".into(),
                hook_name: None,
                prompt_payload_blob: *blake3::hash(b"prompt").as_bytes(),
            };
            let mut value = serde_json::to_value(&reason).unwrap();
            round_trip(StepParked {
                step_id: StepId::from("s1"),
                reason,
                wake_at_ms: None,
                signal_keys: Vec::new(),
                checkpoint_blob: None,
            });
            let fields = value["HumanInteraction"].as_object_mut().unwrap();
            fields.remove("prompt_payload_blob");
            assert!(serde_json::from_value::<ParkReason>(value.clone()).is_err());
            for invalid in [serde_json::Value::Null, serde_json::json!([0, 1])] {
                value["HumanInteraction"]["prompt_payload_blob"] = invalid;
                assert!(serde_json::from_value::<ParkReason>(value.clone()).is_err());
            }
        }
    }

    #[test]
    fn only_signals_and_cancel_requests_may_bypass_in_band_ordering() {
        for event in [
            SignalDelivered {
                target_step_id: StepId::from("s1"),
                key: SignalKey::from("k1"),
                delivery_id: "d1".into(),
                payload: None,
            },
            StepCancelRequested {
                step_id: StepId::from("s1"),
                reason: "user".into(),
            },
        ] {
            let frame = Frame::with_class(1, 2, FrameClass::OutOfBand, event).unwrap();
            assert_eq!(Frame::decode(frame.encode()).unwrap(), frame);
        }
        for driver in [
            StepIntended {
                step_id: StepId::from("s1"),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::HostTool {
                    call_id: "c1".into(),
                    tool_name: "read".into(),
                },
                replay: ReplayPolicy::Never,
                budget_lease: None,
                args: Payload::new(b"{}"),
            },
            StepAttemptStarted {
                step_id: StepId::from("s1"),
                attempt_id: AttemptId(1),
                attempt_no: 1,
            },
            StepProgressCheckpointed {
                step_id: StepId::from("s1"),
                attempt_id: AttemptId(1),
                checkpoint_blob: [1; 32],
            },
            StepOutputRecorded {
                step_id: StepId::from("s1"),
                ordinal: 0,
                output: Payload::new(b"out"),
            },
            StepParked {
                step_id: StepId::from("s1"),
                reason: ParkReason::Timer,
                wake_at_ms: Some(1000),
                signal_keys: Vec::new(),
                checkpoint_blob: None,
            },
            StepResumed {
                step_id: StepId::from("s1"),
                wake: WakeReason::TimerElapsed,
            },
            StepDraining {
                step_id: StepId::from("s1"),
                pending_outcome: StepOutcome::Cancelled,
            },
            StepSettled {
                step_id: StepId::from("s1"),
                outcome: StepOutcome::Succeeded { result: None },
            },
            StateDocUpdated {
                doc_key: "plan".into(),
                revision: 1,
                payload: Payload::new(b"{}"),
            },
        ] {
            let mut body = Frame::new(1, 2, driver.clone()).unwrap().body;
            body.class = FrameClass::OutOfBand;
            assert_eq!(
                Frame::with_class(1, 2, body.class, driver),
                Err(FrameError::CorruptFrame)
            );
            let json = serde_json::to_string(&body).unwrap();
            let line = format!(
                "v2 {:08x} {:08x} {json}\n",
                json.len(),
                CRC32C.checksum(json.as_bytes())
            );
            assert_eq!(
                Frame::decode(line.as_bytes()),
                Err(FrameError::CorruptFrame)
            );
        }
    }

    #[test]
    fn header_covers_exact_json_bytes_with_castagnoli_crc() {
        assert_eq!(CRC32C.checksum(b"123456789"), 0xe306_9283);
        let frame = Frame::new(9, 11, open()).unwrap();
        let json = r#"{"gen":9,"seq":11,"class":"InBand","entry":{"kind":"TurnOpened","data":{"prompt_id":"p1","input":{"Inline":[97]}}}}"#;
        let expected = format!(
            "v2 {:08x} {:08x} {json}\n",
            json.len(),
            CRC32C.checksum(json.as_bytes())
        );
        assert_eq!(frame.encode(), expected.as_bytes());
        for end in 0..expected.len() {
            assert_eq!(
                Frame::decode(&expected.as_bytes()[..end]),
                Err(FrameError::TornTail)
            );
        }
        for idx in [0, 3, 11, HEADER] {
            let mut line = frame.encode().to_vec();
            line[idx] ^= 1;
            let error = if idx == HEADER {
                FrameError::ChecksumMismatch
            } else {
                FrameError::CorruptFrame
            };
            assert_eq!(Frame::decode(&line), Err(error));
        }
        assert_eq!(
            Frame::decode(&expected.repeat(2).into_bytes()),
            Err(FrameError::CorruptFrame)
        );
    }

    #[test]
    fn spill_is_strict_for_text_and_binary_and_rejects_wrong_storage() {
        for byte in [b'a', 0xff] {
            let small = vec![byte; INLINE_LIMIT];
            let large = vec![byte; INLINE_LIMIT + 1];
            assert_eq!(Payload::new(&small), Payload::Inline(small.clone()));
            assert_eq!(Payload::new(&large), Payload::Cas(CasBlobRef::new(&large)));
            for bad in [
                Payload::Inline(large),
                Payload::Cas(CasBlobRef::new(&small)),
            ] {
                let batch = super::TxBatch::new(1, 0, binding(), vec![bad]);
                assert_eq!(
                    Frame::new(1, 2, TxBatch(batch)),
                    Err(FrameError::InvalidBatch)
                );
            }
        }
    }

    #[test]
    fn durable_facts_share_one_in_band_frame_without_inventing_a_turn() {
        use crate::chain::{ChainError, fold};

        let operation = |id: &str, kinds: &[FactKind]| Operation::V1 {
            operation_id: id.into(),
            facts: kinds
                .iter()
                .map(|&kind| OperationFact {
                    kind,
                    payload: Payload::new(b"data"),
                })
                .collect(),
        };
        let lease = Frame::new(
            1,
            1,
            LeaseAcquired(super::LeaseAcquired {
                writer_uuid: [1; 16],
                prev_cut: None,
            }),
        )
        .unwrap();
        let imported = Frame::with_operation(
            1,
            2,
            Standalone,
            operation("import", &[FactKind::Import, FactKind::Metadata]),
        )
        .unwrap();
        let prompt =
            Frame::with_operation(1, 3, open(), operation("prompt", &[FactKind::Update])).unwrap();
        let turn = Frame::with_operation(
            1,
            4,
            TxBatch(super::TxBatch::new(1, 0, binding(), vec![])),
            operation("turn", &[FactKind::Usage, FactKind::Edit, FactKind::Update]),
        )
        .unwrap();
        let receipt = Frame::with_operation(
            1,
            5,
            Standalone,
            operation("child", &[FactKind::ChildContract, FactKind::Receipt]),
        )
        .unwrap();
        let mut disk = vec![lease, imported, prompt, turn, receipt];
        for frame in &disk {
            assert_eq!(Frame::decode(frame.encode()).unwrap(), *frame);
            assert_eq!(frame.class(), FrameClass::InBand);
        }
        let journal = fold(&disk).unwrap();
        assert_eq!(journal.head, 1);
        assert_eq!(journal.operations["turn"].seq(), 4);
        assert_eq!(journal.operations["child"].seq(), 5);
        disk.push(
            Frame::with_operation(1, 6, Standalone, operation("child", &[FactKind::Receipt]))
                .unwrap(),
        );
        assert_eq!(fold(&disk), Err(ChainError::DuplicateOperation));
        assert_eq!(Frame::new(1, 2, Standalone), Err(FrameError::CorruptFrame));
        assert!(Frame::with_operation(1, 2, Standalone, operation("empty", &[])).is_err());
        assert!(
            Frame::with_operation(1, 2, Standalone, operation("", &[FactKind::Usage])).is_err()
        );
        let mut body = disk[4].body.clone();
        body.class = FrameClass::OutOfBand;
        body.entry = SignalDelivered {
            target_step_id: StepId::from("s1"),
            key: SignalKey::from("k1"),
            delivery_id: "d1".into(),
            payload: None,
        };
        assert_eq!(Frame::build(body), Err(FrameError::CorruptFrame));
    }

    #[test]
    fn a_batch_requires_its_own_binding_and_unique_call_ordinals() {
        let mut batch = super::TxBatch::new(1, 0, binding(), vec![]);
        batch.binding.model.clear();
        assert_eq!(
            Frame::new(1, 2, TxBatch(batch.clone())),
            Err(FrameError::InvalidBatch)
        );
        batch.binding = binding();
        let call = ToolCall {
            ordinal: 2,
            input: Payload::new(b"input"),
        };
        batch.calls = vec![call.clone(), call];
        assert_eq!(
            Frame::new(1, 2, TxBatch(batch)),
            Err(FrameError::InvalidBatch)
        );
    }

    #[test]
    fn valid_checksum_cannot_hide_a_partial_or_reordered_batch() {
        let batch = super::TxBatch::new(1, 0, binding(), vec![]);
        let frame = Frame::new(1, 2, TxBatch(batch)).unwrap();
        let json = std::str::from_utf8(&frame.encode()[HEADER..frame.encode().len() - 1]).unwrap();
        for bad in [r#""TurnCommitted""#, r#""TurnClosed","TurnCommitted""#] {
            let changed = json.replace(r#""TurnCommitted","TurnClosed""#, bad);
            let line = format!(
                "v2 {:08x} {:08x} {changed}\n",
                changed.len(),
                CRC32C.checksum(changed.as_bytes())
            );
            assert!(Frame::decode(line.as_bytes()).is_err());
        }
    }

    #[test]
    fn segment_roll_uses_the_previous_crc_only_after_the_last_byte() {
        let size = Frame::new(1, 2, open()).unwrap().encode().len();
        let mut cursor = SegmentCursor {
            used: SEGMENT_LIMIT - size,
            last_crc32c: 17,
        };
        let last = cursor.append(Frame::new(1, 2, open()).unwrap()).unwrap();
        assert_eq!(last.prev_seg_end_crc32c(), None);
        let full = cursor;
        let next = cursor
            .append(Frame::new(1, 3, LeaseReleased).unwrap())
            .unwrap();
        assert_eq!(next.prev_seg_end_crc32c(), Some(last.crc32c()));
        assert_eq!(cursor.used, next.encode().len());
        let mut reader = full;
        let unlinked = Frame::new(1, 3, LeaseReleased).unwrap();
        assert!(reader.accept(&unlinked).is_err());
        let mut damaged = next.body.clone();
        damaged.prev_seg_end_crc32c = Some(last.crc32c() ^ 1);
        assert!(reader.accept(&Frame::build(damaged).unwrap()).is_err());
        reader
            .accept(&Frame::decode(next.encode()).unwrap())
            .unwrap();
        assert_eq!(cursor, reader);
    }

    #[test]
    fn structured_error_canonicalizes_nested_json_keys_deterministically() {
        // Construct an object with keys inserted in non-alphabetical order (z before a),
        // including nested objects inside arrays, so preserve_order and default builds agree (F32).
        let mut inner = serde_json::Map::new();
        inner.insert("z_nested".into(), serde_json::json!(2));
        inner.insert("a_nested".into(), serde_json::json!(1));
        let mut outer = serde_json::Map::new();
        outer.insert("z_top".into(), serde_json::Value::Array(vec![serde_json::Value::Object(inner)]));
        outer.insert("a_top".into(), serde_json::json!("ok"));

        let frame = Frame::new(
            1,
            2,
            StepSettled {
                step_id: StepId::from("s-err"),
                outcome: StepOutcome::Failed {
                    code: "E_TEST".into(),
                    message: "boom".into(),
                    structured_error: Some(serde_json::Value::Object(outer)),
                },
            },
        )
        .unwrap();
        let encoded = std::str::from_utf8(frame.encode()).unwrap();
        let pos_a_top = encoded.find("\"a_top\"").unwrap();
        let pos_z_top = encoded.find("\"z_top\"").unwrap();
        assert!(pos_a_top < pos_z_top, "expected sorted top keys: {encoded}");
        let pos_a_nested = encoded.find("\"a_nested\"").unwrap();
        let pos_z_nested = encoded.find("\"z_nested\"").unwrap();
        assert!(
            pos_a_nested < pos_z_nested,
            "expected sorted nested keys: {encoded}"
        );
        assert_eq!(Frame::decode(frame.encode()).unwrap(), frame);
    }

    #[test]
    fn step_intended_rejects_conflicting_parent_and_detachment_fields() {
        // R05: NestedToolCall.parent_step must match envelope parent_step_id.
        let nested_missing_parent = Frame::new(
            1,
            2,
            StepIntended {
                step_id: StepId::from("c1"),
                turn_id: 1,
                parent_step_id: None,
                detached: false,
                effect: StepEffect::NestedToolCall {
                    parent_step: StepId::from("p1"),
                    key: "k".into(),
                    tool_name: "read".into(),
                },
                replay: ReplayPolicy::Never,
                budget_lease: None,
                args: Payload::new(b"{}"),
            },
        );
        assert_eq!(nested_missing_parent, Err(FrameError::CorruptFrame));

        let nested_wrong_parent = Frame::new(
            1,
            2,
            StepIntended {
                step_id: StepId::from("c1"),
                turn_id: 1,
                parent_step_id: Some(StepId::from("q")),
                detached: false,
                effect: StepEffect::NestedToolCall {
                    parent_step: StepId::from("p1"),
                    key: "k".into(),
                    tool_name: "read".into(),
                },
                replay: ReplayPolicy::Never,
                budget_lease: None,
                args: Payload::new(b"{}"),
            },
        );
        assert_eq!(nested_wrong_parent, Err(FrameError::CorruptFrame));

        // R05: SubagentInvocation.detached must match envelope detached.
        let subagent_mismatch = Frame::new(
            1,
            2,
            StepIntended {
                step_id: StepId::from("c2"),
                turn_id: 1,
                parent_step_id: Some(StepId::from("p1")),
                detached: true,
                effect: StepEffect::SubagentInvocation {
                    child_session_id: "child-1".into(),
                    detached: false,
                },
                replay: ReplayPolicy::Never,
                budget_lease: None,
                args: Payload::new(b"{}"),
            },
        );
        assert_eq!(subagent_mismatch, Err(FrameError::CorruptFrame));
    }

    #[test]
    fn decode_segment_until_stops_at_sealed_cut_and_ignores_corrupt_late_frames() {
        // F06 / P1-6: Corrupt line after accepted_through_seq is ignored; corrupt line before cut fails.
        let f1 = Frame::new(1, 1, open()).unwrap();
        let f2 = Frame::new(1, 2, open()).unwrap();
        let mut corrupt = Frame::new(1, 3, open()).unwrap().encode().to_vec();
        // Flip a byte in the JSON payload of f3 so CRC fails while keeping newline intact.
        let flip = corrupt.len() - 4;
        corrupt[flip] ^= 0x01;

        let mut seg = Vec::new();
        seg.extend_from_slice(f1.encode());
        seg.extend_from_slice(f2.encode());
        seg.extend_from_slice(&corrupt);

        // Unbounded decode_segment rejects the bad-CRC tail.
        assert_eq!(decode_segment(1, &seg), Err(FrameError::ChecksumMismatch));
        // Bounded decode_segment_until(Some(2)) stops right at seq=2 and recovers cleanly.
        assert_eq!(
            decode_segment_until(1, &seg, Some(2)).unwrap(),
            vec![f1.clone(), f2.clone()]
        );
        // If corruption is within the cut (cut=3), it is still rejected.
        assert_eq!(
            decode_segment_until(1, &seg, Some(3)),
            Err(FrameError::ChecksumMismatch)
        );
    }
}
