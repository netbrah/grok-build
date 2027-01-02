//! Handle to communicate with ChatStateActor.

use std::collections::{BTreeSet, HashMap};

use tokio::sync::{mpsc, oneshot};
use xai_grok_sampling_types::{
    ConversationItem, ConversationRequest, DanglingToolCallReason, SamplingConfig, TokenUsage,
    ToolSpec, TraceContext, conversation::projection::TargetRoute,
};

use crate::commands::{ChatStateCommand, CompactionSnapshot, RepairHistoryBlocked, StrictAppendAck, StrictAppendError};
use crate::types::{
    AutoCompactTrigger, ChatStateSnapshot, ConversationCounts, Credentials, NotificationMeta,
    TurnCapture,
};

/// Handle to communicate with ChatStateActor.
/// This is cheap to clone and can be shared across tasks.
pub struct ChatStateHandle {
    cmd_tx: mpsc::UnboundedSender<ChatStateCommand>,
    native_registration_key: Option<
        xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRegistrationKey,
    >,
    #[cfg(test)]
    pub(crate) pair_install_probe:
        std::sync::Arc<std::sync::Mutex<Option<oneshot::Sender<crate::RequestTransportBinding>>>>,
    #[cfg(test)]
    pub(crate) bound_build_probe:
        std::sync::Arc<std::sync::Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>>,
}

/// The chat-state actor can no longer accept commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatStateMailboxClosed;

impl std::fmt::Display for ChatStateMailboxClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("chat-state actor mailbox is closed")
    }
}

impl std::error::Error for ChatStateMailboxClosed {}

impl Clone for ChatStateHandle {
    fn clone(&self) -> Self {
        Self {
            cmd_tx: self.cmd_tx.clone(),
            native_registration_key: None,
            #[cfg(test)]
            pair_install_probe: self.pair_install_probe.clone(),
            #[cfg(test)]
            bound_build_probe: self.bound_build_probe.clone(),
        }
    }
}

