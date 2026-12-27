//! ChatStateActor owns chat state in a standalone task or in an enclosing actor.
//!
//! This module is organized into submodules by responsibility:
//! - `state`: Internal state types (ChatState)
//! - `mutations`: State mutation handlers (push_user_message, replace_conversation, etc.)
//! - `queries`: Read-only query handlers (get_conversation, snapshot, etc.)

mod mutations;
mod queries;
pub(crate) mod request_builder;
pub mod state;

#[cfg(test)]
mod tests;

use tokio::sync::mpsc;
use tracing::debug;

use crate::commands::{ChatStateCommand, StrictAppendAck};
use crate::events::ChatStateEvent;
use crate::handle::ChatStateHandle;
use crate::persistence::ChatPersistence;
use crate::types::{PruningConfig, TurnCapture};

use state::ChatState;
use xai_grok_sampling_types::{ConversationItem, SamplingConfig, TraceContext};

/// Mints one distinct nonce per actor instance, so a seal from a dead actor
/// instance can never be replayed against a live one.
static ACTOR_NONCE_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Processes chat commands sequentially, either standalone or embedded.
pub struct ChatStateActor {
    /// Internal state — conversation, tokens, config, etc.
    state: ChatState,
    /// Pruning configuration for tool-result trimming.
    pruning_config: PruningConfig,
    /// Persistence implementation — owned exclusively, called with `&mut self`.
    persistence: Box<dyn ChatPersistence>,
    /// Only the standalone driver polls this receiver.
    cmd_rx: mpsc::UnboundedReceiver<ChatStateCommand>,
    /// Channel to send events to the session main loop.
    event_tx: mpsc::UnboundedSender<ChatStateEvent>,
    /// Cancellation token for graceful shutdown.
    cancellation_token: tokio_util::sync::CancellationToken,
    /// One notice per `(server, tool)` per MCP catalog generation.
    hosted_mcp_drop_ledger: crate::HostedMcpDropLedger,
    /// Per-actor-instance nonce, minted once at spawn.
    actor_nonce: u64,
    switch_gen: u64,
    /// Presentation for this binding. The canonical system item stays in history.
    switch_prompt: Option<std::sync::Arc<str>>,
    /// An installed prompt precedes every existing thinking block. On the
    /// first accepted answer, persist its watermark beside the new response.
    prompt_rewrite: u64,
}

impl ChatStateActor {
    fn turn_head(&self) -> crate::TurnHead {
        crate::TurnHead {
            branch: self.actor_nonce,
            history_revision: self.state.history_revision,
            item_count: self.state.conversation.len(),
            install_generation: self.state.install_generation,
            switch_gen: self.switch_gen,
        }
    }

    fn turn_snapshot(&self) -> crate::TurnSnapshot {
        let system_prompt = self.active_system_prompt();
        crate::TurnSnapshot {
            head: self.turn_head(),
            binding: crate::RequestTransportBinding {
                config: self.state.sampling_config.clone(),
                credentials: self.state.credentials.clone(),
            },
            system_prompt,
        }
    }

    fn active_system_prompt(&self) -> Option<std::sync::Arc<str>> {
        let canonical = match self.state.conversation.first() {
            Some(ConversationItem::System(system)) => Some(&system.content),
            _ => None,
        };
        let prompt = self.switch_prompt.as_ref().or(canonical)?;
        if self.switch_prompt.is_none() && !self.state.memory_withheld {
            return Some(prompt.clone());
        }
        let source = if self.state.memory_withheld {
            ""
        } else {
            canonical.map_or("", AsRef::as_ref)
        };
        Some(crate::conversation_util::with_current_memory(
            prompt, source,
        ))
    }

    fn turn_history(&self) -> Vec<xai_grok_sampling_types::ConversationItem> {
        let mut history = self.state.conversation.clone();
        if self.state.memory_withheld {
            crate::conversation_util::remove_memory_context(&mut history);
        }
        if let Some(prompt) = self.active_system_prompt().as_deref() {
            let _ = crate::conversation_util::replace_or_insert_system_head(&mut history, prompt);
        }
        self.mark_prompt_rewrite(&mut history);
        xai_grok_sampling_types::HistoryProjector::project_shake(&mut history);
        history
    }

    fn next_prompt_rewrite(&self) -> Option<u64> {
        if !self.state.conversation.iter().any(|item| matches!(
            item, xai_grok_sampling_types::ConversationItem::Assistant(_)
        )) {
            return Some(self.prompt_rewrite);
        }
        let plan = xai_grok_sampling_types::ReplayPlan::capture(&self.state.conversation);
        self.prompt_rewrite.max(plan.watermark()).checked_add(1)
    }

