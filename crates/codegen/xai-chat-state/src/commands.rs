//! Commands sent to the ChatStateActor.

use std::collections::{BTreeSet, HashMap};

use tokio::sync::oneshot;
use xai_grok_sampling_types::{
    ConversationItem, ConversationRequest, DanglingToolCallReason, SamplingConfig, TokenUsage,
    ToolSpec, TraceContext, conversation::projection::TargetRoute,
};

use crate::types::{
    AutoCompactTrigger, ChatStateSnapshot, ConversationCounts, Credentials, NotificationMeta,
    TurnCapture,
};

#[derive(Debug, Clone, Default)]
pub struct ModelMetadata {
    pub resolved_model_id: Option<String>,
    pub model_fingerprint: Option<String>,
}

/// Refusal reply for [`ChatStateCommand::RepairHistory`]: a turn was in
/// flight, and in-flight tool calls must not be treated as dangling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepairHistoryBlocked;

impl std::fmt::Display for RepairHistoryBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot repair history while a turn is in flight; stop the turn first"
        )
    }
}

impl std::error::Error for RepairHistoryBlocked {}

/// Result of a strict persistence-acknowledged working-directory switch append.
#[derive(Debug, Clone)]
pub enum StrictAppendAck {
    Appended,
    AlreadyPresent(ConversationItem),
}

#[derive(Debug)]
pub enum StrictAppendError {
    NotCommitted(std::io::Error),
    Committed {
        acknowledgement: StrictAppendAck,
        source: std::io::Error,
    },
    Indeterminate(std::io::Error),
}

/// The conversation read a compaction image is built from: how many items it held and a digest of
/// them (kp-compact-summary). The replace takes whatever memory holds after `len` items as the
/// window to carry, which is only the window while memory still starts with the digested items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionSnapshot {
    pub len: usize,
    /// `None` when the items could not be digested; such a snapshot never matches.
    digest: Option<String>,
}

impl CompactionSnapshot {
    /// The snapshot of `items`, the whole conversation as it was read.
    pub fn of(items: &[ConversationItem]) -> Self {
        Self {
            len: items.len(),
            digest: crate::persistence::native::history_boundary(items)
                .ok()
                .map(|boundary| boundary.digest),
        }
    }

    /// Whether `conversation` still starts with exactly the snapshot's items.
    pub fn is_prefix_of(&self, conversation: &[ConversationItem]) -> bool {
        let Some(prefix) = conversation.get(..self.len) else {
            return false;
        };
        let Some(digest) = &self.digest else {
            return false;
        };
        crate::persistence::native::history_boundary(prefix)
            .ok()
            .is_some_and(|boundary| &boundary.digest == digest)
    }
}

/// Which branch in `settle_native_rewrite` refused to commit a compaction rewrite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeRewriteRefusalBranch {
    NoIntent,
    MemoryChanged,
    BeforeEncodeFailed,
    ReloadPending,
    DiskReadFailed,
    PendingProjectionReconciled,
    DiskAuthorityMismatch,
    LegacyAnchorMismatch,
    CompoundRefused,
    RewriteBuildFailed,
    CommitRefused,
    OutcomeUnknown,
    ActorClosed,
}

impl NativeRewriteRefusalBranch {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoIntent => "no_intent",
            Self::MemoryChanged => "memory_changed",
            Self::BeforeEncodeFailed => "before_encode_failed",
            Self::ReloadPending => "reload_pending",
            Self::DiskReadFailed => "disk_read_failed",
            Self::PendingProjectionReconciled => "pending_projection_reconciled",
            Self::DiskAuthorityMismatch => "disk_authority_mismatch",
            Self::LegacyAnchorMismatch => "legacy_anchor_mismatch",
            Self::CompoundRefused => "compound_refused",
            Self::RewriteBuildFailed => "rewrite_build_failed",
            Self::CommitRefused => "commit_refused",
            Self::OutcomeUnknown => "outcome_unknown",
            Self::ActorClosed => "actor_closed",
        }
    }
}

/// Structured reason why a compaction install returned [`CompactionInstall::NotAcked`].
/// Contains only non-sensitive metadata (no session content, file paths, or secrets).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeRewriteRefusal {
    pub branch: NativeRewriteRefusalBranch,
    pub unavailable: Option<
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    >,
    pub last_timeout_site: Option<&'static str>,
    pub memory_generation: Option<u64>,
    pub disk_generation: Option<u64>,
    pub compound_route: bool,
}