impl ChatStateHandle {
    pub(crate) fn with_native_registration_key(
        mut self,
        key: xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRegistrationKey,
    ) -> Self {
        self.native_registration_key = Some(key);
        self
    }
    pub async fn project_native_switch_history(
        &self,
        candidates: crate::NativeToolCandidates,
        target_model: String,
        target_pin: Option<String>,
        route: TargetRoute,
    ) -> Result<
        Option<crate::persistence::native::NativeProjectionCompletion>,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let (reply, response) = oneshot::channel();
        self.cmd_tx
            .send(ChatStateCommand::ProjectNativeSwitchHistory {
                candidates,
                target_model,
                target_pin,
                route,
                reply,
            })
            .map_err(|_| NativeUnavailable::Incomplete)?;
        response.await.map_err(|_| NativeUnavailable::Incomplete)?
    }

    pub async fn read_native_loaded_authority(
        &self,
    ) -> Option<xai_grok_sampling_types::conversation::native_search_history::NativeLoadedAuthority>
    {
        let (reply, response) = oneshot::channel();
        self.cmd_tx
            .send(ChatStateCommand::ReadNativeLoadedAuthority { reply })
            .ok()?;
        response.await.ok()
    }

    pub async fn reconcile_native_history_projection(
        &self,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let (reply, response) = oneshot::channel();
        self.cmd_tx
            .send(ChatStateCommand::ReconcileNativeHistoryProjection { reply })
            .map_err(|_| NativeUnavailable::Incomplete)?;
        response.await.map_err(|_| NativeUnavailable::Incomplete)?
    }

    /// Whether a staged projection is still pending; `None` when the actor is gone.
    pub async fn native_projection_pending(&self) -> Option<bool> {
        self.query("NativeProjectionPending", |reply| {
            ChatStateCommand::NativeProjectionPending { reply }
        })
        .await
    }

    /// Conversation items belonging to live pending Discovery groups (and their waiting client
    /// tool call / result tail) before index `before`, in conversation order, so compaction
    /// preserves them. `before` is the length of the history read the compaction was built from;
    /// the rest is carried by [`Self::replace_conversation_for_compaction_acked`].
    pub async fn live_pending_discovery_items(&self, before: usize) -> Vec<ConversationItem> {
        self.query("LivePendingDiscoveryItems", |reply| {
            ChatStateCommand::LivePendingDiscoveryItems { before, reply }
        })
        .await
        .unwrap_or_default()
    }

    pub async fn register_native_history_owner(
        &self,
        lineage: String,
        request: String,
        target: xai_grok_sampling_types::conversation::native_search_history::NativeReplayDomain,
        owner_class: xai_grok_sampling_types::conversation::native_search_history::NativeProjectionOwner,
        run_active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<
        crate::NativeHistoryOwnerGuard,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let key = self
            .native_registration_key
            .clone()
            .ok_or(NativeUnavailable::Incomplete)?;
        let (reply, response) = oneshot::channel();
        self.cmd_tx
            .send(ChatStateCommand::RegisterNativeHistoryOwner {
                key,
                lineage,
                request,
                target,
                owner_class,
                run_active,
                reply,
            })
            .map_err(|_| NativeUnavailable::Incomplete)?;
        response.await.map_err(|_| NativeUnavailable::Incomplete)?
    }

    pub async fn commit_native_history_projection(
        &self,
        preparation: xai_grok_sampling_types::conversation::native_search_history::NativeBoundPreparation,
        request: xai_grok_sampling_types::ConversationRequest,
        route: xai_grok_sampling_types::conversation::projection::TargetRoute,
    ) -> Result<
        crate::persistence::native::NativeProjectionCompletion,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let (reply, response) = oneshot::channel();
        self.cmd_tx
            .send(ChatStateCommand::CommitNativeHistoryProjection {
                preparation,
                request: Box::new(request),
                route,
                reply,
            })
            .map_err(|_| NativeUnavailable::Incomplete)?;
        response.await.map_err(|_| NativeUnavailable::Incomplete)?
    }

    /// Create a new handle with the given command sender.
    pub(crate) fn new(cmd_tx: mpsc::UnboundedSender<ChatStateCommand>) -> Self {
        Self {
            cmd_tx,
            native_registration_key: None,
            #[cfg(test)]
            pair_install_probe: Default::default(),
            #[cfg(test)]
            bound_build_probe: Default::default(),
        }
    }

    /// Create a no-op handle that discards all commands.
    /// Useful for tests and situations where chat state tracking is not needed.
    pub fn noop() -> Self {
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        Self {
            cmd_tx,
            native_registration_key: None,
            #[cfg(test)]
            pair_install_probe: Default::default(),
            #[cfg(test)]
            bound_build_probe: Default::default(),
        }
    }

    // ═══ Fire-and-forget mutations ═══

    /// Push a user message into the conversation.
    pub fn push_user_message(&self, item: ConversationItem) {
        let _ = self.cmd_tx.send(ChatStateCommand::PushUserMessage { item });
    }

    /// Enqueue an ordered batch of user messages as one actor command.
    pub fn try_push_user_messages_batch(
        &self,
        items: Vec<ConversationItem>,
    ) -> Result<(), ChatStateMailboxClosed> {
        self.cmd_tx
            .send(ChatStateCommand::PushUserMessagesBatch { items })
            .map_err(|_| ChatStateMailboxClosed)
    }

    /// Enqueue an ordered batch and await acknowledgement after every item is processed.
    pub async fn push_user_messages_batch_and_ack(
        &self,
        items: Vec<ConversationItem>,
    ) -> Option<()> {
        self.query("PushUserMessagesBatchAndAck", |reply| {
            ChatStateCommand::PushUserMessagesBatchAndAck { items, reply }
        })
        .await
    }

    /// Push a user message and await acknowledgement that the chat-state actor
    /// has accepted and processed it.
    pub async fn push_user_message_and_ack(&self, item: ConversationItem) -> Option<()> {
        self.query("PushUserMessageAndAck", |reply| {
            ChatStateCommand::PushUserMessageAndAck { item, reply }
        })
        .await
    }

    /// Strictly append one working-directory switch and await persistence.
    /// A matching generation returns `AlreadyPresent`; indeterminate errors must be retried.
    pub async fn append_working_directory_switch_and_ack(
        &self,
        content: String,
        cwd_generation: std::num::NonZeroU64,
    ) -> Result<StrictAppendAck, StrictAppendError> {
        self.query("AppendWorkingDirectorySwitchAndAck", |reply| {
            ChatStateCommand::AppendWorkingDirectorySwitchAndAck {
                content,
                cwd_generation,
                reply,
            }
        })
        .await
        .unwrap_or_else(|| {
            Err(StrictAppendError::Indeterminate(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "chat-state actor unavailable; retry by generation",
            )))
        })
    }

    /// Push a user message with an explicit dangling-repair reason.
    pub fn push_user_message_with_repair_reason(
        &self,
        item: ConversationItem,
        reason: DanglingToolCallReason,
    ) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::PushUserMessageWithRepairReason { item, reason });
    }

    /// Record the assistant's response.
    pub fn push_assistant_response(&self, item: ConversationItem) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::PushAssistantResponse { item });
    }

    /// Record a tool result.
    pub fn push_tool_result(&self, item: ConversationItem) {
        let _ = self.cmd_tx.send(ChatStateCommand::PushToolResult { item });
    }

    /// Persist model output already included in the provider's usage total.
    pub fn push_model_output(&self, item: ConversationItem) {
        let _ = self.cmd_tx.send(ChatStateCommand::PushModelOutput { item });
    }

    /// Persist model output whose provider response omitted usage.
    pub fn push_unreported_model_output(&self, item: ConversationItem) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::PushUnreportedModelOutput { item });
    }

    /// Record accumulated token usage.
    pub fn record_token_usage(&self, total_tokens: u64) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::RecordTokenUsage { total_tokens });
    }

    /// Stash the per-turn `TokenUsage` from the most recent model response.
    /// Fire-and-forget — no ack returned.
    pub fn record_last_turn_usage(&self, usage: TokenUsage) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::RecordLastTurnUsage { usage });
    }

    pub fn record_model_call_usage(
        &self,
        model_id: Option<String>,
        usage: TokenUsage,
        api_duration_ms: Option<u64>,
        cost_usd_ticks: Option<i64>,
    ) {
        let _ = self.cmd_tx.send(ChatStateCommand::RecordModelCallUsage {
            model_id,
            usage,
            api_duration_ms,
            cost_usd_ticks,
        });
    }

    /// Apply subagent usage; returns false if the actor did not acknowledge.
    pub async fn record_subagent_usage(
        &self,
        by_model: Vec<(String, crate::usage::UsageTotals)>,
        attribute_to_prompt: bool,
        incomplete: bool,
    ) -> bool {
        self.query("RecordSubagentUsage", |reply| {
            ChatStateCommand::RecordSubagentUsage {
                by_model,
                attribute_to_prompt,
                incomplete,
                reply,
            }
        })
        .await
        .is_some()
    }

    /// Mark open prompt and/or session ledgers incomplete.
    pub async fn mark_usage_incomplete(&self, prompt: bool, session: bool) -> bool {
        self.query("MarkUsageIncomplete", |reply| {
            ChatStateCommand::MarkUsageIncomplete {
                prompt,
                session,
                reply,
            }
        })
        .await
        .is_some()
    }

    /// Send-only [`Self::mark_usage_incomplete`]: enqueues synchronously so
    /// the mark orders ahead of any later command or query on this handle
    /// (e.g. the turn's billing epilogue), without awaiting the actor.
    pub fn mark_usage_incomplete_nowait(&self, prompt: bool, session: bool) {
        let (reply, _rx) = oneshot::channel();
        let cmd = ChatStateCommand::MarkUsageIncomplete {
            prompt,
            session,
            reply,
        };
        if self.cmd_tx.send(cmd).is_err() {
            // Benign during session teardown when a turn epilogue races the
            // actor's shutdown; the session's usage ledger is final by then.
            tracing::warn!("ChatStateActor dead: MarkUsageIncomplete dropped");
        }
    }

    /// Increment prompt index (called at start of each user turn).
    pub fn increment_prompt_index(&self) {
        let _ = self.cmd_tx.send(ChatStateCommand::IncrementPromptIndex);
    }

    /// Update the sampling config (e.g., model switch). Fire-and-forget.
    ///
    /// The row's `supports_search_tool` flag rides the config
    /// (`SamplingConfig::supports_search_tool`), so a caller that changes `config.model` here
    /// must re-derive that flag from the new row in the same config — there is no separate
    /// publication to send afterwards (bead apex-waj.35).
    pub fn update_sampling_config(&self, config: SamplingConfig) {
        let _ = self.cmd_tx.send(ChatStateCommand::UpdateSamplingConfig {
            config: Box::new(config),
        });
    }

    pub async fn capture_transport_binding(&self) -> Option<crate::RequestTransportBinding> {
        self.query("CaptureTransportBinding", |reply| {
            ChatStateCommand::CaptureTransportBinding { reply }
        })
        .await
    }
    pub async fn install_transport_binding(
        &self,
        binding: crate::RequestTransportBinding,
    ) -> Option<()> {
        let installed = self
            .query("InstallTransportBinding", |reply| {
                ChatStateCommand::InstallTransportBinding {
                    binding: Box::new(binding),
                    reply,
                }
            })
            .await;
        #[cfg(test)]
        {
            let probe = self.pair_install_probe.lock().unwrap().take();
            if let Some(probe) = probe {
                let _ = probe.send(self.capture_transport_binding().await?);
            }
        }
        installed
    }

    pub async fn replace_expected_transport_binding(
        &self,
        expected: crate::RequestTransportBinding,
        binding: crate::RequestTransportBinding,
    ) -> Option<bool> {
        self.query("ReplaceExpectedTransportBinding", |reply| {
            ChatStateCommand::ReplaceExpectedTransportBinding {
                expected: Box::new(expected),
                binding: Box::new(binding),
                reply,
            }
        })
        .await
    }

    pub async fn patch_api_key(
        &self,
        expected: crate::RequestTransportBinding,
        api_key: Option<String>,
    ) -> Option<bool> {
        self.query("PatchApiKey", |reply| ChatStateCommand::PatchApiKey {
            expected: Box::new(expected),
            api_key,
            reply,
        })
        .await
    }
    pub async fn patch_sampling_fields(
        &self,
        expected: crate::RequestTransportBinding,
        fields: crate::SamplingFieldPatch,
    ) -> Option<bool> {
        self.query("PatchSamplingFields", |reply| {
            ChatStateCommand::PatchSamplingFields {
                expected: Box::new(expected),
                fields,
                reply,
            }
        })
        .await
    }

    /// Track that the agent edited a file path.
    pub fn record_agent_edited_path(&self, path: String) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::RecordAgentEditedPath { path });
    }

    /// Record stream timing metadata.
    pub fn record_stream_start(&self, timestamp_ms: i64) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::RecordStreamStart { timestamp_ms });
    }

    /// Record turn timing metadata.
    pub fn record_turn_start(&self, timestamp_ms: i64) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::RecordTurnStart { timestamp_ms });
    }

    /// Replace conversation history.
    pub fn replace_conversation(&self, items: Vec<ConversationItem>) {
        self.send_replace(items, false);
    }

    /// Replace conversation history for compaction.
    /// Sets `compaction_occurred` on the active turn capture.
    pub fn replace_conversation_for_compaction(&self, items: Vec<ConversationItem>) {
        self.send_replace(items, true);
    }

    /// Replace conversation history for compaction and wait for the outcome: `true` only when
    /// memory took `items` (on the native and the guarded-replace paths, after the storage ack).
    /// A gone actor is `false`. `snapshot` describes the history read the image was built from;
    /// the items processed after it are carried into the image, and a conversation that no longer
    /// starts with the snapshot's items is refused.
    pub async fn replace_conversation_for_compaction_acked(
        &self,
        items: Vec<ConversationItem>,
        snapshot: CompactionSnapshot,
    ) -> bool {
        self.install_compaction(items, snapshot).await == crate::CompactionInstall::Installed
    }

    /// [`Self::replace_conversation_for_compaction_acked`], telling a changed prefix (a fresh read
    /// and summary can succeed) from a storage that did not acknowledge (kp-compact-retry).
    pub async fn install_compaction(
        &self,
        items: Vec<ConversationItem>,
        snapshot: CompactionSnapshot,
    ) -> crate::CompactionInstall {
        let (reply, response) = oneshot::channel();
        if self
            .cmd_tx
            .send(ChatStateCommand::ReplaceConversationForCompactionAcked {
                items,
                snapshot,
                reply,
            })
            .is_err()
        {
            return crate::CompactionInstall::NotAcked(crate::NativeRewriteRefusal::actor_closed());
        }
        response.await.unwrap_or_else(|_| {
            crate::CompactionInstall::NotAcked(crate::NativeRewriteRefusal::actor_closed())
        })
    }

    /// Replace conversation history outside compaction through the guarded settle (formal's N1:
    /// goal pruning, model switch, rewind, session mode).
    pub fn replace_conversation_guarded(&self, items: Vec<ConversationItem>) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::ReplaceConversationGuarded { items });
    }

    /// [`Self::replace_conversation_guarded`] and wait for the outcome: `true` only when memory
    /// took `items` (after the storage ack on a settling storage). A gone actor is `false`.
    pub async fn replace_conversation_guarded_acked(&self, items: Vec<ConversationItem>) -> bool {
        let (reply, response) = oneshot::channel();
        if self
            .cmd_tx
            .send(ChatStateCommand::ReplaceConversationGuardedAcked { items, reply })
            .is_err()
        {
            return false;
        }
        response.await.unwrap_or(false)
    }

    fn send_replace(&self, items: Vec<ConversationItem>, is_compaction: bool) {
        let _ = self.cmd_tx.send(ChatStateCommand::ReplaceConversation {
            items,
            is_compaction,
        });
    }

    /// See [`ChatStateCommand::StripConversationImages`]. Outcome is typed and disk-acknowledged.
    /// `Applied` means backup and rewrite both reached disk; a dead actor is `ActorUnavailable`, never a no-op.
    pub async fn strip_conversation_images(
        &self,
        urls: Vec<std::sync::Arc<str>>,
    ) -> crate::StripOutcome {
        self.query("StripConversationImages", |reply| {
            ChatStateCommand::StripConversationImages { urls, reply }
        })
        .await
        .unwrap_or(crate::StripOutcome::ActorUnavailable)
    }

    /// See [`ChatStateCommand::StripModelBoundHistory`] (XSWITCH-1, apex-ayl.58).
    /// Outcome is typed and disk-acknowledged like the image strip.
    pub async fn strip_model_bound_history(&self) -> crate::StripOutcome {
        self.query("StripModelBoundHistory", |reply| {
            ChatStateCommand::StripModelBoundHistory { reply }
        })
        .await
        .unwrap_or(crate::StripOutcome::ActorUnavailable)
    }

    /// See [`ChatStateCommand::ProjectSwitchHistory`] (XW-PROJECT-1, apex-ayl.71).
    /// Outcome is typed and disk-acknowledged like the strips; `Applied.stripped`
    /// carries the changed-item count.
    ///
    /// `target_pin` (XW-ENC-AFFINITY-1, apex-mf6): the target row's
    /// `x-litellm-tags` pin (`None` = untagged) — the switch-time gate on
    /// the AZ->AZ row consults (target pin x item mint tag) to decide
    /// whether the store keeps the reasoning ciphertext.
    pub async fn project_switch_history(
        &self,
        target_model: &str,
        target_pin: Option<&str>,
        route: &TargetRoute,
    ) -> crate::StripOutcome {
        let target_model = target_model.to_owned();
        let route = route.clone();
        self.query("ProjectSwitchHistory", |reply| {
            ChatStateCommand::ProjectSwitchHistory {
                target_model,
                target_pin: target_pin.map(str::to_owned),
                route,
                reply,
            }
        })
        .await
        .unwrap_or(crate::StripOutcome::ActorUnavailable)
    }

    /// See [`ChatStateCommand::RewriteHistoryAcked`]. A dead actor is
    /// `ActorUnavailable`, never a no-op.
    pub async fn rewrite_history_acked(&self) -> crate::StripOutcome {
        self.query("RewriteHistoryAcked", |reply| {
            ChatStateCommand::RewriteHistoryAcked { reply }
        })
        .await
        .unwrap_or(crate::StripOutcome::ActorUnavailable)
    }

    /// Out-of-band history repair (`x.ai/session/repair`); see
    /// [`ChatStateCommand::RepairHistory`]. Returns `None` if the actor is
    /// dead, `Some(Err(_))` if a turn was in flight at processing time.
    pub async fn repair_history(
        &self,
        dry_run: bool,
        turn_active: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Option<Result<crate::compaction_utils::HistoryRepairReport, RepairHistoryBlocked>> {
        self.query("RepairHistory", |reply| ChatStateCommand::RepairHistory {
            dry_run,
            turn_active,
            reply,
        })
        .await
    }

    /// Atomically align the leading `System` message with `prompt`, persisting when changed.
    /// Serializes with turn pushes so a mid-turn reconnect cannot drop concurrent updates.
    /// `Some(changed)`, or `None` if the actor is dead.
    pub async fn replace_system_head(&self, prompt: &str) -> Option<bool> {
        let prompt = prompt.to_owned();
        self.query("ReplaceSystemHead", |reply| {
            ChatStateCommand::ReplaceSystemHead { prompt, reply }
        })
        .await
    }

    /// [`Self::replace_system_head`] through the guarded settle (formal's N1: the model switch's
    /// system-prompt swap). `Some(changed)`, or `None` if the actor is dead.
    pub async fn replace_system_head_guarded(&self, prompt: &str) -> Option<bool> {
        let prompt = prompt.to_owned();
        self.query("ReplaceSystemHeadGuarded", |reply| {
            ChatStateCommand::ReplaceSystemHeadGuarded { prompt, reply }
        })
        .await
    }

    /// Cache prompt text for rewind preview.
    pub fn cache_prompt_text(&self, text: String) {
        let _ = self.cmd_tx.send(ChatStateCommand::CachePromptText { text });
    }

    /// Record compaction boundary for rewind.
    pub fn record_compaction_at(&self, prompt_index: usize) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::RecordCompactionAt { prompt_index });
    }

    /// Flush pending persistence writes to disk.
    pub fn flush(&self) {
        let _ = self.cmd_tx.send(ChatStateCommand::Flush);
    }

    /// Update opaque credential secrets held by the actor.
    pub fn update_credentials(&self, credentials: Credentials) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::UpdateCredentials { credentials });
    }

    /// Restore from a snapshot.
    pub fn restore_snapshot(&self, snapshot: ChatStateSnapshot) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::RestoreSnapshot(Box::new(snapshot)));
    }

    /// Begin capturing turn messages. Call at the start of a real user turn
    /// (in `handle_prompt`), before `push_user_message`.
    pub fn begin_turn_capture(&self) {
        let _ = self.cmd_tx.send(ChatStateCommand::BeginTurnCapture);
    }

    /// Append synthetic `task` pairs for a harness-spawned subagent to the in-progress trace phase.
    /// Sealed into a standalone trace turn; never enter the live `conversation`. No-op on empty input.
    pub fn append_harness_trace_items(&self, items: Vec<ConversationItem>) {
        if items.is_empty() {
            return;
        }
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::AppendHarnessTraceItems { items });
    }

    /// Seal harness items accumulated since the last flush into one trace turn.
    /// Call once per harness phase so each becomes its own uploaded `turn_{N}` artifact.
    /// No-op when nothing was recorded since the last flush.
    pub fn flush_harness_trace_turn(&self) {
        let _ = self.cmd_tx.send(ChatStateCommand::FlushHarnessTraceTurn);
    }

    /// Repair dangling tool calls after a harness-initiated halt. `answers` are
    /// written only for ids still dangling; the rest are dropped.
    pub fn repair_dangling_after_harness_halt(
        &self,
        class: &'static str,
        answers: HashMap<String, String>,
    ) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::RepairDanglingAfterHarnessHalt { class, answers });
    }

    /// Drop a trailing continue reminder whose continuation will never
    /// sample. Fire-and-forget; mailbox order puts the pop before any
    /// subsequent command's view of history.
    pub fn pop_stranded_continue_reminder(&self) {
        let _ = self
            .cmd_tx
            .send(ChatStateCommand::PopStrandedContinueReminder);
    }

    /// Release open C10 client-discovery answer window entries opened by this turn
    /// (F1 scoped; fire-and-forget, safe from sync `Drop`).
    pub fn release_answer_window(&self, call_ids: Vec<String>) {
        if !call_ids.is_empty() {
            let _ = self
                .cmd_tx
                .send(ChatStateCommand::ReleaseAnswerWindow { call_ids });
        }
    }

    // ═══ Async queries (via oneshot) ═══

    /// Send a query to the actor and await the reply.
    /// `None` when the actor is dead (send failure or dropped reply). Both modes are logged at `error`.
    async fn query<T>(
        &self,
        cmd_name: &str,
        make_cmd: impl FnOnce(oneshot::Sender<T>) -> ChatStateCommand,
    ) -> Option<T> {
        let (tx, rx) = oneshot::channel();
        if self.cmd_tx.send(make_cmd(tx)).is_err() {
            tracing::error!(cmd_name, "ChatStateActor dead: send failed");
            return None;
        }
        match rx.await {
            Ok(v) => Some(v),
            Err(_) => {
                tracing::error!(cmd_name, "ChatStateActor dead: reply dropped");
                None
            }
        }
    }

    /// Build a ConversationRequest from the current state.
    /// Prunes, repairs, injects memory, and returns a ready-to-send request.
    pub async fn build_request(
        &self,
        tool_definitions: Vec<ToolSpec>,
        memory_reminder: Option<String>,
        persist_memory_reminder: bool,
        trace: Option<Box<dyn TraceContext>>,
        conv_id: String,
        req_id: String,
    ) -> Option<ConversationRequest> {
        self.query("BuildConversationRequest", |reply| {
            ChatStateCommand::BuildConversationRequest {
                tool_definitions,
                memory_reminder,
                persist_memory_reminder,
                trace,
                conv_id,
                req_id,
                reply,
            }
        })
        .await
    }

    /// Build a request with the config and credentials that produced it.
    ///
    /// Refuses before the command is ever queued when the candidates carry no
    /// explicitly captured history entry: a missing capture is not `Inactive`,
    /// and the actor must not run its side-effecting builder for it.
    pub async fn build_request_with_binding(
        &self,
        tool_candidates: crate::NativeToolCandidates,
        memory_reminder: Option<String>,
        persist_memory_reminder: bool,
        trace: Option<Box<dyn TraceContext>>,
        conv_id: String,
        req_id: String,
    ) -> Option<(ConversationRequest, crate::RequestTransportBinding)> {
        if tool_candidates.history_entry().is_err() {
            return None;
        }
        let built = self
            .query("BuildConversationRequestWithBinding", |reply| {
                ChatStateCommand::BuildConversationRequestWithBinding {
                    tool_candidates,
                    memory_reminder,
                    persist_memory_reminder,
                    trace,
                    conv_id,
                    req_id,
                    reply,
                }
            })
            .await?;
        #[cfg(test)]
        {
            let probe = self.bound_build_probe.lock().unwrap().take();
            if let Some((reached, resume)) = probe {
                let _ = reached.send(());
                let _ = resume.await;
            }
        }
        Some(built)
    }

    /// Get a clone of the full conversation.
    pub async fn get_conversation(&self) -> Vec<ConversationItem> {
        self.query("GetConversation", |reply| {
            ChatStateCommand::GetConversation { reply }
        })
        .await
        .unwrap_or_default()
    }

    /// Get the post-bootstrap conversation only when bootstrap reconciled and rolled back an
    /// uncommitted rejected primary slice. Returns `None` on normal boot (no rollback) or if
    /// the actor query fails.
    pub async fn get_bootstrap_reconciled_conversation(&self) -> Option<Vec<ConversationItem>> {
        self.query("GetBootstrapReconciledConversation", |reply| {
            ChatStateCommand::GetBootstrapReconciledConversation { reply }
        })
        .await
        .flatten()
    }

    /// Get current prompt index.
    pub async fn get_prompt_index(&self) -> usize {
        self.query("GetPromptIndex", |reply| ChatStateCommand::GetPromptIndex {
            reply,
        })
        .await
        .unwrap_or(0)
    }

    /// Get the prompt index at which the last compaction occurred.
    /// `Some` means the context currently holds a compaction summary.
    pub async fn get_last_compaction_prompt_index(&self) -> Option<usize> {
        self.query("GetLastCompactionPromptIndex", |reply| {
            ChatStateCommand::GetLastCompactionPromptIndex { reply }
        })
        .await
        .flatten()
    }

    /// Get total accumulated tokens.
    pub async fn get_total_tokens(&self) -> u64 {
        self.query("GetTotalTokens", |reply| ChatStateCommand::GetTotalTokens {
            reply,
        })
        .await
        .unwrap_or(0)
    }

    /// Retrieve the most recent stashed per-turn `TokenUsage`. Returns
    /// `None` if no model turn has completed in this session yet, or if
    /// the actor channel is closed.
    pub async fn get_last_turn_usage(&self) -> Option<TokenUsage> {
        self.query("GetLastTurnUsage", |reply| {
            ChatStateCommand::GetLastTurnUsage { reply }
        })
        .await
        .flatten()
    }

    /// Fail-closed prompt bill read.
    /// `Ok(None)` means the actor answered "no ledger"; `Err(())` means it did not answer.
    /// Never collapse `Err` to `None`: an unreadable bill must not be mistaken for a free prompt.
    pub async fn try_get_prompt_usage(&self) -> Result<Option<crate::usage::UsageLedger>, ()> {
        self.query("GetPromptUsage", |reply| ChatStateCommand::GetPromptUsage {
            reply,
        })
        .await
        .ok_or(())
    }

    /// Fail-closed session bill read. `Err(())` if the actor is dead.
    pub async fn try_get_session_usage(&self) -> Result<crate::usage::UsageLedger, ()> {
        self.query("GetSessionUsage", |reply| {
            ChatStateCommand::GetSessionUsage { reply }
        })
        .await
        .ok_or(())
    }

    /// `total_tokens` plus bytes/4 estimate of tool results pushed since the
    /// last model response. Used by `check_preflight_overflow`.
    pub async fn get_estimated_total_tokens(&self) -> u64 {
        self.try_get_estimated_total_tokens().await.unwrap_or(0)
    }

    /// The same count, distinguishing "nothing yet" from "the actor did not
    /// answer": a caller that reports occupancy cannot treat an unreadable
    /// actor as an empty context.
    pub async fn try_get_estimated_total_tokens(&self) -> Option<u64> {
        self.query("GetEstimatedTotalTokens", |reply| {
            ChatStateCommand::GetEstimatedTotalTokens { reply }
        })
        .await
    }

    /// Bytes/4 estimate of all non-system conversation items.
    pub async fn get_estimated_messages_tokens(&self) -> u64 {
        self.query("GetEstimatedMessagesTokens", |reply| {
            ChatStateCommand::GetEstimatedMessagesTokens { reply }
        })
        .await
        .unwrap_or(0)
    }

    /// Get sampling config.
    pub async fn get_sampling_config(&self) -> Option<SamplingConfig> {
        self.query("GetSamplingConfig", |reply| {
            ChatStateCommand::GetSamplingConfig { reply }
        })
        .await
    }

    /// Apply the same tool-result prune a turn request uses (`total_tokens` over half the window).
    /// Returns `items` unchanged when the mailbox is closed. If the actor dies after
    /// accepting the command, returns empty.
    pub async fn apply_turn_request_pruning(
        &self,
        items: Vec<ConversationItem>,
    ) -> Vec<ConversationItem> {
        let (tx, rx) = oneshot::channel();
        if let Err(error) = self
            .cmd_tx
            .send(ChatStateCommand::ApplyTurnRequestPruning { items, reply: tx })
        {
            tracing::error!(
                cmd_name = "ApplyTurnRequestPruning",
                "ChatStateActor dead: send failed"
            );
            return match error.0 {
                ChatStateCommand::ApplyTurnRequestPruning { items, .. } => items,
                _ => unreachable!("sent ApplyTurnRequestPruning"),
            };
        }
        match rx.await {
            Ok(pruned) => pruned,
            Err(_) => {
                tracing::error!(
                    cmd_name = "ApplyTurnRequestPruning",
                    "ChatStateActor dead: reply dropped"
                );
                Vec::new()
            }
        }
    }

    /// Get the set of agent-edited file paths.
    pub async fn get_agent_edited_paths(&self) -> BTreeSet<String> {
        self.query("GetAgentEditedPaths", |reply| {
            ChatStateCommand::GetAgentEditedPaths { reply }
        })
        .await
        .unwrap_or_default()
    }

    /// Get notification meta (timing info).
    pub async fn get_notification_meta(&self) -> Option<NotificationMeta> {
        self.query("GetNotificationMeta", |reply| {
            ChatStateCommand::GetNotificationMeta { reply }
        })
        .await
    }

    /// Snapshot state for forking or rewind.
    pub async fn snapshot(&self) -> Option<ChatStateSnapshot> {
        self.query("Snapshot", |reply| ChatStateCommand::Snapshot { reply })
            .await
    }
    pub async fn begin_native_capture(
        &self,
        lineage: String,
        request: String,
        turn: u64,
    ) -> Result<
        xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.query("BeginNativeCapture", |reply| ChatStateCommand::BeginNativeCapture { lineage, request, turn, reply })
            .await.unwrap_or(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence))
            .and_then(|mut reply| reply.lease.take().ok_or(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Indeterminate))
    }
    pub async fn begin_native_capture_with_identity(
        &self,
        lineage: String,
        request: String,
        turn: u64,
        inputs: Option<
            std::sync::Arc<
                xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
            >,
        >,
    ) -> Result<
        xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.query("BeginNativeCaptureWithIdentity", |reply| ChatStateCommand::BeginNativeCaptureWithIdentity { lineage, request, turn, inputs, publication: crate::persistence::native::NativePrimaryPublication::Legacy, reply })
            .await.unwrap_or(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence))
            .and_then(|mut reply| reply.lease.take().ok_or(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Indeterminate))
    }
    pub async fn begin_native_primary_capture(
        &self,
        lineage: String,
        request: String,
        turn: u64,
        inputs: Option<
            std::sync::Arc<
                xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
            >,
        >,
    ) -> Result<
        xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.query("BeginNativePrimaryCapture", |reply| ChatStateCommand::BeginNativeCaptureWithIdentity { lineage, request, turn, inputs, publication: crate::persistence::native::NativePrimaryPublication::Deferred, reply })
            .await.unwrap_or(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence))
            .and_then(|mut reply| reply.lease.take().ok_or(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Indeterminate))
    }
    pub async fn admit_qualification_receipt(
        &self,
        request: String,
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        receipt: String,
    ) -> Result<
        (),
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.query("AdmitQualificationReceipt", |reply| {
            ChatStateCommand::AdmitQualificationReceipt {
                request,
                lease,
                receipt,
                reply,
            }
        })
        .await
        .unwrap_or(Err(
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence,
        ))
    }
    pub async fn admit_producing_origin(
        &self,
        request: String,
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        origin: serde_json::Value,
    ) -> Result<
        (),
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.query("AdmitProducingOrigin", |reply| {
            ChatStateCommand::AdmitProducingOrigin {
                request,
                lease,
                origin,
                reply,
            }
        })
        .await
        .unwrap_or(Err(
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence,
        ))
    }
    pub async fn append_native_evidence(
        &self,
        request: String,
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        event: xai_grok_sampling_types::conversation::native_search_history::NativeEvidenceEvent,
    ) -> Result<
        crate::persistence::native::NativeAppendAck,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.query("AppendNativeEvidence", |reply| ChatStateCommand::AppendNativeEvidence { request, lease, event, reply })
            .await.unwrap_or(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence))
    }
    pub async fn resolve_native_primary(
        &self,
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        decision: crate::persistence::native::NativePrimaryDecision,
    ) -> Result<
        crate::persistence::native::NativeAppendAck,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.query("ResolveNativePrimary", |reply| ChatStateCommand::ResolveNativePrimary { lease, decision, reply })
            .await.unwrap_or(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence))
    }
    /// Check actor-side capture status for a primary lease behind the actor's FIFO mailbox.
    /// Returns `Ok(())` when the actor's capture succeeded (even if the shell's shorter ack
    /// wait timed out), or `Err(reason)` when the capture write failed, an expected primary
    /// capture never installed, or native history stayed unavailable.
    pub async fn native_primary_capture_status(
        &self,
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        expects_primary: bool,
    ) -> Result<
        (),
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.query("NativePrimaryCaptureStatus", |reply| {
            ChatStateCommand::NativePrimaryCaptureStatus {
                lease,
                expects_primary,
                reply,
            }
        })
        .await
        .unwrap_or(Err(
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence,
        ))
    }
    /// Settle the outcome of a `Committed` primary resolution behind the actor's FIFO barrier.
    /// Runs any pending FIFO reload and C4 orphan rejection, returns `Committed` when the commit
    /// landed on disk, `NoPrimary` when no primary was expected or created, or reconciles any
    /// pushed uncommitted response items out of conversation history and returns `NotCommitted`.
    pub async fn settle_native_primary_commit(
        &self,
        lease: xai_grok_sampling_types::conversation::native_search_history::NativeCaptureLease,
        expects_primary: bool,
    ) -> Result<
        crate::persistence::native::NativePrimaryCommitSettlement,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.query("SettleNativePrimaryCommit", |reply| {
            ChatStateCommand::SettleNativePrimaryCommit {
                lease,
                expects_primary,
                reply,
            }
        })
        .await
        .unwrap_or(Err(
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence,
        ))
    }
    /// A capture lease is holding attempt evidence that is not in the checkpoint yet.
    pub async fn native_source_unretained(&self) -> bool {
        self.query("NativeSourceUnretained", |reply| {
            ChatStateCommand::NativeSourceUnretained { reply }
        })
        .await
        .unwrap_or(true)
    }
    /// Make the in-memory checkpoint's bytes differ from disk and clear its authority.
    /// The next commit of a sealed preparation then returns `StaleHistoryDurable`
    /// until `reload_native_history_from_disk` installs the disk checkpoint.
    /// Mark the in-memory checkpoint as a live handoff waiting on `client_id`.
    /// Returns false when there is no checkpoint or no producing binding.
    /// Production turns do not call this. The undeclared-tool handoff test does.
    pub async fn seed_native_waiting_client(&self, client_id: impl Into<String>) -> bool {
        let client_id = client_id.into();
        self.query("SeedNativeWaitingClient", |reply| {
            ChatStateCommand::SeedNativeWaitingClient { client_id, reply }
        })
        .await
        .unwrap_or(false)
    }
    pub async fn diverge_native_checkpoint_from_disk(&self) -> bool {
        self.query("DivergeNativeCheckpointFromDisk", |reply| {
            ChatStateCommand::DivergeNativeCheckpointFromDisk { reply }
        })
        .await
        .unwrap_or(false)
    }
    /// Land the next native generation on disk without touching memory.
    /// The authority digest stays `Some`, so a commit that skips the disk read
    /// reaches the jsonl CAS and gets a plain `StaleHistory`.
    pub async fn land_timed_out_native_write(&self) -> Result<(), String> {
        self.query("LandTimedOutNativeWrite", |reply| {
            ChatStateCommand::LandTimedOutNativeWrite { reply }
        })
        .await
        .unwrap_or_else(|| Err("chat-state actor mailbox is closed".to_owned()))
    }
    /// Install the on-disk checkpoint onto the actor when one exists.
    /// `Ok(false)` is a successful read with nothing to install. The caller
    /// does not retry a durable stale history in that case.
    pub async fn reload_native_history_from_disk(
        &self,
    ) -> Result<bool, xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        self.query("ReloadNativeHistoryFromDisk", |reply| {
            ChatStateCommand::ReloadNativeHistoryFromDisk { reply }
        })
        .await
        .unwrap_or(Err(
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence,
        ))
    }

    /// Explicit recovery after a manual `/compact` committed cleanly to disk: re-verifies disk
    /// through the FIFO persistence channel and clears a latched `unavailable` state only when
    /// lineage, monotonic generation, checkpoint validation, and history matching all pass.
    pub async fn recover_native_history_after_manual_compact(
        &self,
    ) -> Result<
        Option<xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.query("RecoverNativeHistoryAfterManualCompact", |reply| {
            ChatStateCommand::RecoverNativeHistoryAfterManualCompact { reply }
        })
        .await
        .unwrap_or(Err(
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence,
        ))
    }
    pub async fn read_native_history(
        &self,
    ) -> Result<
        crate::persistence::native::NativeRead,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        self.query("ReadNativeHistory", |reply| ChatStateCommand::ReadNativeHistory { reply })
            .await.unwrap_or(Err(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence))
    }

    pub async fn read_native_history_with_epoch(
        &self,
    ) -> (
        Result<
            crate::persistence::native::NativeRead,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
        u64,
    ) {
        self.query("ReadNativeHistoryWithEpoch", |reply| {
            ChatStateCommand::ReadNativeHistoryWithEpoch { reply }
        })
        .await
        .unwrap_or((
            Err(
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Persistence,
            ),
            0,
        ))
    }

    /// Truncate conversation to a target prompt index (for rewind).
    pub async fn truncate_to_prompt_index(&self, target: usize) {
        self.query("TruncateToPromptIndex", |reply| {
            ChatStateCommand::TruncateToPromptIndex {
                target_prompt_index: target,
                reply,
            }
        })
        .await;
    }

    /// Get credential secrets.
    pub async fn get_credentials(&self) -> Credentials {
        self.query("GetCredentials", |reply| ChatStateCommand::GetCredentials {
            reply,
        })
        .await
        .unwrap_or_default()
    }

    pub async fn get_last_model_metadata(&self) -> crate::commands::ModelMetadata {
        self.query("GetLastModelMetadata", |reply| {
            ChatStateCommand::GetLastModelMetadata { reply }
        })
        .await
        .unwrap_or_default()
    }

    /// Take the accumulated turn messages and end the capture.
    /// Returns `None` if no capture was active.
    pub async fn take_turn_messages(&self) -> Option<TurnCapture> {
        self.query("TakeTurnMessages", |reply| {
            ChatStateCommand::TakeTurnMessages { reply }
        })
        .await
        .flatten()
    }

    /// Drain the sealed harness trace turns. Each `Vec` is one turn's synthetic `task` pairs.
    /// A trailing un-flushed accumulator is sealed defensively before draining.
    /// Empty when nothing was recorded.
    pub async fn take_harness_trace_turns(&self) -> Vec<Vec<ConversationItem>> {
        self.query("TakeHarnessTraceTurns", |reply| {
            ChatStateCommand::TakeHarnessTraceTurns { reply }
        })
        .await
        .unwrap_or_default()
    }

    /// Check if auto-compact is needed.
    pub async fn check_auto_compact_needed(
        &self,
        threshold_percent: u8,
    ) -> Option<AutoCompactTrigger> {
        self.query("CheckAutoCompactNeeded", |reply| {
            ChatStateCommand::CheckAutoCompactNeeded {
                threshold_percent,
                reply,
            }
        })
        .await
        .flatten()
    }

    // ═══ Narrow targeted queries ═══

    /// Get the number of items in the conversation.
    /// Cheaper than [`get_conversation`]: the actor returns a `usize` without cloning items.
    pub async fn get_conversation_len(&self) -> usize {
        self.query("GetConversationLen", |reply| {
            ChatStateCommand::GetConversationLen { reply }
        })
        .await
        .unwrap_or(0)
    }

    /// Whether any assistant tool call lacks a matching `ToolResult`.
    /// Returns `false` if the actor is dead. The actor scans in place and returns a single `bool`.
    pub async fn has_dangling_tool_calls(&self) -> bool {
        self.query("HasDanglingToolCalls", |reply| {
            ChatStateCommand::HasDanglingToolCalls { reply }
        })
        .await
        .unwrap_or(false)
    }

    /// Get the text of the last assistant message with non-empty text.
    /// `None` if none exists or the actor is dead. Cheaper than cloning the conversation.
    pub async fn get_last_assistant_text(&self) -> Option<String> {
        self.query("GetLastAssistantText", |reply| {
            ChatStateCommand::GetLastAssistantText { reply }
        })
        .await
        .flatten()
    }

    /// Joins trailing assistant segments, walking past mid-turn synthetics.
    /// The join crosses only `LengthContinue` user items and `Reasoning`; anything else bounds it.
    /// `None` when no trailing text or the actor is dead.
    pub async fn get_trailing_assistant_report(&self) -> Option<String> {
        self.query("GetTrailingAssistantReport", |reply| {
            ChatStateCommand::GetTrailingAssistantReport { reply }
        })
        .await
        .flatten()
    }

    /// Get the current turn's last assistant message text.
    /// Turn-scoped, unlike [`get_last_assistant_text`]. `None` if the turn produced none or the actor is dead.
    pub async fn get_last_assistant_text_in_turn(&self) -> Option<String> {
        self.query("GetLastAssistantTextInTurn", |reply| {
            ChatStateCommand::GetLastAssistantTextInTurn { reply }
        })
        .await
        .flatten()
    }

    /// Concatenate every non-empty assistant message in the current turn (`"\n"`-joined).
    /// Same turn boundary as [`get_last_assistant_text_in_turn`]. `None` if none or the actor is dead.
    pub async fn get_assistant_text_in_turn(&self) -> Option<String> {
        self.query("GetAssistantTextInTurn", |reply| {
            ChatStateCommand::GetAssistantTextInTurn { reply }
        })
        .await
        .flatten()
    }

    /// Get the text of the first `Text` part in the first `User` message.
    /// `None` if none exists or the actor is dead. Cheaper than cloning the conversation.
    pub async fn get_first_user_text(&self) -> Option<String> {
        self.query("GetFirstUserText", |reply| {
            ChatStateCommand::GetFirstUserText { reply }
        })
        .await
        .flatten()
    }

    /// Get a single conversation item by index (0-based).
    /// `None` if out of bounds or the actor is dead. Cheaper than cloning the conversation.
    pub async fn get_conversation_item_at(&self, index: usize) -> Option<ConversationItem> {
        self.query("GetConversationItemAt", |reply| {
            ChatStateCommand::GetConversationItemAt { index, reply }
        })
        .await
        .flatten()
    }

    /// Get the processed text of the last user query (metadata tags stripped).
    /// Equivalent to `extract_last_user_query` without cloning the full conversation.
    pub async fn get_last_user_query_text(&self) -> Option<String> {
        self.query("GetLastUserQueryText", |reply| {
            ChatStateCommand::GetLastUserQueryText { reply }
        })
        .await
        .flatten()
    }

    /// Get item counts for the conversation by role.
    /// Returns [`ConversationCounts`] without cloning any items.
    pub async fn get_conversation_counts(&self) -> ConversationCounts {
        self.query("GetConversationCounts", |reply| {
            ChatStateCommand::GetConversationCounts { reply }
        })
        .await
        .unwrap_or_default()
    }

    /// Get the first `System` message in the conversation, if any.
    /// Cheaper than [`get_conversation`] when only the system prompt is needed.
    pub async fn get_system_message(&self) -> Option<ConversationItem> {
        self.query("GetSystemMessage", |reply| {
            ChatStateCommand::GetSystemMessage { reply }
        })
        .await
        .flatten()
    }
}