    async fn replace_active_system_head(&mut self, prompt: &str) -> bool {
        let Some(sequence) = self.next_prompt_rewrite() else {
            return false;
        };
        let previous = self.active_system_prompt();
        let prior_override = self.switch_prompt.take();
        let changed = self.replace_system_head(prompt);
        if !self.settle_history_rewrite().await {
            self.switch_prompt = prior_override;
            return false;
        }
        // Clearing a switch override can change the wire prompt even when the
        // canonical head was already equal. A guarded replacement can also fail.
        if self.active_system_prompt() != previous {
            self.prompt_rewrite = sequence;
        }
        changed
    }

    fn mark_prompt_rewrite(&self, items: &mut [xai_grok_sampling_types::ConversationItem]) {
        if self.prompt_rewrite != 0 {
            xai_grok_sampling_types::HistoryProjector::prefix_rewritten(items, self.prompt_rewrite);
        }
    }

    /// Select the tool registry and build the request against one pinned row.
    async fn bound_build(
        &mut self,
        pinned: Option<crate::TurnSnapshot>,
        tool_candidates: crate::NativeToolCandidates,
        memory_reminder: Option<String>,
        persist_memory_reminder: bool,
        trace: Option<Box<dyn TraceContext>>,
        conv_id: String,
        req_id: String,
    ) -> Option<(
        xai_grok_sampling_types::ConversationRequest,
        crate::RequestTransportBinding,
    )> {
        self.ensure_conversation_integrity();
        if !self.settle_history_rewrite().await {
            return None;
        }
        let snapshot = pinned.unwrap_or_else(|| self.turn_snapshot());
        let binding = snapshot.binding;
        let generation = tool_candidates.catalog_generation();
        let (specs, drops) = tool_candidates.select_with_drops(&binding.config);
        for notice in self.hosted_mcp_drop_ledger.observe(generation, &drops) {
            self.send_event(ChatStateEvent::McpToolRegistrationFailed {
                server_name: notice.server_name,
                tool_name: notice.tool_name,
                error: notice.reason,
            });
        }
        let request = self
            .build_conversation_request(
                &binding.config,
                snapshot.system_prompt.as_deref(),
                specs,
                memory_reminder,
                persist_memory_reminder,
                trace,
                conv_id,
                req_id,
            )
            .await?;
        Some((request, binding))
    }

    /// Send an event to subscribers, logging if the channel is closed.
    fn send_event(&self, event: ChatStateEvent) {
        if self.event_tx.send(event).is_err() {
            debug!("ChatState event channel closed, event dropped");
        }
    }

    /// Spawn the actor and return a handle to communicate with it.
    pub fn spawn(
        initial_conversation: Vec<ConversationItem>,
        sampling_config: SamplingConfig,
        persistence: Box<dyn ChatPersistence>,
        event_tx: mpsc::UnboundedSender<ChatStateEvent>,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) -> ChatStateHandle {
        Self::spawn_with_pruning(
            initial_conversation,
            sampling_config,
            PruningConfig::default(),
            persistence,
            event_tx,
            cancellation_token,
        )
    }

    /// Spawn the actor with a custom pruning config.
    pub fn spawn_with_pruning(
        initial_conversation: Vec<ConversationItem>,
        sampling_config: SamplingConfig,
        pruning_config: PruningConfig,
        persistence: Box<dyn ChatPersistence>,
        event_tx: mpsc::UnboundedSender<ChatStateEvent>,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) -> ChatStateHandle {
        let (actor, cmd_tx) = Self::assemble(
            initial_conversation,
            sampling_config,
            pruning_config,
            persistence,
            event_tx,
            cancellation_token,
        );
        Self::launch(actor, cmd_tx)
    }

    /// Build a reducer for an enclosing actor without spawning a task.
    pub fn embedded(
        initial_conversation: Vec<ConversationItem>,
        sampling_config: SamplingConfig,
        pruning_config: PruningConfig,
        persistence: Box<dyn ChatPersistence>,
        event_tx: mpsc::UnboundedSender<ChatStateEvent>,
    ) -> Self {
        let (actor, _) = Self::assemble(
            initial_conversation,
            sampling_config,
            pruning_config,
            persistence,
            event_tx,
            tokio_util::sync::CancellationToken::new(),
        );
        actor
    }

    /// Finish one command, including any rewrite that settles after its reply,
    /// before the enclosing actor takes the next command.
    pub async fn dispatch_embedded(&mut self, cmd: ChatStateCommand) {
        self.handle_command(cmd).await;
        self.settle_history_rewrite().await;
    }