impl NativeRewriteRefusal {
    pub const fn actor_closed() -> Self {
        Self {
            branch: NativeRewriteRefusalBranch::ActorClosed,
            unavailable: None,
            last_timeout_site: None,
            memory_generation: None,
            disk_generation: None,
            compound_route: false,
        }
    }
}

/// What a compaction replace did (kp-compact-retry).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionInstall {
    /// Memory took the image.
    Installed,
    /// Memory no longer starts with the snapshot's items, so the window cannot be told from the
    /// summarised prefix; memory is unchanged. A fresh read and summary can succeed.
    PrefixChanged,
    /// The storage did not acknowledge the image (or the actor is gone); memory is unchanged.
    NotAcked(NativeRewriteRefusal),
}

/// Commands sent to the ChatStateActor via mpsc channel.
pub enum ChatStateCommand {
    ProjectNativeSwitchHistory {
        candidates: crate::NativeToolCandidates, target_model: String, target_pin: Option<String>, route: TargetRoute,
        reply: oneshot::Sender<Result<Option<crate::persistence::native::NativeProjectionCompletion>, xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>>,
    },

    ReadNativeLoadedAuthority { reply: oneshot::Sender<xai_grok_sampling_types::conversation::native_search_history::NativeLoadedAuthority> },
    ReconcileNativeHistoryProjection { reply: oneshot::Sender<Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>> },
    /// Test observation: whether a staged projection is still pending. Production turns do not
    /// send this.
    NativeProjectionPending { reply: oneshot::Sender<bool> },
    /// Conversation items belonging to any live pending Discovery group (and any waiting client
    /// tool call / tool result tail for those exchanges), in conversation order, so compaction
    /// never drops pending groups (kp-disc, formal hybrid). Only items before index `before`:
    /// the compaction's history read length. Items at or after it are the replace's window and
    /// are carried from there in order (kp-compact-summary), so the retention must not add them
    /// a second time.
    LivePendingDiscoveryItems { before: usize, reply: oneshot::Sender<Vec<ConversationItem>> },
    RegisterNativeHistoryOwner {
        key: xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRegistrationKey,
        lineage: String,
        request: String,
        target: xai_grok_sampling_types::conversation::native_search_history::NativeReplayDomain,
        owner_class: xai_grok_sampling_types::conversation::native_search_history::NativeProjectionOwner,
        run_active: std::sync::Arc<std::sync::atomic::AtomicBool>,
        reply: oneshot::Sender<Result<crate::NativeHistoryOwnerGuard, xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>>,
    },
    CommitNativeHistoryProjection {
        preparation: xai_grok_sampling_types::conversation::native_search_history::NativeBoundPreparation,
        request: Box<ConversationRequest>,
        route: xai_grok_sampling_types::conversation::projection::TargetRoute,
        reply: oneshot::Sender<Result<crate::persistence::native::NativeProjectionCompletion, xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>>,
    },

    PatchApiKey {
        expected: Box<crate::RequestTransportBinding>,
        api_key: Option<String>,
        reply: oneshot::Sender<bool>,
    },
    PatchSamplingFields {
        expected: Box<crate::RequestTransportBinding>,
        fields: crate::SamplingFieldPatch,
        reply: oneshot::Sender<bool>,
    },
    ReplaceExpectedTransportBinding {
        expected: Box<crate::RequestTransportBinding>,
        binding: Box<crate::RequestTransportBinding>,
        reply: oneshot::Sender<bool>,
    },
    InstallTransportBinding {
        binding: Box<crate::RequestTransportBinding>,
        reply: oneshot::Sender<()>,
    },
    CaptureTransportBinding {
        reply: oneshot::Sender<crate::RequestTransportBinding>,
    },
    // ═══ Mutations (fire-and-forget) ═══
    /// Push a user message into the conversation.
    PushUserMessage { item: ConversationItem },

    /// Push an ordered batch of user messages into the conversation.
    PushUserMessagesBatch { items: Vec<ConversationItem> },

    /// Push an ordered batch and acknowledge once every message is processed.
    PushUserMessagesBatchAndAck {
        items: Vec<ConversationItem>,
        reply: oneshot::Sender<()>,
    },

    /// Push a user message and acknowledge once the chat-state actor has
    /// accepted and processed it.
    PushUserMessageAndAck {
        item: ConversationItem,
        reply: oneshot::Sender<()>,
    },

    /// Append one working-directory switch without repair or pruning, then
    /// acknowledge only after persistence processes the generation-aware append.
    AppendWorkingDirectorySwitchAndAck {
        content: String,
        cwd_generation: std::num::NonZeroU64,
        reply: oneshot::Sender<Result<StrictAppendAck, StrictAppendError>>,
    },

    /// Push a user message with an explicit dangling-repair reason.
    PushUserMessageWithRepairReason {
        item: ConversationItem,
        reason: DanglingToolCallReason,
    },

    /// Record the assistant's response (text + tool calls).
    PushAssistantResponse { item: ConversationItem },

    /// Record a tool result.
    PushToolResult { item: ConversationItem },

    /// Persist model output already included in the provider's usage total.
    PushModelOutput { item: ConversationItem },

    /// Persist model output whose provider response omitted usage.
    PushUnreportedModelOutput { item: ConversationItem },

    /// Record accumulated token usage from a streaming response.
    RecordTokenUsage { total_tokens: u64 },

    /// Stash the per-turn `TokenUsage` from the most recent model response.
    /// Overwrites any previously stashed value.
    RecordLastTurnUsage { usage: TokenUsage },

    RecordModelCallUsage {
        model_id: Option<String>,
        usage: TokenUsage,
        api_duration_ms: Option<u64>,
        cost_usd_ticks: Option<i64>,
    },

    /// Subagent usage into session (and prompt when attributable). Replies when applied.
    RecordSubagentUsage {
        by_model: Vec<(String, crate::usage::UsageTotals)>,
        attribute_to_prompt: bool,
        /// Nested subagent bill may under-count.
        incomplete: bool,
        reply: oneshot::Sender<()>,
    },

    /// Mark open prompt and/or session ledgers incomplete.
    MarkUsageIncomplete {
        prompt: bool,
        session: bool,
        reply: oneshot::Sender<()>,
    },

    /// Increment prompt_index (called at start of each user turn).
    IncrementPromptIndex,

    /// Update the sampling config (e.g., model switch).
    ///
    /// This is the message that moves a live session's row: the config carries the new row's
    /// `supports_search_tool` flag with it (`SamplingConfig::supports_search_tool`), so the
    /// hosted-`tool_search` admission refreshes atomically with the row it describes — switch,
    /// effort re-route and model override all arrive here, and boot/resume get the same flag
    /// from `ChatState::new` (`actor/state.rs:221`) holding the config the actor is spawned
    /// with. There is no second publication to send (bead apex-waj.35, ruling
    /// `map/RULINGS-o1o5.md` §"O3, run 5").
    UpdateSamplingConfig { config: Box<SamplingConfig> },

    /// Track that the agent edited a file path.
    RecordAgentEditedPath { path: String },

    /// Record stream timing metadata.
    RecordStreamStart { timestamp_ms: i64 },

    /// Record turn timing metadata.
    RecordTurnStart { timestamp_ms: i64 },

    /// Replace conversation history.
    ReplaceConversation {
        items: Vec<ConversationItem>,
        is_compaction: bool,
    },

    /// Replace conversation history outside compaction through the guarded settle (formal's N1):
    /// a native compound or the guarded plain replace; memory takes it on the ack.
    ReplaceConversationGuarded { items: Vec<ConversationItem> },

    /// `ReplaceConversationGuarded` that replies once the rewrite settled: `true` only when
    /// memory took `items` (a wake's deferred spawn install, formal SpawnWake v2 option 3).
    ReplaceConversationGuardedAcked {
        items: Vec<ConversationItem>,
        reply: oneshot::Sender<bool>,
    },