    fn assemble(
        initial_conversation: Vec<ConversationItem>,
        sampling_config: SamplingConfig,
        pruning_config: PruningConfig,
        persistence: Box<dyn ChatPersistence>,
        event_tx: mpsc::UnboundedSender<ChatStateEvent>,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) -> (Self, mpsc::UnboundedSender<ChatStateCommand>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let actor_nonce = ACTOR_NONCE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let actor = ChatStateActor {
            state: ChatState::new(initial_conversation, sampling_config),
            pruning_config,
            persistence,
            cmd_rx,
            event_tx,
            cancellation_token,
            switch_gen: 0,
            switch_prompt: None,
            prompt_rewrite: 0,
            hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
            actor_nonce,
        };
        (actor, cmd_tx)
    }

    fn launch(actor: Self, cmd_tx: mpsc::UnboundedSender<ChatStateCommand>) -> ChatStateHandle {
        tokio::spawn(actor.run());
        ChatStateHandle::new(cmd_tx)
    }

    /// Main actor loop — processes commands until shutdown or cancellation.
    async fn run(mut self) {
        loop {
            tokio::select! {
                biased;
                _ = self.cancellation_token.cancelled() => {
                    debug!("ChatStateActor shutting down via cancellation");
                    break;
                }
                cmd = self.cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        debug!("ChatStateActor shutting down: all handles dropped");
                        break;
                    };
                    self.dispatch_embedded(cmd).await;
                }
            }
        }
    }

    async fn handle_command(&mut self, cmd: ChatStateCommand) {
        match cmd {
            ChatStateCommand::LivePendingDiscoveryItems { before, reply } => {
                let items = self.live_pending_discovery_items(before);
                let _ = reply.send(items);
            }

            // ═══ Mutations ═══
            ChatStateCommand::PushUserMessage { item } => {
                self.push_user_message(item);
            }
            ChatStateCommand::PushUserMessagesBatch { items } => {
                for item in items {
                    self.push_user_message(item);
                }
            }
            ChatStateCommand::PushUserMessagesBatchAndAck { items, reply } => {
                for item in items {
                    self.push_user_message(item);
                }
                let _ = reply.send(());
            }
            ChatStateCommand::PushUserMessageAndAck { item, reply } => {
                self.push_user_message(item);
                let _ = reply.send(());
            }
            ChatStateCommand::AcceptMemoryUpdate {
                expected,
                item,
                reply,
            } => {
                if !reply.is_closed() {
                    let accepted = self.accept_memory_update(expected, item).await;
                    let _ = reply.send(accepted);
                }
            }
            ChatStateCommand::RevokeMemoryContext { reply } => {
                self.revoke_memory_context().await;
                let _ = reply.send(());
            }
            ChatStateCommand::AppendWorkingDirectorySwitchAndAck {
                content,
                cwd_generation,
                reply,
            } => {
                let generation = cwd_generation.get();
                let candidate = ConversationItem::working_directory_switch(content, generation);
                // The accepted append must never race a rewrite of the old tail.
                self.pop_stranded_continue_reminder();
                if !self.settle_history_rewrite().await {
                    let _ = reply.send(Err(crate::commands::StrictAppendError::NotCommitted(
                        std::io::Error::other(
                            "could not remove the stranded continuation reminder",
                        ),
                    )));
                    return;
                }
                let persist_rx = self
                    .persistence
                    .persist_working_directory_switch_and_ack(&candidate);
                let result = persist_rx.await.unwrap_or_else(|_| {
                    Err(crate::commands::StrictAppendError::Indeterminate(
                        std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "working-directory switch acknowledgement dropped; retry by generation",
                        ),
                    ))
                });
                let authoritative = match &result {
                    Ok(StrictAppendAck::Appended)
                    | Err(crate::commands::StrictAppendError::Committed {
                        acknowledgement: StrictAppendAck::Appended,
                        ..
                    }) => Some(&candidate),
                    Ok(StrictAppendAck::AlreadyPresent(authoritative))
                    | Err(crate::commands::StrictAppendError::Committed {
                        acknowledgement: StrictAppendAck::AlreadyPresent(authoritative),
                        ..
                    }) => Some(authoritative),
                    Err(_) => None,
                };
                if let Some(authoritative) = authoritative {
                    self.converge_working_directory_switch(generation, authoritative.clone());
                }
                let _ = reply.send(result);
            }
            ChatStateCommand::PushUserMessageWithRepairReason { item, reason } => {
                self.push_user_message_with_repair_reason(item, reason);
            }
            ChatStateCommand::PushAttemptResponse { mut items, usage_reported, head, stop, reply } => {
                use xai_grok_sampling_types::ConversationItem;
                // Check before the first append. Reasoning and assistant parts
                // in this response must not stale one another.
                if stop.is_cancelled() || self.turn_head() != head {
                    // Discovery grants are valid only at the head that was
                    // sampled. Do not leave a half on a different branch.
                    if items.iter().any(|item| {
                        item.discovery().is_some()
                            || matches!(item, ConversationItem::Assistant(assistant) if !assistant.tool_calls.is_empty())
                    }) {
                        let _ = reply.send(false);
                        return;
                    }
                    for item in &mut items {
                        if let ConversationItem::Assistant(assistant) = item
                            && let Some(metadata) = assistant.replay.as_mut()
                        {
                            metadata.overlay = Default::default();
                            metadata.rejected_image = None;
                        }
                    }
                } else {
                    self.mark_prompt_rewrite(&mut items);
                }
                let accepted = self
                    .accept_attempt(items, usage_reported, None)
                    .await
                    .is_ok();
                let _ = reply.send(accepted);
            }
            ChatStateCommand::PushAssistantResponse { item } => {
                self.push_message(item);
            }
            ChatStateCommand::PushToolResult { item } => {
                self.push_tool_result(item);
            }
            ChatStateCommand::AcceptToolResult {
                item,
                position,
                stop,
                reply,
            } => {
                let result = if !stop.is_current() || reply.is_closed() {
                    Ok(false)
                } else {
                    self.accept_tool_result(item, position, stop).await
                };
                let _ = reply.send(result);
            }
            ChatStateCommand::PushModelOutput { item } => {
                self.push_model_output(item);
            }
            ChatStateCommand::PushUnreportedModelOutput { item } => {
                self.push_unreported_model_output(item);
            }
            ChatStateCommand::RecordTokenUsage { total_tokens } => {
                self.record_token_usage(total_tokens);
            }
            ChatStateCommand::RecordLastTurnUsage { usage } => {
                self.record_last_turn_usage(usage);
            }
            ChatStateCommand::RecordModelCallUsage {
                model_id,
                usage,
                api_duration_ms,
                cost_usd_ticks,
            } => {
                self.record_model_call_usage(model_id, &usage, api_duration_ms, cost_usd_ticks);
            }
            ChatStateCommand::RecordSubagentUsage {
                by_model,
                attribute_to_prompt,
                incomplete,
                reply,
            } => {
                self.record_subagent_usage(&by_model, attribute_to_prompt, incomplete);
                let _ = reply.send(());
            }
            ChatStateCommand::MarkUsageIncomplete {
                prompt,
                session,
                reply,
            } => {
                self.mark_usage_incomplete(prompt, session);
                let _ = reply.send(());
            }
            ChatStateCommand::IncrementPromptIndex => {
                self.increment_prompt_index();
            }
            ChatStateCommand::InstallTransportBinding { binding, reply } => {
                self.state.sampling_config = binding.config;
                self.state.install_generation = self.state.install_generation.saturating_add(1);
                self.state.credentials = binding.credentials;
                let _ = reply.send(());
            }
            ChatStateCommand::CaptureTurnSnapshot { reply } => {
                let _ = reply.send(self.turn_snapshot());
            }
            ChatStateCommand::CaptureTurnHistory { reply } => {
                let _ = reply.send((self.turn_snapshot(), self.turn_history()));
            }
            ChatStateCommand::PublishTurnBinding {
                expected, switch_gen, binding, system_prompt, reply,
            } => {
                if reply.is_closed() {
                    return;
                }
                let result = if self.turn_head() != expected.head
                    || self.state.credentials != expected.binding.credentials
                    || self.switch_gen >= switch_gen
                {
                    crate::SwitchInstall::Stale
                } else if let Some(next) = self.state.install_generation.checked_add(1) {
                    if system_prompt.is_some() && system_prompt != self.active_system_prompt() {
                        let Some(sequence) = self.next_prompt_rewrite() else {
                            let _ = reply.send(crate::SwitchInstall::Exhausted);
                            return;
                        };
                        self.prompt_rewrite = sequence;
                    }
                    self.state.install_generation = next;
                    self.switch_gen = switch_gen;
                    self.state.sampling_config = binding.config;
                    self.state.credentials = binding.credentials;
                    if system_prompt.is_some() {
                        self.switch_prompt = system_prompt;
                    }
                    crate::SwitchInstall::Installed
                } else {
                    crate::SwitchInstall::Exhausted
                };
                let _ = reply.send(result);
            }
            ChatStateCommand::BuildPinnedConversation {
                mut snapshot, expected, tool_candidates, memory_reminder,
                persist_memory_reminder, trace, conv_id, req_id, reply,
            } => {
                let head = self.turn_head();
                if head.branch != snapshot.head.branch || head.switch_gen != snapshot.head.switch_gen
                    || head.install_generation != snapshot.head.install_generation
                    || expected.is_some_and(|retry| retry != head)
                    || snapshot.binding.config.model != self.state.sampling_config.model
                    || snapshot.binding.config.base_url != self.state.sampling_config.base_url
                    || snapshot.binding.config.api_backend != self.state.sampling_config.api_backend
                    || snapshot.binding.credentials.route != self.state.credentials.route
                    || snapshot.binding.credentials.auth_type != self.state.credentials.auth_type
                {
                    return;
                }
                // A successful refresh may change token bytes but never the authority.
                snapshot
                    .binding
                    .credentials
                    .api_key
                    .clone_from(&self.state.credentials.api_key);
                if let Some((request, binding)) = self
                    .bound_build(
                        Some(*snapshot),
                        tool_candidates,
                        memory_reminder,
                        persist_memory_reminder,
                        trace,
                        conv_id,
                        req_id,
                    )
                    .await
                {
                    let _ = reply.send((request, binding, self.turn_head()));
                }
            }
            ChatStateCommand::CaptureTransportBinding { reply } => {
                let _ = reply.send(crate::RequestTransportBinding {
                    config: self.state.sampling_config.clone(),
                    credentials: self.state.credentials.clone(),
                });
            }
            ChatStateCommand::ReplaceExpectedTransportBinding {
                expected,
                binding,
                reply,
            } => {
                let applied = self.state.sampling_config.model == expected.config.model
                    && self.state.sampling_config.base_url == expected.config.base_url
                    && self.state.sampling_config.api_backend == expected.config.api_backend
                    && self.state.credentials == expected.credentials;
                if applied {
                    self.state.sampling_config = binding.config;
                    self.state.install_generation = self.state.install_generation.saturating_add(1);
                    self.state.credentials = binding.credentials;
                }
                let _ = reply.send(applied);
            }
            ChatStateCommand::PatchApiKey {
                expected,
                api_key,
                reply,
            } => {
                let applied = self.state.sampling_config.model == expected.config.model
                    && self.state.sampling_config.base_url == expected.config.base_url
                    && self.state.sampling_config.api_backend == expected.config.api_backend
                    && self.state.credentials == expected.credentials;
                if applied {
                    self.state.credentials.api_key = api_key;
                }
                let _ = reply.send(applied);
            }
            ChatStateCommand::PatchSamplingFields {
                expected,
                fields,
                reply,
            } => {
                let config = &mut self.state.sampling_config;
                let applied = config.model == expected.config.model
                    && config.base_url == expected.config.base_url
                    && config.api_backend == expected.config.api_backend
                    && self.state.credentials == expected.credentials
                    && (fields.context_window.is_none()
                        || config.context_window == expected.config.context_window)
                    && (fields.max_completion_tokens.is_none()
                        || config.max_completion_tokens == expected.config.max_completion_tokens)
                    && (fields.reasoning_effort.is_none()
                        || config.reasoning_effort == expected.config.reasoning_effort)
                    && (fields.ultra_wire_effort.is_none()
                        || config.ultra_wire_effort == expected.config.ultra_wire_effort)
                    && (fields.supports_search_tool.is_none()
                        || config.supports_search_tool == expected.config.supports_search_tool)
                    && (fields.tool_search_variants.is_none()
                        || config.tool_search_variants == expected.config.tool_search_variants);
                if applied {
                    if let Some(value) = fields.context_window {
                        config.context_window = value;
                    }
                    if let Some(value) = fields.max_completion_tokens {
                        config.max_completion_tokens = value;
                    }
                    if let Some(value) = fields.model {
                        config.model = value;
                    }
                    if let Some(value) = fields.reasoning_effort {
                        config.reasoning_effort = value;
                    }
                    if let Some(value) = fields.ultra_wire_effort {
                        config.ultra_wire_effort = value;
                    }
                    if let Some(value) = fields.supports_search_tool {
                        config.supports_search_tool = value;
                    }
                    if let Some(value) = fields.responses_dialect {
                        config.responses_dialect = value;
                    }
                    if let Some(value) = fields.tool_search_variants {
                        config.tool_search_variants = value;
                    }
                }
                let _ = reply.send(applied);
            }
            ChatStateCommand::UpdateSamplingConfig { config } => {
                // apex-waj.35 (ruling `map/RULINGS-o1o5.md` §"O3, run 5"): the row's
                // `supports_search_tool` flag rides the config that names the row, so moving the
                // row and refreshing its admission is ONE message. There is nothing to invalidate
                // and nothing to race: whichever production caller reaches this command —
                // `handle_set_session_model`, `handle_set_reasoning_effort`,
                // `SessionCommand::OverrideModelName`, a response-metadata refresh — the flag it
                // ends up with is the one that came with the row now installed, and a caller that
                // rewrites `model` on a config it read back must re-derive the flag with it (the
                // shell's two such sites: `acp_session_impl/model_switch.rs`'s effort router and
                // `acp_session_impl/run_loop.rs`'s `OverrideModelName`).
                self.state.sampling_config = *config;
                self.state.install_generation = self.state.install_generation.saturating_add(1);
            }
            ChatStateCommand::RecordAgentEditedPath { path } => {
                self.state.agent_edited_paths.insert(path);
            }
            ChatStateCommand::RecordStreamStart { timestamp_ms } => {
                self.state.stream_start_ms = Some(timestamp_ms);
            }
            ChatStateCommand::RecordTurnStart { timestamp_ms } => {
                self.state.turn_start_ms = Some(timestamp_ms);
            }
            ChatStateCommand::ReplaceConversation {
                items,
                is_compaction,
            } => {
                self.replace_conversation(items, is_compaction);
            }
            ChatStateCommand::ReplaceConversationGuarded { items } => {
                self.replace_conversation_guarded(items);
            }
            ChatStateCommand::ReplaceConversationGuardedAcked { items, reply } => {
                self.replace_conversation_guarded(items);
                let installed = self.settle_history_rewrite().await;
                let _ = reply.send(installed);
            }
            ChatStateCommand::PublishCompaction { head, snapshot, commit, reply } => {
                use crate::CompactionInstall;
                use crate::persistence::CompactionChange;
                let live = self.turn_head();
                if head.branch != live.branch || head.install_generation != live.install_generation
                    || head.switch_gen != live.switch_gen
                {
                    let _ = reply.send(CompactionInstall::OwnerChanged);
                    return;
                }
                if head != live || self.has_dangling_tool_calls() || !snapshot.matches(&self.turn_history()) {
                    let _ = reply.send(CompactionInstall::PrefixChanged);
                    return;
                }
                let base = crate::CompactionSnapshot::of(&self.state.conversation);
                let items = commit.items.clone();
                let marker = match &commit.change {
                    CompactionChange::Summary(summary) => Some(summary.prompt_index),
                    CompactionChange::Shake(_) => None,
                };
                // Stop and this admission are ordered under the same generation lock.
                // Once admitted, finish reconciliation even if the waiter disappears.
                if reply.is_closed() || !(commit.current)() {
                    let _ = reply.send(CompactionInstall::OwnerChanged);
                    return;
                }
                if !matches!(self.persistence.persist_compaction(base, *commit).await, Ok(Ok(()))) {
                    let _ = reply.send(CompactionInstall::NotAcked);
                    return;
                }
                if let Some(index) = marker {
                    self.state.last_compaction_prompt_index = Some(index);
                }
                self.install_rewritten_conversation(items, marker.is_some(), true);
                let _ = reply.send(CompactionInstall::Installed);
            }
            ChatStateCommand::ReplaceConversationForCompactionAcked {
                mut items,
                snapshot,
                expected,
                reply,
            } => {
                let current = if let Some((head, cancel)) = expected {
                    if reply.is_closed() || cancel.is_cancelled() {
                        let _ = reply.send(crate::CompactionInstall::NotAcked);
                        return;
                    }
                    let live = self.turn_head();
                    if head.branch != live.branch || head.install_generation != live.install_generation
                        || head.switch_gen != live.switch_gen
                    {
                        let _ = reply.send(crate::CompactionInstall::OwnerChanged);
                        return;
                    }
                    // Compare the same prompt view the summarizer read. A new tail
                    // requires a fresh summary, even if the prefix is unchanged.
                    head == live && {
                        let history = self.turn_history();
                        history.len() == snapshot.len && snapshot.is_prefix_of(&history)
                            && !cancel.is_cancelled()
                    }
                } else {
                    self.carry_window_after_snapshot(&mut items, &snapshot)
                };
                if !current {
                    let _ = reply.send(crate::CompactionInstall::PrefixChanged);
                    return;
                }
                self.replace_conversation(items, true);
                let installed = self.settle_history_rewrite().await;
                let _ = reply.send(if installed {
                    crate::CompactionInstall::Installed
                } else {
                    crate::CompactionInstall::NotAcked
                });
            }
            ChatStateCommand::RepairHistory {
                dry_run,
                turn_active,
                reply,
            } => {
                // Checked here so refusal and mutation are serialized; a
                // `false` at processing time means pre-turn state (see the
                // command's doc).
                let blocked = turn_active
                    .as_ref()
                    .map(|f| f.load(std::sync::atomic::Ordering::SeqCst))
                    .unwrap_or(false);
                let result = if blocked {
                    Err(crate::commands::RepairHistoryBlocked)
                } else {
                    let report = self.repair_history(dry_run);
                    if !self.settle_history_rewrite().await {
                        // Never report a repair as committed when storage rejected it.
                        return;
                    }
                    Ok(report)
                };
                let _ = reply.send(result);
            }
            ChatStateCommand::ReplaceSystemHead { prompt, reply }
            | ChatStateCommand::ReplaceSystemHeadGuarded { prompt, reply } => {
                let _ = reply.send(self.replace_active_system_head(&prompt).await);
            }
            ChatStateCommand::CachePromptText { text } => {
                self.state.prompt_texts.push(text);
            }
            ChatStateCommand::RecordCompactionAt { prompt_index } => {
                self.state.last_compaction_prompt_index = Some(prompt_index);
            }
            ChatStateCommand::Flush => {
                self.persistence.flush();
            }
            ChatStateCommand::UpdateCredentials { credentials } => {
                self.state.credentials = credentials;
            }
            ChatStateCommand::RestoreSnapshot(snapshot) => {
                self.restore_snapshot(*snapshot);
            }
            ChatStateCommand::RestoreRewoundHistory(snapshot) => {
                self.restore_history(*snapshot);
            }
            ChatStateCommand::BeginTurnCapture => {
                self.state.turn_capture = Some(state::TurnCaptureState {
                    turn_start_offset: self.state.conversation.len(),
                    pre_replacement_messages: Vec::new(),
                    compaction_occurred: false,
                });
            }
            ChatStateCommand::AppendHarnessTraceItems { items } => {
                self.state.harness_trace_buffer.extend(items);
            }
            ChatStateCommand::FlushHarnessTraceTurn => {
                self.state.seal_harness_trace_turn();
            }
            ChatStateCommand::RepairDanglingAfterHarnessHalt { class, answers } => {
                self.repair_dangling_after_harness_halt(class, answers);
            }
            ChatStateCommand::PopStrandedContinueReminder => {
                self.pop_stranded_continue_reminder();
            }

            // Queries are pure reads — repair only at write boundaries
            // (`ChatState::new`, `push_user_message`).
            // `BuildConversationRequest` keeps the guard: it runs between turns, never from background tasks.
            ChatStateCommand::BuildConversationRequest {
                tool_definitions,
                memory_reminder,
                persist_memory_reminder,
                trace,
                conv_id,
                req_id,
                reply,
            } => {
                self.ensure_conversation_integrity();
                if !self.settle_history_rewrite().await {
                    return;
                }
                let snapshot = self.turn_snapshot();
                let request = self
                    .build_conversation_request(
                        &snapshot.binding.config,
                        snapshot.system_prompt.as_deref(),
                        tool_definitions,
                        memory_reminder,
                        persist_memory_reminder,
                        trace,
                        conv_id,
                        req_id,
                    )
                    .await;
                if let Some(request) = request {
                    let _ = reply.send(request);
                }
            }
            ChatStateCommand::BuildConversationRequestWithBinding {
                tool_candidates,
                memory_reminder,
                persist_memory_reminder,
                trace,
                conv_id,
                req_id,
                reply,
            } => {
                let built = self
                    .bound_build(
                        None,
                        tool_candidates,
                        memory_reminder,
                        persist_memory_reminder,
                        trace,
                        conv_id,
                        req_id,
                    )
                    .await;
                // A refusal drops the reply: the handle's query resolves to
                // None, so the unchanged public signature reports it without a
                // new error type.
                match built {
                    Some(built) => {
                        let _ = reply.send(built);
                    }
                    None => drop(reply),
                }
            }
            ChatStateCommand::GetConversation { reply } => {
                tracing::debug!(
                    conversation_len = self.state.conversation.len(),
                    "ChatState: cloning full conversation for GetConversation"
                );
                let _ = reply.send(self.state.conversation.clone());
            }
            ChatStateCommand::GetPromptIndex { reply } => {
                let _ = reply.send(self.state.prompt_index);
            }
            ChatStateCommand::GetLastCompactionPromptIndex { reply } => {
                let _ = reply.send(self.state.last_compaction_prompt_index);
            }
            ChatStateCommand::GetTotalTokens { reply } => {
                let _ = reply.send(self.state.total_tokens);
            }
            ChatStateCommand::GetLastTurnUsage { reply } => {
                let _ = reply.send(self.state.last_turn_usage.clone());
            }
            ChatStateCommand::GetPromptUsage { reply } => {
                let _ = reply.send(self.state.prompt_usage.clone());
            }
            ChatStateCommand::GetSessionUsage { reply } => {
                let _ = reply.send(self.state.session_usage.clone());
            }
            ChatStateCommand::GetEstimatedTotalTokens { reply } => {
                let _ =
                    reply.send(self.state.total_tokens + self.state.estimated_tokens_since_model);
            }
            ChatStateCommand::GetSamplingConfig { reply } => {
                let _ = reply.send(self.state.sampling_config.clone());
            }
            ChatStateCommand::ApplyTurnRequestPruning { items, window, reply } => {
                let window = window.unwrap_or(self.state.sampling_config.context_window);
                let _ = reply.send(self.prune_items_for_turn_request(items, window));
            }
            ChatStateCommand::GetAgentEditedPaths { reply } => {
                let _ = reply.send(self.state.agent_edited_paths.clone());
            }
            ChatStateCommand::GetNotificationMeta { reply } => {
                let _ = reply.send(self.get_notification_meta());
            }
            ChatStateCommand::Snapshot { reply } => {
                tracing::debug!(
                    conversation_len = self.state.conversation.len(),
                    "ChatState: cloning full state for Snapshot"
                );
                let _ = reply.send(self.snapshot());
            }
            ChatStateCommand::TruncateToPromptIndex {
                target_prompt_index,
                reply,
            } => {
                if !self.truncate_to_prompt_index(target_prompt_index).await {
                    return;
                }
                self.state.turn_capture = None;
                self.state.prompt_usage = None;
                // `harness_trace_buffer` / `harness_trace_turns` survive a rewind: the
                // subagents genuinely ran, so their sealed traces stay uploadable even
                // when the live turn that triggered them is undone.
                let _ = reply.send(());
            }
            ChatStateCommand::CheckAutoCompactNeeded {
                threshold_percent,
                reply,
            } => {
                let _ = reply.send(self.check_auto_compact_needed(threshold_percent));
            }
            ChatStateCommand::GetCredentials { reply } => {
                let _ = reply.send(self.state.credentials.clone());
            }
            ChatStateCommand::GetLastModelMetadata { reply } => {
                let _ = reply.send(self.get_last_model_metadata());
            }
            ChatStateCommand::TakeTurnMessages { reply } => {
                let result = self.state.turn_capture.take().map(|cap| {
                    let mut messages = cap.pre_replacement_messages;
                    messages.extend(
                        Self::turn_tail(&self.state.conversation, cap.turn_start_offset)
                            .iter()
                            .cloned(),
                    );
                    TurnCapture {
                        messages,
                        compaction_occurred: cap.compaction_occurred,
                    }
                });
                let _ = reply.send(result);
            }
            ChatStateCommand::TakeHarnessTraceTurns { reply } => {
                // Defensive seal: a phase that recorded items but never flushed
                // still rides its own turn rather than stranding.
                self.state.seal_harness_trace_turn();
                let _ = reply.send(std::mem::take(&mut self.state.harness_trace_turns));
            }

            // ─── Narrow targeted queries ──────────────────────────────────
            ChatStateCommand::GetConversationLen { reply } => {
                let _ = reply.send(self.get_conversation_len());
            }
            ChatStateCommand::HasDanglingToolCalls { reply } => {
                let _ = reply.send(self.has_dangling_tool_calls());
            }
            ChatStateCommand::GetLastAssistantText { reply } => {
                let _ = reply.send(self.get_last_assistant_text());
            }
            ChatStateCommand::GetTrailingAssistantReport { reply } => {
                let _ = reply.send(self.get_trailing_assistant_report());
            }
            ChatStateCommand::GetLastAssistantTextInTurn { reply } => {
                let _ = reply.send(self.get_last_assistant_text_in_turn());
            }
            ChatStateCommand::GetAssistantTextInTurn { reply } => {
                let _ = reply.send(self.get_assistant_text_in_turn());
            }
            ChatStateCommand::GetFirstUserText { reply } => {
                let _ = reply.send(self.get_first_user_text());
            }
            ChatStateCommand::GetConversationItemAt { index, reply } => {
                let _ = reply.send(self.get_conversation_item_at(index));
            }
            ChatStateCommand::GetLastUserQueryText { reply } => {
                let _ = reply.send(self.get_last_user_query_text());
            }
            ChatStateCommand::GetConversationCounts { reply } => {
                let _ = reply.send(self.get_conversation_counts());
            }
            ChatStateCommand::GetSystemMessage { reply } => {
                let _ = reply.send(self.get_system_message());
            }
            ChatStateCommand::GetEstimatedMessagesTokens { reply } => {
                let _ = reply.send(state::estimate_messages_tokens(&self.state.conversation));
            }
        }
    }
}