    /// Replace history for compaction and reply once the rewrite settled: `true` only when
    /// memory took the compacted history (kp-bud: an acked compaction).
    ///
    /// `snapshot` describes the conversation read the image was built from (the history read the
    /// summary comes from, kp-compact-summary). Whatever landed after that read is inside the
    /// replace's base, so the actor carries it into the image, in order (kp-compact-race,
    /// kp-compact-window): a tool result only when its call is present, either in the image or
    /// carried earlier in the window. A conversation whose first `snapshot.len` items are not the
    /// items the snapshot digested (shorter, or rewritten or repaired in place) means the window
    /// cannot be told from the summarised prefix: the reply is `false` and memory is unchanged.
    ReplaceConversationForCompactionAcked {
        items: Vec<ConversationItem>,
        snapshot: CompactionSnapshot,
        reply: oneshot::Sender<CompactionInstall>,
    },

    /// Out-of-band history repair; `dry_run` only reports.
    /// `turn_active` is re-checked inside the handler: a caller-side check races turn start.
    /// At processing time the command is refused or runs on pre-turn state.
    RepairHistory {
        dry_run: bool,
        turn_active: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        reply: oneshot::Sender<
            Result<crate::compaction_utils::HistoryRepairReport, RepairHistoryBlocked>,
        >,
    },

    /// Persist a URL-scoped strip. In-actor so it serializes with turn pushes.
    /// Replies with [`crate::StripOutcome`] after the disk ack: `Applied` means backup and rewrite both landed.
    StripConversationImages {
        urls: Vec<std::sync::Arc<str>>,
        reply: tokio::sync::oneshot::Sender<crate::StripOutcome>,
    },

    /// Persist the model-bound history strip (XSWITCH-1, apex-ayl.58): drop every
    /// `Reasoning` + `BackendToolCall` item. In-actor so it serializes with turn pushes.
    /// Replies with [`crate::StripOutcome`] after the disk ack: `Applied` means backup and rewrite both landed.
    StripModelBoundHistory {
        reply: tokio::sync::oneshot::Sender<crate::StripOutcome>,
    },

    /// Persist the switch-time projection (XW-PROJECT-1, apex-ayl.71): the actor
    /// re-projects its live stored conversation for `target_model` and replaces
    /// it through the backup-gated, disk-acked seam (in-actor so it serializes
    /// with turn pushes). Replies with [`crate::StripOutcome`] after the disk ack:
    /// `Applied` means backup and rewrite both landed (`stripped` = changed-item
    /// count); `NoMatch` means the projection changed nothing.
    ///
    /// `target_pin` (XW-ENC-AFFINITY-1, apex-mf6): the target row's
    /// `x-litellm-tags` pin (`None` = untagged) — feeds the switch-time gate
    /// on the AZ->AZ row (the ciphertext is retained in the store only when
    /// the mint tag is compatible with the target pin).
    ///
    /// `route` (apex-waj.35): the target row's route tuple — its API backend, its
    /// boundary regime, and its search admission. The actor projects off
    /// `route.boundary()` and does NOT re-derive a boundary from `target_model`: the
    /// slug cannot answer this (SPEC-W2 §3.1 — `model_boundary_class` and
    /// `infer_api_backend` disagree about the same Anthropic slug), and the whole point of
    /// the tuple is that backend and boundary reach the projector from one row. The caller
    /// builds it at the shell's switch site via `TargetRoute::new`.
    ProjectSwitchHistory {
        target_model: String,
        target_pin: Option<String>,
        route: TargetRoute,
        reply: tokio::sync::oneshot::Sender<crate::StripOutcome>,
    },

    /// Rewrite the stored history from the in-memory conversation and reply after
    /// the disk ack (h1 B1, apex ruling 15 addendum 13). The shell sends this only
    /// after a `ProjectSwitchHistory` came back `WriteFailed`: memory is already
    /// projected, so a retried projection is `NoMatch` and writes nothing.
    /// `Applied { stripped: 0 }` once the write lands, `WriteFailed { stripped: 0 }`
    /// otherwise.
    RewriteHistoryAcked {
        reply: tokio::sync::oneshot::Sender<crate::StripOutcome>,
    },

    /// Atomically align the leading `System` message with `prompt`, persisting inside the actor.
    /// Serializes with turn pushes so a mid-turn reconnect cannot lose updates the way RMW would.
    /// A changed head re-bases `total_tokens`; acceptable because it invalidates the KV prefix anyway.
    ReplaceSystemHead {
        prompt: String,
        reply: oneshot::Sender<bool>,
    },

    /// `ReplaceSystemHead` through the guarded settle (formal's N1); replies after the settle
    /// whether the head changed.
    ReplaceSystemHeadGuarded {
        prompt: String,
        reply: oneshot::Sender<bool>,
    },

    /// Cache prompt text for rewind preview.
    CachePromptText { text: String },

    /// Record compaction boundary for rewind.
    RecordCompactionAt { prompt_index: usize },

    /// Flush pending persistence writes to disk (end of turn).
    Flush,

    /// Update opaque credential secrets held by the actor.
    UpdateCredentials { credentials: Credentials },

    /// Restore from a snapshot.
    RestoreSnapshot(Box<ChatStateSnapshot>),

    /// Start capturing turn messages. Clears any previous buffer.
    BeginTurnCapture,

    /// Append synthetic `task` pairs for a harness-spawned subagent to the in-progress trace phase.
    /// Accumulated independently of the live `conversation` and of `turn_capture`.
    AppendHarnessTraceItems { items: Vec<ConversationItem> },

    /// Seal the harness items accumulated since the last flush into one
    /// standalone trace turn. Issued once per harness phase (after the planner,
    /// after each verifier panel). No-op when nothing was recorded.
    FlushHarnessTraceTurn,

    /// Repair dangling tool calls after a harness-initiated halt. `answers` are
    /// written only for ids still dangling; the rest are dropped.
    RepairDanglingAfterHarnessHalt {
        class: &'static str,
        answers: HashMap<String, String>,
    },

    /// Drop a trailing continue reminder whose continuation will never
    /// sample (the turn is completing truncated after a failed
    /// continuation), so the dead cue does not persist into later turns.
    PopStrandedContinueReminder,

    /// Release open C10 client-discovery answer window entries owned by an exiting or
    /// aborted turn (F1 scoped release). Closes ONLY the specified `call_ids` that are
    /// still open in `answer_window`, runs the scoped C11 pass for those ids, and flushes
    /// deferred user pushes only once `answer_window` becomes empty.
    ReleaseAnswerWindow { call_ids: Vec<String> },

    /// Build a ConversationRequest ready to send to the API.
    /// Clones, prunes old tool results, repairs dangling calls, injects the memory reminder.
    BuildConversationRequest {
        tool_definitions: Vec<ToolSpec>,
        memory_reminder: Option<String>,
        persist_memory_reminder: bool,
        trace: Option<Box<dyn TraceContext>>,
        conv_id: String,
        req_id: String,
        reply: oneshot::Sender<ConversationRequest>,
    },

    /// Build a request and capture its transport from one actor state.
    BuildConversationRequestWithBinding {
        tool_candidates: crate::NativeToolCandidates,
        memory_reminder: Option<String>,
        persist_memory_reminder: bool,
        trace: Option<Box<dyn TraceContext>>,
        conv_id: String,
        req_id: String,
        reply: oneshot::Sender<(ConversationRequest, crate::RequestTransportBinding)>,
    },

    /// Get a clone of the full conversation.
    GetConversation {
        reply: oneshot::Sender<Vec<ConversationItem>>,
    },

    /// Return `Some(conversation)` only when bootstrap reconciled and rolled back an
    /// uncommitted rejected primary slice, and `None` otherwise so resumed spawn bring-up
    /// does not persist load-time-only in-memory repairs from `ChatState::new`.
    GetBootstrapReconciledConversation {
        reply: oneshot::Sender<Option<Vec<ConversationItem>>>,
    },

    /// Get current prompt index.
    GetPromptIndex { reply: oneshot::Sender<usize> },

    /// Get the prompt index at which the last compaction occurred.
    /// `Some` means the context currently holds a compaction summary.
    GetLastCompactionPromptIndex {
        reply: oneshot::Sender<Option<usize>>,
    },

    /// Get total accumulated tokens.
    GetTotalTokens { reply: oneshot::Sender<u64> },

    /// Retrieve the most recent stashed per-turn `TokenUsage`. Returns
    /// `None` until at least one `RecordLastTurnUsage` has been processed.
    GetLastTurnUsage {
        reply: oneshot::Sender<Option<TokenUsage>>,
    },

    GetPromptUsage {
        reply: oneshot::Sender<Option<crate::usage::UsageLedger>>,
    },

    GetSessionUsage {
        reply: oneshot::Sender<crate::usage::UsageLedger>,
    },

    /// `total_tokens` + bytes/4 delta from tool results since last model response.
    GetEstimatedTotalTokens { reply: oneshot::Sender<u64> },

    /// Bytes/4 estimate of all non-system conversation items.
    GetEstimatedMessagesTokens { reply: oneshot::Sender<u64> },

    /// Get sampling config.
    GetSamplingConfig {
        reply: oneshot::Sender<SamplingConfig>,
    },

    /// Soft-trim / hard-clear old tool results the same way a turn request does.
    ApplyTurnRequestPruning {
        items: Vec<ConversationItem>,
        reply: oneshot::Sender<Vec<ConversationItem>>,
    },

    /// Get the set of agent-edited file paths.
    GetAgentEditedPaths {
        reply: oneshot::Sender<BTreeSet<String>>,
    },

    /// Get notification meta (timing info).
    GetNotificationMeta {
        reply: oneshot::Sender<NotificationMeta>,
    },

    /// Snapshot state for forking or rewind.
    Snapshot {
        reply: oneshot::Sender<ChatStateSnapshot>,
    },
    BeginNativeCaptureWithIdentity {
        lineage: String,
        request: String,
        turn: u64,
        inputs: Option<
            std::sync::Arc<
                xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
            >,
        >,
        publication: crate::persistence::native::NativePrimaryPublication,
        reply: oneshot::Sender<
            Result<
                crate::persistence::native::NativeCaptureReply,
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    },
    BeginNativeCapture {
        lineage: String,
        request: String,
        turn: u64,
        reply: oneshot::Sender<
            Result<
                crate::persistence::native::NativeCaptureReply,
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    },
    AdmitQualificationReceipt {
        request: String,
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        receipt: String,
        reply: oneshot::Sender<
            Result<
                (),
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    },
    AdmitProducingOrigin {
        request: String,
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        origin: serde_json::Value,
        reply: oneshot::Sender<
            Result<
                (),
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    },
    AppendNativeEvidence {
        request: String,
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        event: xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent,
        reply: oneshot::Sender<
            Result<
                crate::persistence::native::NativeAppendAck,
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    },
    ResolveNativePrimary {
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        decision: crate::persistence::native::NativePrimaryDecision,
        reply: oneshot::Sender<
            Result<
                crate::persistence::native::NativeAppendAck,
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    },
    NativePrimaryCaptureStatus {
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        expects_primary: bool,
        reply: oneshot::Sender<
            Result<
                (),
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    },
    SettleNativePrimaryCommit {
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        expects_primary: bool,
        reply: oneshot::Sender<
            Result<
                crate::persistence::native::NativePrimaryCommitSettlement,
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    },
    ReadNativeHistory {
        reply: oneshot::Sender<
            Result<
                crate::persistence::native::NativeRead,
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    },
    ReadNativeHistoryWithEpoch {
        reply: oneshot::Sender<(
            Result<
                crate::persistence::native::NativeRead,
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
            u64,
        )>,
    },
    /// Read the checkpoint from disk and install it when one is present.
    /// `Ok(false)` means the read succeeded and disk has no checkpoint.
    /// Test stimulus: make the in-memory checkpoint disagree with the bytes on disk.
    /// Production turns do not send this. The durable-stale test does, after a
    /// preparation is sealed and before commit.
    DivergeNativeCheckpointFromDisk {
        reply: oneshot::Sender<bool>,
    },
    /// Test stimulus: persist the next native generation on disk and leave the
    /// in-memory checkpoint, including its authority digest, unchanged.
    /// Production turns do not send this. The late-ack disk-CAS test does,
    /// after a preparation is sealed and before commit.
    LandTimedOutNativeWrite {
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Test stimulus: mark the in-memory checkpoint as a live handoff that is
    /// still waiting on `client_id`. Production turns do not send this.
    SeedNativeWaitingClient {
        client_id: String,
        reply: oneshot::Sender<bool>,
    },
    ReloadNativeHistoryFromDisk {
        reply: oneshot::Sender<
            Result<
                bool,
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    },
    /// Explicit user-initiated recovery after a manual `/compact` committed cleanly to disk.
    /// Re-reads disk through the FIFO persistence channel, enforces C5 lineage + monotonic
    /// generation + `validate()` + `matches_history()`, and only then clears a latched
    /// `unavailable` state. Returns `Ok(Some(previous_reason))` when a latch was cleared,
    /// `Ok(None)` when native history was already available, or `Err(reason)` if disk
    /// verification refused to clear it.
    RecoverNativeHistoryAfterManualCompact {
        reply: oneshot::Sender<
            Result<
                Option<
                    xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
                >,
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    },
    /// True while a capture lease still holds attempt evidence that has not been
    /// written into the native checkpoint.
    NativeSourceUnretained { reply: oneshot::Sender<bool> },

    /// Truncate conversation to a target prompt index (for rewind).
    TruncateToPromptIndex {
        target_prompt_index: usize,
        reply: oneshot::Sender<()>,
    },

    /// Check if auto-compact is needed (returns token info).
    CheckAutoCompactNeeded {
        threshold_percent: u8,
        reply: oneshot::Sender<Option<AutoCompactTrigger>>,
    },

    /// Get credential secrets.
    GetCredentials { reply: oneshot::Sender<Credentials> },

    GetLastModelMetadata {
        reply: oneshot::Sender<ModelMetadata>,
    },

    /// Take the accumulated turn messages and end the capture.
    /// Returns `None` if no capture was active.
    TakeTurnMessages {
        reply: oneshot::Sender<Option<TurnCapture>>,
    },

    /// Drain the sealed harness trace turns (goal planner + verifier panels).
    /// Each `Vec` is one turn's synthetic `task` pairs. Seals a trailing un-flushed accumulator first.
    TakeHarnessTraceTurns {
        reply: oneshot::Sender<Vec<Vec<ConversationItem>>>,
    },

    // ═══ Narrow targeted queries (avoid full-conversation clone) ═══
    /// Get the number of items in the conversation.
    /// Cheaper than `GetConversation` when only the length is needed.
    GetConversationLen { reply: oneshot::Sender<usize> },

    /// Whether any assistant tool call lacks a matching `ToolResult` (i.e. the
    /// dangling-tool-call repair would fire on the next request build).
    /// Cheaper than `GetConversation` when only this predicate is needed.
    HasDanglingToolCalls { reply: oneshot::Sender<bool> },

    /// Get the text content of the last assistant message with non-empty text.
    /// Returns `None` if no such message exists.
    /// Cheaper than `GetConversation` when only the final assistant response is needed.
    GetLastAssistantText {
        reply: oneshot::Sender<Option<String>>,
    },

    /// Like `GetLastAssistantText`, but joins trailing assistant segments
    /// separated only by `SyntheticReason::LengthContinue` user items (any
    /// other user item is a hard boundary). `None` when no trailing text.
    GetTrailingAssistantReport {
        reply: oneshot::Sender<Option<String>>,
    },

    /// Like `GetLastAssistantText`, but bounded to the current prompt turn:
    /// returns `None` when the turn produced no assistant text (the walk stops
    /// at the first turn-starting user item).
    GetLastAssistantTextInTurn {
        reply: oneshot::Sender<Option<String>>,
    },

    /// Concatenate every non-empty assistant message in the current prompt
    /// turn (`"\n"`-joined). Same turn boundary as `GetLastAssistantTextInTurn`.
    GetAssistantTextInTurn {
        reply: oneshot::Sender<Option<String>>,
    },

    /// Get the text of the first `Text` part in the first `User` message.
    /// `None` if there is no user message or that message has no text part.
    /// Cheaper than `GetConversation` when only the initial query is needed.
    GetFirstUserText {
        reply: oneshot::Sender<Option<String>>,
    },

    /// Get a single conversation item by index (0-based).
    /// Returns `None` if the index is out of bounds.
    /// Cheaper than `GetConversation` when only one item is needed.
    GetConversationItemAt {
        index: usize,
        reply: oneshot::Sender<Option<ConversationItem>>,
    },

    /// Get the processed text of the last user query (metadata tags stripped).
    /// Equivalent to `extract_last_user_query` without cloning the full conversation.
    GetLastUserQueryText {
        reply: oneshot::Sender<Option<String>>,
    },

    /// Get item counts for the conversation by role.
    /// Returns `ConversationCounts` without cloning any items.
    GetConversationCounts {
        reply: oneshot::Sender<ConversationCounts>,
    },

    /// Get the first `System` message in the conversation, if any.
    /// Cheaper than `GetConversation` when only the system prompt is needed.
    GetSystemMessage {
        reply: oneshot::Sender<Option<ConversationItem>>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verify that every command variant is constructible (compile-time check).
    #[test]
    fn command_variants_are_constructible() {
        // Mutations
        let _ = ChatStateCommand::PushUserMessage {
            item: ConversationItem::user("hello"),
        };
        let _ = ChatStateCommand::PushUserMessagesBatch {
            items: vec![ConversationItem::user("hello")],
        };
        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::PushUserMessagesBatchAndAck {
            items: vec![ConversationItem::user("hello")],
            reply: tx,
        };
        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::PushUserMessageAndAck {
            item: ConversationItem::user("hello"),
            reply: tx,
        };
        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::AppendWorkingDirectorySwitchAndAck {
            content: "moved".into(),
            cwd_generation: std::num::NonZeroU64::new(1).unwrap(),
            reply: tx,
        };
        let _ = ChatStateCommand::PushAssistantResponse {
            item: ConversationItem::assistant("hi"),
        };
        let _ = ChatStateCommand::PushToolResult {
            item: ConversationItem::tool_result("call-1", "result"),
        };
        let _ = ChatStateCommand::PushModelOutput {
            item: ConversationItem::assistant("model output"),
        };
        let _ = ChatStateCommand::PushUnreportedModelOutput {
            item: ConversationItem::assistant("unreported output"),
        };
        let _ = ChatStateCommand::RecordTokenUsage { total_tokens: 100 };
        let _ = ChatStateCommand::IncrementPromptIndex;
        let _ = ChatStateCommand::UpdateSamplingConfig {
            config: Box::new(SamplingConfig {
                context_window: std::num::NonZeroU64::new(128_000).unwrap(),
                ..Default::default()
            }),
        };
        let _ = ChatStateCommand::RecordAgentEditedPath {
            path: "src/main.rs".to_string(),
        };
        let _ = ChatStateCommand::RecordStreamStart {
            timestamp_ms: 12345,
        };
        let _ = ChatStateCommand::RecordTurnStart {
            timestamp_ms: 12345,
        };
        let _ = ChatStateCommand::ReplaceConversation {
            items: vec![],
            is_compaction: false,
        };
        let _ = ChatStateCommand::CachePromptText {
            text: "prompt".to_string(),
        };
        let _ = ChatStateCommand::RecordCompactionAt { prompt_index: 0 };
        let _ = ChatStateCommand::Flush;

        // Queries
        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetConversation { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetBootstrapReconciledConversation { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetPromptIndex { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetLastCompactionPromptIndex { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetTotalTokens { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetEstimatedTotalTokens { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetSamplingConfig { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::ApplyTurnRequestPruning {
            items: vec![],
            reply: tx,
        };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetAgentEditedPaths { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::BuildConversationRequest {
            tool_definitions: vec![],
            memory_reminder: None,
            persist_memory_reminder: false,
            trace: None,
            conv_id: String::new(),
            req_id: String::new(),
            reply: tx,
        };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetNotificationMeta { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::Snapshot { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::TruncateToPromptIndex {
            target_prompt_index: 0,
            reply: tx,
        };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::CheckAutoCompactNeeded {
            threshold_percent: 85,
            reply: tx,
        };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetLastModelMetadata { reply: tx };

        let _ = ChatStateCommand::BeginTurnCapture;

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::TakeTurnMessages { reply: tx };

        // Narrow targeted queries
        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetConversationLen { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetLastAssistantText { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetTrailingAssistantReport { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetLastAssistantTextInTurn { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetAssistantTextInTurn { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetFirstUserText { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetConversationItemAt {
            index: 0,
            reply: tx,
        };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetLastUserQueryText { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetConversationCounts { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetSystemMessage { reply: tx };

        let (tx, _rx) = oneshot::channel();
        let _ = ChatStateCommand::GetEstimatedMessagesTokens { reply: tx };
    }
}
