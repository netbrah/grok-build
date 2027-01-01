//! ChatStateActor — runs in a dedicated tokio task and owns all chat state.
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

use request_builder::NativeBuildCapture;
use state::ChatState;
use xai_grok_sampling_types::{ConversationItem, SamplingConfig, TraceContext};

/// The actor that owns all chat state.
/// Runs in a dedicated tokio task and processes commands sequentially.
/// Mints one distinct nonce per actor instance, so a seal from a dead actor
/// instance can never be replayed against a live one.
static ACTOR_NONCE_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Two-class policy partition of `NativeUnavailable` for manual `/compact` recovery
/// (`ChatStateActor::manual_compact_recovery_class`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManualCompactRecoveryClass {
    /// Storage I/O or disk-vs-memory relation failure; cleared by a clean verified manual
    /// compaction that proves disk == memory.
    DiskRelation,
    /// Response/turn content, identity, schema version, or non-resettable store limit; cleared
    /// by manual `/compact` only when every recorded turn/response cause is proven absent from
    /// both the post-compaction conversation and all retained native checkpoint sources.
    Content,
}

/// The limits on the actor's native-history persistence waits. Each expiry fails native
/// history closed as `Indeterminate` and logs a `warn!` naming the site (see
/// `warn_native_timeout`). Production always uses [`Self::PRODUCTION`]: the actor only
/// stores a different value in test builds (`ChatStateActor::native_timeouts`), so tests can
/// reach an expiry without waiting.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NativeTimeouts {
    /// `bootstrap_native_history`: the native-history read at actor start.
    pub bootstrap_read: std::time::Duration,
    /// `append_native_evidence`: the capture write for an attempt.
    pub capture_write: std::time::Duration,
    /// `resolve_native_primary`: the primary-decision write.
    pub primary_write: std::time::Duration,
    /// `settle_native_cancel_ack`: one shared deadline for every queued cancel acknowledgement.
    pub cancel_settle: std::time::Duration,
    /// `reload_native_history_from_disk`: the native-history read.
    pub reload_read: std::time::Duration,
    /// `register_native_history_owner`: the native-history read.
    pub register_read: std::time::Duration,
    /// `reconcile_native_projection`: the acknowledgement of a pending projection write.
    pub reconcile_ack: std::time::Duration,
    /// `reconcile_moved_native_projection`: the chat-file and authority read.
    pub reconcile_moved_read: std::time::Duration,
    /// `reconcile_moved_native_projection`: the disk read when the chat file diverged.
    pub reconcile_moved_disk_read: std::time::Duration,
    /// `prepare_native_projection`: the divergence read of the persisted checkpoint.
    pub prepare_read: std::time::Duration,
    /// `commit_native_prepared_projection`: the projection write's acknowledgement.
    pub projection_ack: std::time::Duration,
    /// `commit_native_prepared_projection`: the acknowledgement of the one retry.
    pub projection_retry_ack: std::time::Duration,
}

impl NativeTimeouts {
    pub(crate) const PRODUCTION: Self = Self {
        bootstrap_read: std::time::Duration::from_secs(5),
        capture_write: std::time::Duration::from_secs(30),
        primary_write: std::time::Duration::from_secs(5),
        cancel_settle: std::time::Duration::from_secs(5),
        reload_read: std::time::Duration::from_secs(5),
        register_read: std::time::Duration::from_secs(5),
        reconcile_ack: std::time::Duration::from_secs(5),
        reconcile_moved_read: std::time::Duration::from_secs(5),
        reconcile_moved_disk_read: std::time::Duration::from_secs(5),
        prepare_read: std::time::Duration::from_secs(5),
        projection_ack: std::time::Duration::from_secs(5),
        projection_retry_ack: std::time::Duration::from_secs(5),
    };
}

/// Log one expired native-history wait: the site, its configured limit and the time actually
/// spent. The caller fails native history closed (`Indeterminate`) right after.
pub(crate) fn warn_native_timeout(
    site: &'static str,
    limit: std::time::Duration,
    started: tokio::time::Instant,
) {
    tracing::warn!(
        site,
        limit_ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX),
        elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "native history wait timed out; native history fails closed as Indeterminate"
    );
}

/// Test helper preserving the standalone `await_native_reply` entry point; production code calls
/// [`ChatStateActor::await_native_reply`] so timeouts and dropped replies also reach `unified.jsonl`.
#[cfg(test)]
async fn await_native_reply<T>(
    site: &'static str,
    limit: std::time::Duration,
    reply: tokio::sync::oneshot::Receiver<
        Result<T, xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>,
    >,
) -> Result<T, xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable> {
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    let started = tokio::time::Instant::now();
    match tokio::time::timeout(limit, reply).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => {
            tracing::warn!(
                site,
                source = "reply_dropped",
                elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "native history persistence dropped its reply; native history fails closed as Indeterminate"
            );
            Err(NativeUnavailable::Indeterminate)
        }
        Err(_) => {
            warn_native_timeout(site, limit, started);
            Err(NativeUnavailable::Indeterminate)
        }
    }
}

pub struct ChatStateActor {
    /// Internal state — conversation, tokens, config, etc.
    state: ChatState,
    /// Pruning configuration for tool-result trimming.
    pruning_config: PruningConfig,
    /// Persistence implementation — owned exclusively, called with `&mut self`.
    persistence: Box<dyn ChatPersistence>,
    /// Channel to receive commands from handles.
    cmd_rx: mpsc::UnboundedReceiver<ChatStateCommand>,
    /// Channel to send events to the session main loop.
    event_tx: mpsc::UnboundedSender<ChatStateEvent>,
    /// Cancellation token for graceful shutdown.
    cancellation_token: tokio_util::sync::CancellationToken,
    /// Monotonic per-build sequence for bound builds; issuance evidence only.
    native_build_sequence: u64,
    /// One notice per `(server, tool)` per MCP catalog generation.
    hosted_mcp_drop_ledger: crate::HostedMcpDropLedger,
    /// Per-actor-instance nonce, minted once at spawn.
    actor_nonce: u64,
    /// Limits on native-history persistence waits. Test builds only: production reads
    /// `NativeTimeouts::PRODUCTION` through `Self::native_timeouts()`.
    #[cfg(test)]
    native_timeouts: NativeTimeouts,
}

/// Release mode for [`ChatStateActor::replace_history_releasing_answer_window`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnswerWindowReleaseMode {
    /// Whole-history overwrite/truncation (`ReplaceConversation`, `ReplaceConversationGuarded`,
    /// `ReplaceConversationGuardedAcked`, `RestoreSnapshot`, `TruncateToPromptIndex`).
    /// Clears `answer_window` and flushes/acks `deferred_pushes` onto the pre-replacement
    /// history before replacing so deferred pushes never leak into a history they were not
    /// queued against.
    Overwrite,
    /// In-place / carry-tail history transforms (`ReplaceConversationForCompactionAcked`,
    /// non-dry-run `RepairHistory`, `ProjectSwitchHistory`, `ProjectNativeSwitchHistory`).
    /// Repairs open `answer_window` client discovery calls first (so retained/carried Calls
    /// are never left dangling with `answer_window` closed, even when `deferred_pushes` is
    /// empty), flushes/acks `deferred_pushes`, then runs the transform.
    TransformExisting,
}

impl ChatStateActor {
    /// One bound build: check the captured entry, then select and build exactly
    /// once. `None` means the request was refused before any side effect.
    ///
    /// The Inactive route returns no preparation, matching the legacy build byte
    /// for byte; only Selected carries the tentative preparation, whose counters
    /// are actor-local issuance evidence rather than durable readiness (waj2-U9).
    async fn bound_build(
        &mut self,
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
        use xai_grok_sampling_types::conversation::native_search_history::{
            NativeHistoryRequirement, NativePreparationGrant,
        };
        if tool_candidates.history_entry().is_err() {
            return None;
        }
        let captured_entry = tool_candidates.history_entry().ok()?;
        if let crate::NativeHistoryEntryIntent::OwningPrimary(token)
        | crate::NativeHistoryEntryIntent::SwitchStore(token) = captured_entry.intent()
        {
            if !self.native_owner_is_current(token) {
                return None;
            }
            let target = self.state.native.owner_target.as_ref()?;
            if target.model != self.state.sampling_config.model
                || target.backend != self.state.sampling_config.api_backend
            {
                return None;
            }
        }
        // Validation passed with no side effect; roll back any rejected unsettled primary before
        // integrity repair, the window clear and the flush (formal xcheck: A, lab 03811e6). The L2
        // latch re-check after the flush below runs before before_builder.
        self.reconcile_unsettled_if_queued().await;
        self.state.native.last_bound_requirement = Some(captured_entry.requirement());
        if captured_entry.requirement() == NativeHistoryRequirement::Selected {
            if !matches!(
                captured_entry.intent(),
                crate::NativeHistoryEntryIntent::SendOnly
            ) && self.has_pending_rejected_discovery_slice()
            {
                self.resolve_deferred_dangling_rejected_slices_for_selected_plan()
                    .await;
            }
            // Formal L2: re-check the native-history latch and `reload_after_reject` after
            // resolving any deferred rejected slice (and even when resolve was not called)
            // before `ensure_conversation_integrity` / building or issuing a Selected preparation.
            if let Some(reason) = self.state.native.unavailable {
                self.record_native_refusal("bound_build", "native_unavailable", Some(reason));
                return None;
            }
            if self.state.native.reload_after_reject {
                self.record_native_refusal(
                    "bound_build",
                    "reload_pending",
                    Some(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Indeterminate),
                );
                return None;
            }
        }
        self.ensure_conversation_integrity();
        self.state.answer_window.clear();
        self.flush_deferred_pushes().await;
        if captured_entry.requirement() == NativeHistoryRequirement::Selected {
            if let Some(reason) = self.state.native.unavailable {
                self.record_native_refusal("bound_build", "native_unavailable", Some(reason));
                return None;
            }
            if self.state.native.reload_after_reject {
                self.record_native_refusal(
                    "bound_build",
                    "reload_pending",
                    Some(xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable::Indeterminate),
                );
                return None;
            }
        }
        let before_builder = if captured_entry.requirement() == NativeHistoryRequirement::Selected {
            Some(crate::persistence::native::history_boundary(&self.state.conversation).ok()?)
        } else {
            None
        };
        let binding = crate::RequestTransportBinding {
            config: self.state.sampling_config.clone(),
            credentials: self.state.credentials.clone(),
        };
        let (specs, native_eligible_inputs, entry, generation, drops) = tool_candidates
            .select_for_bound_build(&binding.config)
            .ok()?;
        for notice in self
            .hosted_mcp_drop_ledger
            .observe(generation, &drops)
        {
            self.send_event(ChatStateEvent::McpToolRegistrationFailed {
                server_name: notice.server_name,
                tool_name: notice.tool_name,
                error: notice.reason,
            });
        }
        self.native_build_sequence = self.native_build_sequence.checked_add(1)?;
        let build_sequence = self.native_build_sequence;
        // The Selected preparation is captured from the one build's own output:
        // `D_pre` must include this build's durable repairs and memory-reminder
        // effects, so nothing about the retained history is frozen before
        // `build_conversation_request` has run.
        let built = self.build_conversation_request(
            specs,
            memory_reminder,
            persist_memory_reminder,
            trace,
            conv_id,
            req_id.clone(),
            match entry.requirement() {
                NativeHistoryRequirement::Inactive => NativeBuildCapture::Legacy,
                NativeHistoryRequirement::Selected => NativeBuildCapture::Selected,
            },
        );
        let mut request = built.request;
        if built
            .durable
            .as_ref()
            .is_some_and(|history| Some(history) != before_builder.as_ref())
        {
            self.state.native.history_revision =
                self.state.native.history_revision.checked_add(1)?;
        }
        let preparation = match entry.requirement() {
            // Inactive parity: the returned preparation stays `None`, so the
            // bound request Debug-matches the legacy one exactly. The caller
            // retains its own captured entry and never reads this absence as a
            // mode decision.
            NativeHistoryRequirement::Inactive => None,
            NativeHistoryRequirement::Selected => {
                let grant = match entry.intent() {
                    crate::types::NativeHistoryEntryIntent::SendOnly => {
                        NativePreparationGrant::SendOnly
                    }
                    crate::types::NativeHistoryEntryIntent::OwningPrimary(_) => {
                        NativePreparationGrant::OwningPrimary
                    }
                    crate::types::NativeHistoryEntryIntent::SwitchStore(_) => {
                        NativePreparationGrant::SwitchStore
                    }
                };
                // A Selected preparation without its frozen durable boundary or
                // a verified durable->send mapping is refused here rather than
                // carried, because either one missing makes the later plan a
                // guess about history the builder never related.
                let history = built.durable?;
                let mapping = built.mapping?;
                let mut preparation = xai_grok_sampling_types::conversation::native_search_history::NativeBoundPreparation::issued(
                    entry.requirement(), grant, req_id.clone(), history.clone(), mapping,
                    Some(self.state.native.history_revision), Some(self.state.native.install_generation),
                    build_sequence, self.actor_nonce,
                );
                if grant != NativePreparationGrant::SendOnly {
                    use xai_grok_sampling_types::conversation::native_search_history::*;
                    let token = self.state.native.owner.as_ref()?;
                    let checkpoint = match self.state.native.checkpoint.clone() {
                        Some(checkpoint) => checkpoint,
                        None => std::sync::Arc::new(
                            crate::persistence::native::NativeCheckpoint::empty_projection_input(
                                token.lineage().into(),
                                &self.state.conversation,
                            )
                            .ok()?,
                        ),
                    };
                    let target = self.state.native.owner_target.clone()?;
                    self.state.native.binding_generation =
                        self.state.native.binding_generation.checked_add(1)?;
                    let capture = NativeHistoryCapture {
                        history,
                        history_revision: self.state.native.history_revision,
                        lineage: checkpoint.record.lineage.clone(),
                        native_generation: checkpoint.record.generation,
                        high_water: checkpoint.record.high_water,
                        projection_revision: checkpoint.active.projection_revision,
                        strict_append_sequence: 0,
                        binding_generation: self.state.native.binding_generation,
                        install_generation: self.state.native.install_generation,
                        issued_request: req_id.clone(),
                        target,
                        execution: Self::native_history_execution_for_row(
                            &binding.config.api_backend,
                            binding.config.tool_search,
                        ),
                        original_admission: request.search_admission?,
                        versions: NativeHistoryVersions {
                            schema: checkpoint.record.schema_version,
                            policy: 1,
                            projection: 1,
                            reader: checkpoint.record.reader_floor,
                            limits: checkpoint.record.limits_revision,
                        },
                    };
                    let authority = match grant {
                        NativePreparationGrant::OwningPrimary => {
                            NativeHistoryWriteAuthority::OwningPrimary {
                                lineage: capture.lineage.id.clone(),
                                binding_generation: capture.binding_generation,
                                request: req_id.clone(),
                            }
                        }
                        NativePreparationGrant::SwitchStore => {
                            NativeHistoryWriteAuthority::SwitchStore {
                                lineage: capture.lineage.id.clone(),
                                binding_generation: capture.binding_generation,
                            }
                        }
                        NativePreparationGrant::SendOnly => unreachable!(),
                    };
                    let seal = self
                        .state
                        .native
                        .issuer
                        .issue_bound(token.seal(), capture.clone())
                        .ok()?;
                    let context = NativeHistoryRequestContext::captured(
                        entry.requirement(),
                        capture,
                        authority,
                    );
                    preparation = preparation
                        .with_issued_context(
                            context,
                            seal,
                            serde_json::to_vec(&self.state.conversation).ok()?.into(),
                        )
                        .ok()?;
                    self.state.native.issued = Some(preparation.clone());
                }
                Some(preparation)
            }
        };
        request.native_eligible_inputs = native_eligible_inputs;
        request.native_bound_preparation = preparation;
        Some((request, binding))
    }

    /// Send an event to subscribers, logging if the channel is closed.
    fn send_event(&self, event: ChatStateEvent) {
        if self.event_tx.send(event).is_err() {
            debug!("ChatState event channel closed, event dropped");
        }
    }

    /// Log an expired native-history wait, remember the site for compaction refusal telemetry,
    /// and notify the session run loop so `unified.jsonl` records the timeout with `session_id`.
    pub(super) fn record_native_timeout(
        &mut self,
        site: &'static str,
        limit: std::time::Duration,
        started: tokio::time::Instant,
    ) {
        warn_native_timeout(site, limit, started);
        self.state.native.last_timeout_site = Some(site);
        self.send_event(ChatStateEvent::NativeHistoryTimeout {
            site,
            limit_ms: u64::try_from(limit.as_millis()).unwrap_or(u64::MAX),
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
    }

    /// Notify the session run loop so `unified.jsonl` records a native-history refusal or defect
    /// with its specific `site`, `branch`, and `NativeUnavailable` reason (no content/paths/secrets).
    pub(super) fn record_native_refusal(
        &self,
        site: &'static str,
        branch: &'static str,
        reason: Option<
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    ) {
        self.send_event(ChatStateEvent::NativeHistoryRefused {
            site,
            branch,
            reason,
        });
    }

    /// Await one persistence reply under `limit`. A timeout and a dropped reply channel both map
    /// to `Indeterminate`, as before; each logs a warning and notifies the unified log.
    async fn await_native_reply<T>(
        &mut self,
        site: &'static str,
        limit: std::time::Duration,
        reply: tokio::sync::oneshot::Receiver<
            Result<
                T,
                xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
            >,
        >,
    ) -> Result<T, xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let started = tokio::time::Instant::now();
        match tokio::time::timeout(limit, reply).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                tracing::warn!(
                    site,
                    source = "reply_dropped",
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "native history persistence dropped its reply; native history fails closed as Indeterminate"
                );
                self.record_native_refusal(
                    site,
                    "reply_dropped",
                    Some(NativeUnavailable::Indeterminate),
                );
                Err(NativeUnavailable::Indeterminate)
            }
            Err(_) => {
                self.record_native_timeout(site, limit, started);
                Err(NativeUnavailable::Indeterminate)
            }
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

    /// Spawn the actor with shortened native-history limits, so a test reaches an expiry
    /// without waiting for the production limit. Test builds only.
    #[cfg(test)]
    fn spawn_with_native_timeouts(
        initial_conversation: Vec<ConversationItem>,
        sampling_config: SamplingConfig,
        pruning_config: PruningConfig,
        persistence: Box<dyn ChatPersistence>,
        event_tx: mpsc::UnboundedSender<ChatStateEvent>,
        cancellation_token: tokio_util::sync::CancellationToken,
        native_timeouts: NativeTimeouts,
    ) -> ChatStateHandle {
        let (mut actor, cmd_tx) = Self::assemble(
            initial_conversation,
            sampling_config,
            pruning_config,
            persistence,
            event_tx,
            cancellation_token,
        );
        actor.native_timeouts = native_timeouts;
        Self::launch(actor, cmd_tx)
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

        let mut persistence = persistence;
        let loaded_pin = persistence.take_loaded_history_pin();
        let disk_initial = initial_conversation.clone();
        let mut actor = ChatStateActor {
            state: ChatState::new(initial_conversation, sampling_config),
            pruning_config,
            persistence,
            cmd_rx,
            event_tx,
            cancellation_token,
            native_build_sequence: 0,
            hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
            actor_nonce,
            #[cfg(test)]
            native_timeouts: NativeTimeouts::PRODUCTION,
        };
        // kp-wedge item 1 (c_raw): keep the pin only if memory is exactly what the load read
        // (ChatState::new may repair items in place). When `ChatState::new` mutated memory in
        // place without writing to disk, retain `load_disk_baseline` so compound rewrites (such
        // as boot-time uncommitted-slice rollback) build `before` against disk's actual bytes.
        let unchanged = actor.state.conversation.len() == disk_initial.len()
            && crate::persistence::native::history_boundary(&actor.state.conversation).ok()
                == crate::persistence::native::history_boundary(&disk_initial).ok();
        if unchanged {
            actor.state.native.loaded_pin = loaded_pin.filter(|pin| {
                pin.items == actor.state.conversation.len()
                    && pin.before(&actor.state.conversation).is_some()
            });
        } else {
            let disk_pin = loaded_pin.filter(|pin| {
                pin.items == disk_initial.len() && pin.before(&disk_initial).is_some()
            });
            actor.state.native.load_disk_baseline = Some((disk_initial, disk_pin));
        }
        (actor, cmd_tx)
    }

    fn launch(actor: Self, cmd_tx: mpsc::UnboundedSender<ChatStateCommand>) -> ChatStateHandle {
        let registration_key = actor.state.native.issuer.registration_key();
        tokio::spawn(actor.run());
        ChatStateHandle::new(cmd_tx).with_native_registration_key(registration_key)
    }

    /// The native-history wait limits: always the production values outside test builds.
    fn native_timeouts(&self) -> NativeTimeouts {
        #[cfg(test)]
        {
            self.native_timeouts
        }
        #[cfg(not(test))]
        {
            NativeTimeouts::PRODUCTION
        }
    }

    /// Main actor loop — processes commands until shutdown or cancellation.
    async fn run(mut self) {
        self.bootstrap_native_history().await;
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
                    self.handle_command(cmd).await;
                    if self.state.native.pending_rewrite.is_some() {
                        if !self.state.native.cancel_ack.is_empty() {
                            self.settle_native_cancel_ack().await;
                        }
                        if self.state.native.reload_after_reject {
                            self.reload_after_reject_timeout().await;
                        }
                        if !self.state.native.cancel_ack.is_empty() {
                            self.settle_native_cancel_ack().await;
                        }
                        if self.state.native.pending_rewrite.is_some() {
                            self.settle_native_rewrite().await;
                        }
                    }
                }
            }
        }
    }

    /// Dispatch a command to the appropriate mutation or query handler.
    /// q2 (v_reloadAfterTimeout) + formal fleet-compaction C1-C6 (round 2):
    /// After a boot reject failure, bootstrap timeout, optimistic cancel failure, post-ack install
    /// failure, or runtime unknown-outcome write failure (capture, primary, or compaction rewrite),
    /// re-read disk through the FIFO persistence channel (C1) so the read executes strictly after
    /// any queued write drains.
    /// - Decoupled reload vs C6 clear: reload ALWAYS runs while `reload_after_reject` is set so
    ///   disk state syncs into memory and compaction never wedges on `ReloadPending`, even under
    ///   a known-bad `unavailable` latch. Clearing `unavailable` happens ONLY when
    ///   `unavailable_clearable` is true (never clears known-bad reasons or post-ack install fails).
    /// - Branch A (C3): whenever `timed_out_rewrite` is present, reads `read_native_reconcile()`
    ///   (behind `flush_and_sync`) to decide compound OR plain late-landing adoption with item-level
    ///   `history_jsonl` tail reconciliation and stale-legacy-head / prefix-of-before checks.
    /// - Branch B (C5): reads `read_native_history()`, requiring lineage match, monotonicity
    ///   against `confirmed_generation`, and `matches_history`.
    /// - Step 5 (C4): whenever `unavailable.is_none()`, rescans `checkpoint.pending_primary_keys()`
    ///   deciding orphans strictly by actor-side ownership (`owner.primary_decision` /
    ///   `owner.primary_pending`, never `lease.is_unavailable()`), and runs held load cancels.
    pub(super) async fn reload_after_reject_timeout(&mut self) {
        use crate::persistence::native::{digest, history_boundary, history_jsonl};
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;

        if !self.state.native.reload_after_reject {
            return;
        }
        // Projection gate: reconcile pending_projection before checking rewrite/checkpoint state.
        if self.state.native.pending_projection.is_some()
            && (self.reconcile_native_projection().await.is_err()
                || self.state.native.pending_projection.is_some())
        {
            return;
        }

        fn matches_base_plus_tail(
            chat: &[u8],
            base_len: usize,
            base_digest: &str,
            later: &[xai_grok_sampling_types::ConversationItem],
        ) -> Option<usize> {
            let (base, on_disk) = chat.split_at_checked(base_len)?;
            if digest(base) != base_digest {
                return None;
            }
            let mut offset = 0usize;
            let mut kept = 0usize;
            for item in later {
                if offset == on_disk.len() {
                    break;
                }
                let line = history_jsonl(std::slice::from_ref(item)).ok()?;
                if on_disk.get(offset..offset + line.len()) != Some(line.as_slice()) {
                    break;
                }
                offset += line.len();
                kept += 1;
            }
            (offset == on_disk.len()).then_some(kept)
        }

        /// Parse a non-compound legacy authority header from raw `authority.json` bytes and
        /// verify C5 lineage + generation monotonicity (`high_water >= confirmed_generation`).
        /// Returns `None` on invalid JSON, compound commits, empty/mismatched lineage, or
        /// generation regression.
        fn parse_non_compound_legacy_head(
            bytes: &[u8],
            expected_lineage: Option<&str>,
            confirmed_generation: u64,
        ) -> Option<String> {
            let header = serde_json::from_slice::<serde_json::Value>(bytes).ok()?;
            if header
                .get("record_kind")
                .and_then(serde_json::Value::as_str)
                == Some("native_compound_commit")
            {
                return None;
            }
            let auth_lineage = header
                .get("lineage")
                .and_then(|v| v.get("id").or(Some(v)))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())?
                .to_owned();
            if let Some(expected) = expected_lineage
                && auth_lineage != expected
            {
                return None;
            }
            let high_water = header
                .get("high_water")
                .and_then(serde_json::Value::as_u64)?;
            if high_water < confirmed_generation {
                return None;
            }
            Some(auth_lineage)
        }

        // Tracks if Sub-branch A2 verified a non-landing plain rewrite over a C5-validated
        // non-compound (potentially stale) legacy head on disk.
        let mut verified_plain_not_landed_legacy_lineage: Option<String> = None;

        // Branch A (C3): whenever an unknown rewrite outcome is pending, NEVER skip straight to
        // Branch B's `direct_match` (Gap B); decide via `read_native_reconcile()` behind
        // `flush_and_sync()` first.
        if let Some(pending) = self.state.native.timed_out_rewrite.clone() {
            let limit = self.native_timeouts().reload_read;
            let started = tokio::time::Instant::now();
            let read = match tokio::time::timeout(limit, self.persistence.read_native_reconcile())
                .await
            {
                Ok(Ok(Ok(read))) => read,
                Ok(Ok(Err(_))) => return,
                Ok(Err(_)) => {
                    tracing::warn!(
                        site = "reload_reconcile",
                        source = "reply_dropped",
                        elapsed_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        "native history persistence dropped its reply; native history stays failed closed"
                    );
                    self.record_native_refusal(
                        "reload_reconcile",
                        "reply_dropped",
                        Some(NativeUnavailable::Indeterminate),
                    );
                    return;
                }
                Err(_) => {
                    self.record_native_timeout("reload_reconcile", limit, started);
                    return;
                }
            };

            let intact = pending.before_boundary.as_ref().is_some_and(|expected| {
                self.state
                    .conversation
                    .get(..pending.before_len)
                    .and_then(|prefix| history_boundary(prefix).ok())
                    .as_ref()
                    == Some(expected)
            });

            match &pending.rewrite.write {
                // Sub-branch A1: Compound rewrite
                Some(write) => {
                    let landed = read.authority.as_deref() == Some(write.authority_bytes.as_ref());
                    if !landed {
                        self.state.native.timed_out_rewrite = None;
                    } else {
                        if !intact {
                            crate::persistence::native::DEFECT_LOG_COUNT
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            tracing::error!(
                                classification = "native_history_defect",
                                kind = pending.intent.kind,
                                "timed-out compound rewrite landed but memory's before prefix changed"
                            );
                            self.record_native_refusal(
                                "reload_reconcile",
                                "landed_compound_prefix_changed",
                                Some(NativeUnavailable::Indeterminate),
                            );
                            self.fail_native_known_bad(NativeUnavailable::Indeterminate, true);
                            return;
                        }
                        if self.state.native.lineage.as_deref()
                            != Some(write.commit.lineage.as_str())
                        {
                            return;
                        }
                        let Some(later) = self.state.conversation.get(pending.before_len..) else {
                            return;
                        };
                        let later = later.to_vec();
                        let img_digest = digest(&pending.rewrite.image_bytes);
                        let Some(kept) = matches_base_plus_tail(
                            &read.chat,
                            pending.rewrite.image_bytes.len(),
                            &img_digest,
                            &later,
                        ) else {
                            return;
                        };
                        self.install_native_checkpoint(Some(write.checkpoint.clone()));
                        self.raise_native_generation_floors();
                        for item in later.get(kept..).unwrap_or(&[]) {
                            self.persistence.persist_message(item);
                        }
                        let mut adopted = pending.after;
                        adopted.extend_from_slice(&later);
                        self.state.native.timed_out_rewrite = None;
                        self.state.native.reload_after_reject = false;
                        let latch_loaded = self
                            .load_persisted_native_content_latch("reload_read")
                            .await
                            .is_ok();
                        let cleared_unavailable = self
                            .try_auto_clear_unavailable("reload_reconcile", latch_loaded)
                            .await;
                        if matches!(
                            pending.intent.kind,
                            "image_strip" | "switch_projection" | "model_bound_strip"
                        ) {
                            self.invalidate_content_latch_digests_on_inplace_mutation();
                        }
                        let _ = self
                            .persist_native_content_latch_if_needed("reload_reconcile")
                            .await;
                        self.install_rewritten_conversation(
                            adopted,
                            pending.intent.compaction,
                            pending.intent.reseed,
                        );
                        self.finish_native_reload_post_steps(cleared_unavailable).await;
                        return;
                    }
                }
                // Sub-branch A2: Plain rewrite (no checkpoint or stale non-compound legacy head)
                None => {
                    let non_compound_authority_lineage: Option<String> =
                        match read.authority.as_deref() {
                            None => {
                                // C5 monotonicity: if this actor previously confirmed a generation,
                                // a missing authority file is a wipe/regression — fail closed.
                                if self.state.native.confirmed_generation > 0 {
                                    return;
                                }
                                None
                            }
                            Some(bytes) => {
                                let Some(auth_lineage) = parse_non_compound_legacy_head(
                                    bytes,
                                    self.state.native.lineage.as_deref(),
                                    self.state.native.confirmed_generation,
                                ) else {
                                    return;
                                };
                                Some(auth_lineage)
                            }
                        };
                    let img_len = pending.rewrite.image_bytes.len();
                    let img_digest = digest(&pending.rewrite.image_bytes);
                    let Ok(before_byte_len) = usize::try_from(pending.rewrite.before.byte_len)
                    else {
                        return;
                    };
                    let same_image = pending.rewrite.image_bytes.len() as u64
                        == pending.rewrite.before.byte_len
                        && img_digest == pending.rewrite.before.raw_digest;
                    if !intact {
                        let starts_with_image = read
                            .chat
                            .get(..img_len)
                            .is_some_and(|prefix| digest(prefix) == img_digest);
                        let starts_with_before = read.chat.get(..before_byte_len).is_some_and(
                            |prefix| digest(prefix) == pending.rewrite.before.raw_digest,
                        );
                        // `starts_with_before` only shadows `starts_with_image` when `image` is a
                        // prefix of `before` (`before_byte_len >= img_len`). When `before` is a
                        // strict prefix of `image` (`img_len > before_byte_len`, e.g.,
                        // IntegrityRepair), `starts_with_image` proves the rewrite landed.
                        if starts_with_image
                            && (same_image || img_len > before_byte_len || !starts_with_before)
                        {
                            crate::persistence::native::DEFECT_LOG_COUNT
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            tracing::error!(
                                classification = "native_history_defect",
                                kind = pending.intent.kind,
                                "timed-out plain rewrite landed but memory's before prefix changed"
                            );
                            self.record_native_refusal(
                                "reload_reconcile",
                                "landed_plain_prefix_changed",
                                Some(NativeUnavailable::Indeterminate),
                            );
                            self.fail_native_known_bad(NativeUnavailable::Indeterminate, true);
                            return;
                        }
                        // If no authority exists on disk, ensure disk chat actually matches
                        // memory's current conversation before dropping `timed_out_rewrite` into
                        // Branch B (since `!intact`, disk still holding stale `before` is also
                        // diverged from memory and must stay failed closed).
                        if non_compound_authority_lineage.is_none() {
                            let expected_now =
                                self.current_disk_before().map(|(_, before)| before);
                            let matches_now = expected_now.is_ok_and(|b| {
                                read.chat.len() as u64 == b.byte_len
                                    && digest(&read.chat) == b.raw_digest
                            });
                            if !matches_now {
                                return;
                            }
                        }
                        self.state.native.timed_out_rewrite = None;
                    } else {
                        let Some(later) = self.state.conversation.get(pending.before_len..) else {
                            return;
                        };
                        let later = later.to_vec();
                        let after_kept =
                            matches_base_plus_tail(&read.chat, img_len, &img_digest, &later);
                        let before_kept = matches_base_plus_tail(
                            &read.chat,
                            before_byte_len,
                            &pending.rewrite.before.raw_digest,
                            &later,
                        );
                        if let Some(kept) = after_kept
                            && (before_kept.is_none() || same_image)
                        {
                            // Landed plain rewrite: adopt + replay missing tail items.
                            for item in later.get(kept..).unwrap_or(&[]) {
                                self.persistence.persist_message(item);
                            }
                            let mut adopted = pending.after;
                            adopted.extend_from_slice(&later);
                            self.state.native.timed_out_rewrite = None;
                            self.state.native.reload_after_reject = false;
                            if let Some(auth_lineage) = non_compound_authority_lineage.as_ref() {
                                self.state.native.lineage.get_or_insert(auth_lineage.clone());
                            }
                            let latch_loaded = self
                                .load_persisted_native_content_latch("reload_read")
                                .await
                                .is_ok();
                            let cleared_unavailable = if non_compound_authority_lineage.is_some() {
                                // Disk holds a C5-validated stale legacy head that no longer
                                // describes chat: keep native closed as known-bad (preserving any
                                // earlier known-bad reason) while allowing plain rewrites.
                                self.record_native_refusal(
                                    "reload_reconcile",
                                    "landed_plain_stale_legacy_head",
                                    Some(NativeUnavailable::StaleHistory),
                                );
                                self.fail_native_known_bad(NativeUnavailable::StaleHistory, false);
                                false
                            } else {
                                self.try_auto_clear_unavailable("reload_reconcile", latch_loaded)
                                    .await
                            };
                            if matches!(
                                pending.intent.kind,
                                "image_strip" | "switch_projection" | "model_bound_strip"
                            ) {
                                self.invalidate_content_latch_digests_on_inplace_mutation();
                            }
                            let _ = self
                                .persist_native_content_latch_if_needed("reload_reconcile")
                                .await;
                            self.install_rewritten_conversation(
                                adopted,
                                pending.intent.compaction,
                                pending.intent.reseed,
                            );
                            self.finish_native_reload_post_steps(cleared_unavailable).await;
                            return;
                        } else if let Some(kept) = before_kept
                            && after_kept.is_none()
                        {
                            // Plain rewrite did not land: re-append any dropped tail items and
                            // fall through to Branch B.
                            for item in later.get(kept..).unwrap_or(&[]) {
                                self.persistence.persist_message(item);
                            }
                            self.state.native.timed_out_rewrite = None;
                            verified_plain_not_landed_legacy_lineage =
                                non_compound_authority_lineage;
                        } else {
                            // Ambiguous (e.g., prefix-of-before match) or divergent chat: fail closed.
                            return;
                        }
                    }
                }
            }
        }

        // Branch B: standard FIFO reload via `read_native_history()`.
        let limit = self.native_timeouts().reload_read;
        let started = tokio::time::Instant::now();
        let read = match tokio::time::timeout(limit, self.persistence.read_native_history()).await {
            Ok(Ok(Ok(read))) => read,
            Ok(Ok(Err(reason))) => {
                // When disk holds a same-lineage stale non-compound legacy head that no longer
                // describes `chat_history.jsonl`, `read_native_history()` returns `StaleHistory`.
                // Verify via Branch A's already-checked evidence or a FIFO `read_native_reconcile()`
                // that the head is non-compound, matches our lineage & generation floor, and disk's
                // chat matches memory's conversation; if so, latch known-bad `StaleHistory` and
                // clear `reload_after_reject` so plain compactions never wedge on `ReloadPending`
                // (while foreign-lineage, compound, regressed, or diverged disks stay failed closed).
                let mut latched_legacy = false;
                if reason == NativeUnavailable::StaleHistory {
                    let legacy_lineage = if let Some(auth_lineage) =
                        verified_plain_not_landed_legacy_lineage
                    {
                        Some(auth_lineage)
                    } else if let Ok(Ok(Ok(reconcile))) = tokio::time::timeout(
                        self.native_timeouts().reload_read,
                        self.persistence.read_native_reconcile(),
                    )
                    .await
                        && let Some(bytes) = reconcile.authority.as_deref()
                        && let Some(auth_lineage) = parse_non_compound_legacy_head(
                            bytes,
                            self.state.native.lineage.as_deref(),
                            self.state.native.confirmed_generation,
                        )
                        && let Ok((_, expected_before)) = self.current_disk_before()
                        && reconcile.chat.len() as u64 == expected_before.byte_len
                        && digest(&reconcile.chat) == expected_before.raw_digest
                    {
                        Some(auth_lineage)
                    } else {
                        None
                    };
                    if let Some(auth_lineage) = legacy_lineage {
                        self.state.native.lineage.get_or_insert(auth_lineage);
                        self.fail_native_known_bad(NativeUnavailable::StaleHistory, false);
                        // Formal G3-a: re-read any persisted content latch before clearing
                        // `reload_after_reject` so a boot sidecar read failure can never let
                        // manual `/compact` clear while a persisted cause is still retained.
                        // Keep `reload_after_reject` armed on transient/clearable sidecar I/O
                        // errors; permanent corrupt/unsupported sidecars already latched `Unknown`
                        // fail-closed and may clear `reload_after_reject` (matching Branch B).
                        let sidecar_outcome = self
                            .load_persisted_native_content_latch("reload_read")
                            .await;
                        if !matches!(sidecar_outcome, Err(err) if Self::is_clearable_io_reason(err))
                        {
                            self.state.native.reload_after_reject = false;
                            latched_legacy = true;
                        }
                        let _ = self
                            .persist_native_content_latch_if_needed("reload_read")
                            .await;
                    }
                }
                self.record_native_refusal(
                    "reload_read",
                    if latched_legacy {
                        "stale_legacy_head"
                    } else {
                        "read_error"
                    },
                    Some(reason),
                );
                return;
            }
            Ok(Err(_)) => {
                tracing::warn!(
                    site = "reload_read",
                    source = "reply_dropped",
                    elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "native history persistence dropped its reply; native history fails closed as Indeterminate"
                );
                self.record_native_refusal(
                    "reload_read",
                    "reply_dropped",
                    Some(NativeUnavailable::Indeterminate),
                );
                return;
            }
            Err(_) => {
                self.record_native_timeout("reload_read", limit, started);
                return;
            }
        };
        // C5: lineage must match when memory already established one (or be non-empty after
        // bootstrap timeout), and disk must not regress below `confirmed_generation`.
        if let Some(expected) = self.state.native.lineage.as_deref() {
            if expected != read.lineage {
                self.record_native_refusal(
                    "reload_read",
                    "lineage_mismatch",
                    Some(NativeUnavailable::StaleHistory),
                );
                return;
            }
        } else if read.lineage.is_empty() {
            self.record_native_refusal(
                "reload_read",
                "empty_lineage",
                Some(NativeUnavailable::StaleHistory),
            );
            return;
        }
        let disk_gen = read
            .checkpoint
            .as_ref()
            .map_or(0, |checkpoint| checkpoint.record.generation);
        if (read.checkpoint.is_none() && self.state.native.confirmed_generation > 0)
            || disk_gen < self.state.native.confirmed_generation
        {
            self.record_native_refusal(
                "reload_read",
                "generation_regressed",
                Some(NativeUnavailable::StaleHistory),
            );
            return;
        }
        if let Some(checkpoint) = &read.checkpoint
            && let Err(reason) = checkpoint.matches_history(&self.state.conversation)
        {
            self.record_native_refusal("reload_read", "history_mismatch", Some(reason));
            return;
        }
        // Install synced disk state even if `unavailable_clearable == false` (Gap A / C6),
        // then clear `unavailable` ONLY if `unavailable_clearable == true`.
        self.state.native.lineage = Some(read.lineage);
        self.install_native_checkpoint(read.checkpoint);
        self.raise_native_generation_floors();
        self.state.native.reload_after_reject = false;
        let latch_loaded = self
            .load_persisted_native_content_latch("reload_read")
            .await
            .is_ok();
        let cleared_unavailable = self
            .try_auto_clear_unavailable("reload_read", latch_loaded)
            .await;
        let _ = self
            .persist_native_content_latch_if_needed("reload_read")
            .await;
        self.finish_native_reload_post_steps(cleared_unavailable).await;
    }

    /// Formal G3-L2 condition (b): automatically clear a clearable `Indeterminate` latch only
    /// after durably removing any persisted sidecar (fail-closed: if sidecar removal fails or
    /// times out, leave memory latched and re-arm `reload_after_reject` so a later reload retries).
    async fn try_auto_clear_unavailable(&mut self, site: &'static str, latch_loaded: bool) -> bool {
        use crate::persistence::native::NativeContentLatchState;
        if !latch_loaded
            || !self.state.native.unavailable_clearable
            || !self
                .state
                .native
                .unavailable
                .is_some_and(Self::is_clearable_io_reason)
        {
            return false;
        }
        let needs_sidecar_clear = self.state.native.persisted_content_latch_present
            || self.state.native.persisted_content_latch_dirty
            || !matches!(self.state.native.content_latch, NativeContentLatchState::None);
        if needs_sidecar_clear && self.clear_persisted_native_content_latch(site).await.is_err() {
            self.state.native.reload_after_reject = true;
            return false;
        }
        self.state.native.unavailable = None;
        self.state.native.unavailable_clearable = false;
        self.state.native.content_latch = NativeContentLatchState::None;
        self.state.native.content_latch_prior_codex_digests.clear();
        self.state.native.last_timeout_site = None;
        self.state.native.persisted_content_latch_dirty = false;
        self.state.native.persisted_content_latch_present = false;
        true
    }

    async fn finish_native_reload_post_steps(&mut self, cleared_unavailable: bool) {
        if self.state.native.unavailable.is_some() {
            return;
        }
        if cleared_unavailable {
            // C4: after clearing a runtime `unavailable`, scan `pending_primary_keys()` and
            // enqueue any Pending primaries not owned by a live pending primary on this actor.
            // Decide strictly by actor-side ownership (`owner.primary_decision` /
            // `owner.primary_pending`), NEVER by `lease.is_unavailable()` (the shell's 6 s ack
            // timeout sets `lease.unavailable` even when the actor's 30 s capture succeeds).
            let orphans: Vec<_> = self
                .state
                .native
                .checkpoint
                .as_ref()
                .map(|checkpoint| checkpoint.pending_primary_keys())
                .unwrap_or_default()
                .into_iter()
                .filter(|(request, lease_ordinal, attempt)| {
                    let is_live_owned = self
                        .state
                        .native
                        .leases
                        .get(lease_ordinal)
                        .is_some_and(|owner| {
                            owner.primary_decision.is_none()
                                && owner.primary_pending.as_ref().is_some_and(|pending| {
                                    owner.capability.request() == request.as_str()
                                        && pending.attempt() == *attempt
                                })
                        });
                    !is_live_owned
                })
                .collect();
            for key in orphans {
                if !self.state.native.orphan_primaries.contains(&key) {
                    self.state.native.orphan_primaries.push(key);
                }
            }
        }
        if !self.state.native.orphan_primaries.is_empty() {
            self.apply_native_orphan_primary_rejects(false).await;
        }
        self.reconcile_rejected_primary_slices_from_disk(false).await;
        if !self.state.native.reload_after_reject {
            self.apply_native_load_cancels(false);
        }
    }

    async fn handle_command(&mut self, cmd: ChatStateCommand) {
        if !self.state.native.cancel_ack.is_empty() {
            self.settle_native_cancel_ack().await;
        }
        if self.state.native.reload_after_reject {
            self.reload_after_reject_timeout().await;
        }
        if !self.state.native.cancel_ack.is_empty() {
            self.settle_native_cancel_ack().await;
        }
        if self.state.native.pending_rewrite.is_some() {
            self.settle_native_rewrite().await;
        }
        match cmd {
            ChatStateCommand::ProjectNativeSwitchHistory {
                candidates,
                target_model,
                target_pin,
                route,
                reply,
            } => {
                // The unsettled-primary reconcile runs inside, after validation.
                let result = self
                    .project_native_switch_history(candidates, target_model, target_pin, route)
                    .await;
                let _ = reply.send(result);
            }
            ChatStateCommand::ReadNativeLoadedAuthority { reply } => {
                let _ = reply.send(self.state.native.loaded.clone());
            }
            ChatStateCommand::ReconcileNativeHistoryProjection { reply } => {
                let result = self.reconcile_native_projection().await;
                let _ = reply.send(result);
            }
            ChatStateCommand::NativeProjectionPending { reply } => {
                let _ = reply.send(self.state.native.pending_projection.is_some());
            }
            ChatStateCommand::LivePendingDiscoveryItems { before, reply } => {
                let items = match self.state.native.checkpoint.as_ref() {
                    Some(checkpoint) => {
                        let (indices, waiting_clients) = checkpoint.live_pending_view_protection();
                        if let Some(&first) = indices.first() {
                            self.state
                                .conversation
                                .iter()
                                .enumerate()
                                .skip(first)
                                .take_while(|(idx, _)| *idx < before)
                                .filter(|(idx, item)| {
                                    indices.binary_search(idx).is_ok()
                                        || match item {
                                            ConversationItem::Assistant(assistant) => {
                                                assistant.tool_calls.iter().any(|tc| {
                                                    waiting_clients
                                                        .iter()
                                                        .any(|id| id.as_str() == tc.id.as_ref())
                                                })
                                            }
                                            ConversationItem::ToolResult(result) => {
                                                waiting_clients.iter().any(|id| {
                                                    id.as_str() == result.tool_call_id.as_str()
                                                })
                                            }
                                            _ => false,
                                        }
                                })
                                .map(|(_, item)| item.clone())
                                .collect()
                        } else {
                            Vec::new()
                        }
                    }
                    None => Vec::new(),
                };
                let _ = reply.send(items);
            }
            ChatStateCommand::RegisterNativeHistoryOwner {
                key,
                lineage,
                request,
                target,
                owner_class,
                run_active,
                reply,
            } => {
                let result = self
                    .register_native_history_owner(
                        key,
                        lineage,
                        request,
                        target,
                        owner_class,
                        run_active,
                    )
                    .await;
                let _ = reply.send(result);
            }
            ChatStateCommand::CommitNativeHistoryProjection {
                preparation,
                request,
                route,
                reply,
            } => {
                self.reconcile_unsettled_if_queued().await;
                let result = self
                    .commit_native_history_projection(preparation, *request, route)
                    .await;
                let _ = reply.send(result);
            }

            // ═══ Mutations ═══
            ChatStateCommand::PushUserMessage { item } => {
                if !self.state.answer_window.is_empty() {
                    self.state
                        .deferred_pushes
                        .push_back(state::DeferredUserPush::PushUserMessage { item });
                } else {
                    self.reconcile_unsettled_if_queued().await;
                    self.push_user_message(item);
                }
            }
            ChatStateCommand::PushUserMessagesBatch { items } => {
                if !self.state.answer_window.is_empty() {
                    if !items.is_empty() {
                        self.state
                            .deferred_pushes
                            .push_back(state::DeferredUserPush::PushUserMessagesBatch { items });
                    }
                } else {
                    self.reconcile_unsettled_if_queued().await;
                    self.push_user_messages_batch(items);
                }
            }
            ChatStateCommand::PushUserMessagesBatchAndAck { items, reply } => {
                // Never defer an empty batch-ack: it is a fence (`interjection.rs:1406`).
                if !items.is_empty() && !self.state.answer_window.is_empty() {
                    self.state.deferred_pushes.push_back(
                        state::DeferredUserPush::PushUserMessagesBatchAndAck { items, reply },
                    );
                } else {
                    // An empty batch-ack fence carries no items: no reconcile.
                    if !items.is_empty() {
                        self.reconcile_unsettled_if_queued().await;
                    }
                    self.push_user_messages_batch(items);
                    let _ = reply.send(());
                }
            }
            ChatStateCommand::PushUserMessageAndAck { item, reply } => {
                if !self.state.answer_window.is_empty() {
                    self.state
                        .deferred_pushes
                        .push_back(state::DeferredUserPush::PushUserMessageAndAck { item, reply });
                } else {
                    self.reconcile_unsettled_if_queued().await;
                    self.push_user_message(item);
                    let _ = reply.send(());
                }
            }
            ChatStateCommand::AppendWorkingDirectorySwitchAndAck {
                content,
                cwd_generation,
                reply,
            } => {
                if !self.state.answer_window.is_empty() {
                    self.state.deferred_pushes.push_back(
                        state::DeferredUserPush::AppendWorkingDirectorySwitchAndAck {
                            content,
                            cwd_generation,
                            reply,
                        },
                    );
                } else {
                    self.reconcile_unsettled_if_queued().await;
                    self.handle_append_working_directory_switch_and_ack(
                        content,
                        cwd_generation,
                        reply,
                    )
                    .await;
                }
            }
            ChatStateCommand::BeginNativeCapture {
                lineage,
                request,
                turn,
                reply,
            } => {
                let result = self
                    .begin_native_capture(
                        lineage,
                        request,
                        turn,
                        None,
                        crate::persistence::native::NativePrimaryPublication::Legacy,
                    )
                    .map(|lease| crate::persistence::native::NativeCaptureReply {
                        lease: Some(lease),
                    });
                if let Err(Ok(mut abandoned)) = reply.send(result)
                    && let Some(lease) = abandoned.lease.take()
                {
                    lease.finish();
                    self.state.native.leases.remove(&lease.ordinal());
                }
            }
            ChatStateCommand::BeginNativeCaptureWithIdentity {
                lineage,
                request,
                turn,
                inputs,
                publication,
                reply,
            } => {
                let result = self
                    .begin_native_capture(lineage, request, turn, inputs, publication)
                    .map(|lease| crate::persistence::native::NativeCaptureReply {
                        lease: Some(lease),
                    });
                if let Err(Ok(mut abandoned)) = reply.send(result)
                    && let Some(lease) = abandoned.lease.take()
                {
                    lease.finish();
                    self.state.native.leases.remove(&lease.ordinal());
                }
            }
            ChatStateCommand::AdmitQualificationReceipt {
                request,
                lease,
                receipt,
                reply,
            } => {
                let result = self.admit_qualification_receipt(&request, &lease, receipt);
                let _ = reply.send(result);
            }
            ChatStateCommand::AdmitProducingOrigin {
                request,
                lease,
                origin,
                reply,
            } => {
                let result = self.admit_producing_origin(&request, &lease, origin);
                let _ = reply.send(result);
            }
            ChatStateCommand::AppendNativeEvidence {
                request,
                lease,
                event,
                reply,
            } => {
                let result = self.append_native_evidence(request, lease, event).await;
                let _ = reply.send(result);
            }
            ChatStateCommand::ResolveNativePrimary {
                lease,
                decision,
                reply,
            } => {
                let result = self.resolve_native_primary(lease, decision).await;
                let _ = reply.send(result);
            }
            ChatStateCommand::NativePrimaryCaptureStatus {
                lease,
                expects_primary,
                reply,
            } => {
                let result = self.native_primary_capture_status(&lease, expects_primary);
                let _ = reply.send(result);
            }
            ChatStateCommand::SettleNativePrimaryCommit {
                lease,
                expects_primary,
                reply,
            } => {
                let result = self
                    .settle_native_primary_commit(&lease, expects_primary)
                    .await;
                let _ = reply.send(result);
            }
            ChatStateCommand::NativeSourceUnretained { reply } => {
                let blocked = self
                    .state
                    .native
                    .leases
                    .values()
                    .any(|lease| !lease.pending.is_empty());
                let _ = reply.send(blocked);
            }
            ChatStateCommand::DivergeNativeCheckpointFromDisk { reply } => {
                let diverged = self.diverge_native_checkpoint_from_disk();
                let _ = reply.send(diverged);
            }
            ChatStateCommand::LandTimedOutNativeWrite { reply } => {
                let result = self.land_timed_out_native_write().await;
                let _ = reply.send(result);
            }
            ChatStateCommand::SeedNativeWaitingClient { client_id, reply } => {
                let seeded = self.seed_native_waiting_client(client_id);
                let _ = reply.send(seeded);
            }
            ChatStateCommand::ReloadNativeHistoryFromDisk { reply } => {
                let result = self.reload_native_history_from_disk().await;
                let _ = reply.send(result);
            }
            ChatStateCommand::RecoverNativeHistoryAfterManualCompact { reply } => {
                let result = self.recover_native_history_after_manual_compact().await;
                let _ = reply.send(result);
            }
            ChatStateCommand::ReadNativeHistory { reply } => {
                let result = self.read_native_history_result();
                let _ = reply.send(result);
            }
            ChatStateCommand::ReadNativeHistoryWithEpoch { reply } => {
                let result = self.read_native_history_result();
                let _ = reply.send((result, self.state.native.unavailable_epoch));
            }
            ChatStateCommand::PushUserMessageWithRepairReason { item, reason } => {
                if !self.state.answer_window.is_empty() {
                    self.state.deferred_pushes.push_back(
                        state::DeferredUserPush::PushUserMessageWithRepairReason { item, reason },
                    );
                } else {
                    self.reconcile_unsettled_if_queued().await;
                    self.push_user_message_with_repair_reason(item, reason);
                }
            }
            ChatStateCommand::PushAssistantResponse { item } => {
                self.push_message(item);
            }
            ChatStateCommand::PushToolResult { item } => {
                let was_open = !self.state.answer_window.is_empty();
                self.push_tool_result(item);
                if was_open && self.state.answer_window.is_empty() {
                    self.flush_deferred_pushes().await;
                }
            }
            ChatStateCommand::PushModelOutput { item } => {
                let was_open = !self.state.answer_window.is_empty();
                self.push_model_output(item);
                if was_open && self.state.answer_window.is_empty() {
                    self.flush_deferred_pushes().await;
                }
            }
            ChatStateCommand::PushUnreportedModelOutput { item } => {
                let was_open = !self.state.answer_window.is_empty();
                self.push_unreported_model_output(item);
                if was_open && self.state.answer_window.is_empty() {
                    self.flush_deferred_pushes().await;
                }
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
                self.state.native.install_generation =
                    self.state.native.install_generation.saturating_add(1);
                self.state.credentials = binding.credentials;
                self.clear_pending_projection_if_messages_client();
                let _ = reply.send(());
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
                    self.state.native.install_generation =
                        self.state.native.install_generation.saturating_add(1);
                    self.state.credentials = binding.credentials;
                    self.clear_pending_projection_if_messages_client();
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
                self.state.native.install_generation =
                    self.state.native.install_generation.saturating_add(1);
                self.clear_pending_projection_if_messages_client();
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
                self.replace_history_releasing_answer_window(
                    AnswerWindowReleaseMode::Overwrite,
                    |this| {
                        this.replace_conversation(items, is_compaction);
                    },
                )
                .await;
            }
            ChatStateCommand::ReplaceConversationGuarded { items } => {
                self.replace_history_releasing_answer_window(
                    AnswerWindowReleaseMode::Overwrite,
                    |this| {
                        this.replace_conversation_guarded(items);
                    },
                )
                .await;
            }
            ChatStateCommand::ReplaceConversationGuardedAcked { items, reply } => {
                self.replace_history_releasing_answer_window(
                    AnswerWindowReleaseMode::Overwrite,
                    |this| {
                        this.replace_conversation_guarded(items);
                    },
                )
                .await;
                let installed = if self.state.native.pending_rewrite.is_some() {
                    self.settle_native_rewrite().await
                } else {
                    true
                };
                let _ = reply.send(installed);
            }
            ChatStateCommand::ReplaceConversationForCompactionAcked {
                mut items,
                snapshot,
                reply,
            } => {
                // Fast-path prefix check before touching `answer_window`: a stale
                // compaction (`PrefixChanged`) does not replace history and must not
                // prematurely close an active turn's window.
                if !snapshot.is_prefix_of(&self.state.conversation) {
                    let _ = reply.send(crate::CompactionInstall::PrefixChanged);
                    return;
                }
                let open_before = self.state.answer_window.clone();
                let matched = self
                    .replace_history_releasing_answer_window(
                        AnswerWindowReleaseMode::TransformExisting,
                        |this| {
                            // kp-compact-race: the replace's base is the conversation at this
                            // command, so anything processed since the retention read (including
                            // C11 repairs and flushed deferred pushes) is inside the base. Carry
                            // that window into the image here, for the settling and plain paths alike.
                            if !this.carry_window_after_snapshot(&mut items, &snapshot) {
                                return false;
                            }
                            if !open_before.is_empty() {
                                // Backstop for settling-storage non-tail repairs where
                                // `repair_dangling_client_discovery_only_for` queued a rewrite intent
                                // instead of mutating memory in place before `carry_window_after_snapshot`.
                                xai_grok_sampling_types::repair_dangling_client_discovery_calls_for(
                                    &mut items,
                                    &open_before,
                                );
                            }
                            this.replace_conversation(items, true);
                            true
                        },
                    )
                    .await;
                if !matched {
                    let _ = reply.send(crate::CompactionInstall::PrefixChanged);
                    return;
                }
                let outcome = if self.state.native.pending_rewrite.is_some() {
                    match self.settle_native_rewrite_detailed().await {
                        Ok(()) => crate::CompactionInstall::Installed,
                        Err(refusal) => crate::CompactionInstall::NotAcked(refusal),
                    }
                } else {
                    crate::CompactionInstall::Installed
                };
                let _ = reply.send(outcome);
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
                } else if dry_run {
                    Ok(self.repair_history(true))
                } else {
                    Ok(self
                        .replace_history_releasing_answer_window(
                            AnswerWindowReleaseMode::TransformExisting,
                            |this| this.repair_history(false),
                        )
                        .await)
                };
                let _ = reply.send(result);
            }
            // kp-wedge item 6 (formal's strip addendum, lab 76b4b59): with a settling storage
            // each strip-flavor writer is a rewrite intent and the reply waits for its settle
            // in-actor, like ReplaceConversationForCompactionAcked above.
            ChatStateCommand::StripConversationImages { urls, reply } => {
                let strip = self.strip_conversation_images(&urls);
                self.reply_strip(strip, reply).await;
            }
            ChatStateCommand::StripModelBoundHistory { reply } => {
                let strip = self.strip_model_bound_history();
                self.reply_strip(strip, reply).await;
            }
            ChatStateCommand::ProjectSwitchHistory {
                target_model,
                target_pin,
                route,
                reply,
            } => {
                let strip = self
                    .replace_history_releasing_answer_window(
                        AnswerWindowReleaseMode::TransformExisting,
                        |this| {
                            this.project_switch_history(&target_model, target_pin.as_deref(), &route)
                        },
                    )
                    .await;
                self.reply_strip(strip, reply).await;
            }
            ChatStateCommand::RewriteHistoryAcked { reply } => {
                if self.rewrites_settle() {
                    let outcome = if self.settle_history_rewrite_acked().await {
                        crate::StripOutcome::Applied { stripped: 0 }
                    } else {
                        crate::StripOutcome::WriteFailed { stripped: 0 }
                    };
                    let _ = reply.send(outcome);
                } else {
                    self.state.native.loaded_pin = None; // kp-wedge item 1: a whole-file write
                    self.state.native.load_disk_baseline = None;
                    let ack_rx = self
                        .persistence
                        .replace_history_for_strip_and_ack(&self.state.conversation);
                    self.reply_strip(Some((0, mutations::StripAck::Disk(ack_rx))), reply)
                        .await;
                }
            }
            ChatStateCommand::ReplaceSystemHead { prompt, reply } => {
                let changed = self.replace_system_head(&prompt);
                let _ = reply.send(changed);
            }
            ChatStateCommand::ReplaceSystemHeadGuarded { prompt, reply } => {
                let changed = self.replace_system_head_guarded(&prompt);
                if self.state.native.pending_rewrite.is_some() {
                    self.settle_native_rewrite().await;
                }
                let _ = reply.send(changed);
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
                self.replace_history_releasing_answer_window(
                    AnswerWindowReleaseMode::Overwrite,
                    |this| {
                        this.restore_snapshot(*snapshot);
                    },
                )
                .await;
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
                // Formal xcheck A: reconcile, then repair, then clear, then flush.
                if !self.state.native.unsettled_primary_commits.is_empty() {
                    let _ = self.reconcile_unsettled_primary_commits().await;
                }
                self.repair_dangling_after_harness_halt(class, answers);
                self.state.answer_window.clear();
                self.flush_deferred_pushes().await;
            }
            ChatStateCommand::PopStrandedContinueReminder => {
                self.pop_stranded_continue_reminder();
            }
            ChatStateCommand::ReleaseAnswerWindow { call_ids } => {
                // F1 scoped release: close ONLY the call_ids this turn opened that are
                // still open in `answer_window`. A late drop guard from an aborted earlier
                // turn whose calls were already closed must never touch a subsequent turn's
                // live call or flush its deferred pushes.
                let matched: std::collections::BTreeSet<String> = call_ids
                    .into_iter()
                    .filter(|cid| self.state.answer_window.contains(cid))
                    .collect();
                if !matched.is_empty() {
                    self.repair_dangling_client_discovery_only_for(&matched);
                    for cid in &matched {
                        self.state.answer_window.remove(cid);
                    }
                    if self.state.answer_window.is_empty() {
                        self.flush_deferred_pushes().await;
                    }
                }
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
                // Formal xcheck A: reconcile before ensure_conversation_integrity.
                if !self.state.native.unsettled_primary_commits.is_empty() {
                    let _ = self.reconcile_unsettled_primary_commits().await;
                }
                self.ensure_conversation_integrity();
                self.state.answer_window.clear();
                self.flush_deferred_pushes().await;
                let request = self
                    .build_conversation_request(
                        tool_definitions,
                        memory_reminder,
                        persist_memory_reminder,
                        trace,
                        conv_id,
                        req_id,
                        NativeBuildCapture::Legacy,
                    )
                    .request;
                let _ = reply.send(request);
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
            ChatStateCommand::GetBootstrapReconciledConversation { reply } => {
                let reconciled = self
                    .state
                    .native
                    .rejected_primary_slice_reconciled
                    .then(|| self.state.conversation.clone());
                let _ = reply.send(reconciled);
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
            ChatStateCommand::ApplyTurnRequestPruning { items, reply } => {
                let _ = reply.send(self.prune_items_for_turn_request(items));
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
                let mode = if target_prompt_index < self.state.prompt_index {
                    AnswerWindowReleaseMode::Overwrite
                } else {
                    AnswerWindowReleaseMode::TransformExisting
                };
                self.replace_history_releasing_answer_window(mode, |this| {
                    this.truncate_to_prompt_index(target_prompt_index);
                })
                .await;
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
        let _ = self
            .persist_native_content_latch_if_needed("handle_command")
            .await;
    }
}

impl ChatStateActor {
    fn diverge_native_checkpoint_from_disk(&mut self) -> bool {
        let Some(slot) = self.state.native.checkpoint.as_mut() else {
            return false;
        };
        let checkpoint = std::sync::Arc::make_mut(slot);
        if checkpoint.record.generation == 0 {
            checkpoint.record.generation = 1;
        }
        checkpoint.authority_digest = None;
        let mut bytes = checkpoint.bytes.to_vec();
        bytes.push(0xff);
        checkpoint.bytes = bytes.into();
        true
    }

    /// Persist one successor generation and leave memory where it is.
    /// A late ack: disk moves, the authority digest in memory stays `Some`.
    async fn land_timed_out_native_write(&mut self) -> Result<(), String> {
        use crate::persistence::native::{NativeAppendAck, NativeWrite, digest};
        let current = self
            .state
            .native
            .checkpoint
            .clone()
            .ok_or_else(|| "no native checkpoint".to_owned())?;
        if current.record.generation == 0 {
            return Err("checkpoint generation is 0".to_owned());
        }
        if current.authority_digest.is_none() {
            return Err("authority digest is unset; this stimulus must not clear it".to_owned());
        }
        let digest_before = current.authority_digest.clone();
        let bytes_before = current.bytes.clone();
        let generation_before = current.record.generation;
        let successor = current
            .successor_generation()
            .map_err(|reason| format!("successor generation refused: {reason:?}"))?;
        let expected_generation = successor.record.generation;
        let expected_digest = digest(&successor.bytes);
        let write = NativeWrite {
            previous_generation: generation_before,
            transaction: format!("late-ack:{expected_generation}"),
            checkpoint: std::sync::Arc::new(successor),
        };
        let ack = self
            .persistence
            .persist_native_checkpoint_and_ack(
                write,
                crate::persistence::native::NativePendingProtection::default(),
            )
            .await
            .map_err(|_| "native generation persist reply dropped".to_owned())?
            .map_err(|reason| format!("native generation persist refused: {reason:?}"))?;
        match ack {
            NativeAppendAck::Applied {
                generation,
                digest: got,
            } if generation == expected_generation && got == expected_digest => {}
            other => return Err(format!("unexpected native generation ack: {other:?}")),
        }
        let still = self
            .state
            .native
            .checkpoint
            .as_ref()
            .ok_or_else(|| "timed-out write dropped the checkpoint".to_owned())?;
        if still.authority_digest != digest_before
            || still.bytes != bytes_before
            || still.record.generation != generation_before
        {
            return Err("timed-out write mutated the in-memory checkpoint".to_owned());
        }
        Ok(())
    }

    /// Point the in-memory checkpoint at one waiting client so the native
    /// handoff can see a live exchange. Disk is left alone. Production turns
    /// do not call this.
    fn seed_native_waiting_client(&mut self, client_id: String) -> bool {
        use xai_grok_sampling_types::conversation::native_search_history::{
            NativeBlobRef, NativeGroupRecord, NativeProducingBinding, NativeSourceCoordinate,
            NativeWaitingClient,
        };
        let Some(slot) = self.state.native.checkpoint.as_mut() else {
            return false;
        };
        let checkpoint = std::sync::Arc::make_mut(slot);
        if checkpoint.source.producing_bindings.is_empty() {
            let request = checkpoint
                .source
                .responses
                .last()
                .map(|response| response.request.clone())
                .unwrap_or_else(|| "seed-request".to_owned());
            checkpoint
                .source
                .producing_bindings
                .push(NativeProducingBinding {
                    request,
                    generation: None,
                    origin: serde_json::json!({
                        "status": "Unknown",
                        "reason": "test seed"
                    }),
                    receipt: None,
                    origin_ref: NativeBlobRef {
                        kind: "producing_binding".to_owned(),
                        byte_len: 1,
                        digest: "seed".to_owned(),
                    },
                });
        }
        let Some(origin) = checkpoint.source.producing_bindings.last().cloned() else {
            return false;
        };
        checkpoint
            .ledger
            .lifecycle
            .exchanges
            .insert(origin.request.clone(), "LiveBound".to_owned());
        checkpoint.ledger.groups.push(NativeGroupRecord {
            key: "seed-waiting".to_owned(),
            family: "client".to_owned(),
            execution: "client".to_owned(),
            origin_ref: origin.origin_ref.clone(),
            validated_join: None,
            keyless_server_fifo: false,
            members: Vec::new(),
            duplicate_observations: Vec::new(),
            state: "LivePending".to_owned(),
        });
        checkpoint
            .ledger
            .lifecycle
            .waiting_clients
            .push(NativeWaitingClient {
                client_id,
                source: NativeSourceCoordinate {
                    lineage: checkpoint.source.lineage.clone(),
                    producing_binding: origin.request.clone(),
                    turn: 1,
                    item: 0,
                    response: 0,
                    block: 0,
                    submember: None,
                    occurrence: 0,
                },
                result: None,
                delivery: "Waiting".to_owned(),
            });
        true
    }

    async fn reload_native_history_from_disk(
        &mut self,
    ) -> Result<
        bool,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        if self.state.native.reload_after_reject {
            self.record_native_refusal(
                "reload_disk",
                "reload_pending",
                Some(NativeUnavailable::Indeterminate),
            );
            return Err(NativeUnavailable::Indeterminate);
        }
        let reply = self.persistence.read_native_history();
        let read = self
            .await_native_reply("reload_read", self.native_timeouts().reload_read, reply)
            .await?;
        // C5: never adopt a foreign/empty lineage, a regressed generation, or an invalid checkpoint.
        if let Some(expected) = self.state.native.lineage.as_deref() {
            if expected != read.lineage {
                self.record_native_refusal(
                    "reload_disk",
                    "lineage_mismatch",
                    Some(NativeUnavailable::StaleHistory),
                );
                return Err(NativeUnavailable::StaleHistory);
            }
        } else if read.lineage.is_empty() {
            self.record_native_refusal(
                "reload_disk",
                "empty_lineage",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        let disk_gen = read
            .checkpoint
            .as_ref()
            .map_or(0, |checkpoint| checkpoint.record.generation);
        if (read.checkpoint.is_none() && self.state.native.confirmed_generation > 0)
            || disk_gen < self.state.native.confirmed_generation
        {
            self.record_native_refusal(
                "reload_disk",
                "generation_regressed",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        match read.checkpoint {
            Some(checkpoint) => {
                if let Err(reason) = checkpoint.validate() {
                    self.record_native_refusal("reload_disk", "checkpoint_invalid", Some(reason));
                    return Err(reason);
                }
                self.state.native.lineage = Some(read.lineage);
                self.install_native_checkpoint(Some(checkpoint));
                self.raise_native_generation_floors();
                self.load_persisted_native_content_latch("reload_disk").await?;
                let _ = self
                    .persist_native_content_latch_if_needed("reload_disk")
                    .await;
                self.reconcile_rejected_primary_slices_from_disk(false).await;
                Ok(true)
            }
            None => {
                self.load_persisted_native_content_latch("reload_disk").await?;
                Ok(false)
            }
        }
    }

    /// Policy classification for `recover_native_history_after_manual_compact`:
    /// splits all 16 `NativeUnavailable` variants exhaustively (no wildcard arm) into:
    /// - `DiskRelation`: storage I/O or disk-vs-memory relation; cleared by a clean verified
    ///   manual compaction proving disk == memory.
    /// - `Content`: response/turn content, identity, schema version, or non-resettable store
    ///   limits; cleared by manual `/compact` ONLY when every latched turn/response cause is
    ///   recorded and proven absent from both the post-compaction conversation and retained
    ///   native checkpoint sources.
    pub(crate) const fn manual_compact_recovery_class(
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    ) -> ManualCompactRecoveryClass {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        match reason {
            NativeUnavailable::Indeterminate
            | NativeUnavailable::Persistence
            | NativeUnavailable::StaleHistory
            | NativeUnavailable::StaleHistoryRace
            | NativeUnavailable::StaleHistoryDurable
            | NativeUnavailable::BackupNotDurable => ManualCompactRecoveryClass::DiskRelation,
            NativeUnavailable::ConflictingObservation
            | NativeUnavailable::Fidelity
            | NativeUnavailable::InvalidReference
            | NativeUnavailable::UnsafeContent
            | NativeUnavailable::UnknownIdentity
            | NativeUnavailable::Incomplete
            | NativeUnavailable::Failed
            | NativeUnavailable::Cancelled
            | NativeUnavailable::UnsupportedVersion
            | NativeUnavailable::Capacity => ManualCompactRecoveryClass::Content,
        }
    }

    /// Policy gate: whether `reason` clears unconditionally on a verified disk-equals-memory
    /// manual `/compact` without requiring a retention-absence proof (`DiskRelation` class).
    ///
    /// Delegates to `Self::manual_compact_recovery_class` so policy lives in one named place.
    pub(crate) const fn manual_compact_recovery_may_clear(
        reason: xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    ) -> bool {
        matches!(
            Self::manual_compact_recovery_class(reason),
            ManualCompactRecoveryClass::DiskRelation
        )
    }

    /// Verify that every recorded `Content`-class latch cause is no longer retained anywhere
    /// compaction keeps items or native checkpoint sources:
    /// 1. `self.state.conversation` (covers `recent_messages`, live pending Discovery,
    ///    post-snapshot carried items, and verbatim remote v2 retained items).
    /// 2. Opaque remote v2 provider compaction output (`CodexRawInput` of type `"compaction"` or
    ///    `"context_compaction"`), which cannot be inspected to rule out retention.
    /// 3. `checkpoint` (covers compound rewrite sources, including `SourceOnly` links in
    ///    `ledger.accounting`, `source.producing_bindings`, `source.responses`,
    ///    `source.ordered_blocks`, `ledger.observations`, `ledger.groups`, `ledger.usage`,
    ///    `ledger.lifecycle`, and `active.view_links`).
    fn check_content_latch_causes_cleared(
        &self,
        checkpoint: Option<&crate::persistence::native::NativeCheckpoint>,
    ) -> Result<(), &'static str> {
        use crate::persistence::native::{NativeContentLatchState, history_boundary};
        let NativeContentLatchState::Causes(causes) = &self.state.native.content_latch else {
            return Err("cause_unknown");
        };
        if causes.is_empty() {
            return Err("cause_unknown");
        }
        let mut live_digests = std::collections::HashSet::with_capacity(self.state.conversation.len());
        let mut live_call_ids = std::collections::HashSet::new();
        for item in &self.state.conversation {
            let Ok(boundary) = history_boundary(std::slice::from_ref(item)) else {
                return Err("cause_unknown");
            };
            if let ConversationItem::BackendToolCall(backend) = item
                && matches!(
                    &backend.kind,
                    xai_grok_sampling_types::BackendToolKind::CodexRawInput(_)
                )
            {
                // Formal Ruling 3 narrowing: remote v2 compaction wraps retained provider items in
                // opaque `CodexRawInput` JSON. Permit a `CodexRawInput` item ONLY when its exact
                // `history_boundary` digest was recorded as already present in `conversation`
                // BEFORE EVERY active latched cause's capture lease began (`begin_native_capture`).
                // Any `CodexRawInput` added at or after a latched turn, mutated, or whose order
                // relative to any cause cannot be proven fails closed (`cause_unknown`).
                let proven_prior_to_all = causes.iter().all(|cause| {
                    self.state
                        .native
                        .content_latch_prior_codex_digests
                        .get(&(cause.request.clone(), cause.lease, cause.turn))
                        .is_some_and(|prior| prior.contains(&boundary.digest))
                });
                if !proven_prior_to_all {
                    return Err("cause_unknown");
                }
            }
            live_digests.insert(boundary.digest);
            match item {
                ConversationItem::Discovery { item } => {
                    if let Some(id) = item.call_id()
                        && !id.is_empty()
                    {
                        live_call_ids.insert(id.to_owned());
                    }
                }
                ConversationItem::Assistant(assistant) => {
                    for call in &assistant.tool_calls {
                        if !call.id.is_empty() {
                            live_call_ids.insert(call.id.to_string());
                        }
                    }
                }
                ConversationItem::ToolResult(result) => {
                    if !result.tool_call_id.is_empty() {
                        live_call_ids.insert(result.tool_call_id.clone());
                    }
                }
                ConversationItem::System(_)
                | ConversationItem::User(_)
                | ConversationItem::BackendToolCall(_)
                | ConversationItem::Reasoning(_) => {}
            }
        }
        for cause in causes {
            if cause.request.is_empty() || cause.item_digests.is_empty() {
                return Err("cause_unknown");
            }
            if cause
                .item_digests
                .iter()
                .any(|digest| live_digests.contains(digest))
            {
                return Err("cause_retained");
            }
            if cause
                .call_ids
                .iter()
                .any(|id| live_call_ids.contains(id))
            {
                return Err("cause_retained");
            }
            if let Some(cp) = checkpoint {
                let req = cause.request.as_str();
                let in_checkpoint = cp
                    .source
                    .producing_bindings
                    .iter()
                    .any(|b| b.request == req)
                    || cp.source.responses.iter().any(|r| r.request == req)
                    || cp
                        .source
                        .ordered_blocks
                        .iter()
                        .any(|b| b.coordinates.producing_binding == req)
                    || cp.ledger.observations.iter().any(|o| o.request == req)
                    || cp.ledger.accounting.iter().any(|link| {
                        link.source.producing_binding == req
                            || link
                                .view_digest
                                .as_deref()
                                .is_some_and(|d| cause.item_digests.contains(d))
                    })
                    || cp.ledger.groups.iter().any(|group| {
                        group
                            .members
                            .iter()
                            .any(|member| member.producing_binding == req)
                            || group
                                .validated_join
                                .as_deref()
                                .is_some_and(|id| cause.call_ids.contains(id))
                    })
                    || cp.ledger.usage.iter().any(|u| u.request == req)
                    || cp.ledger.lifecycle.exchanges.contains_key(req)
                    || cp.ledger.lifecycle.waiting_clients.iter().any(|w| {
                        w.source.producing_binding == req || cause.call_ids.contains(&w.client_id)
                    })
                    || cp.active.view_links.iter().any(|link| {
                        link.source.producing_binding == req
                            || link
                                .view_digest
                                .as_deref()
                                .is_some_and(|d| cause.item_digests.contains(d))
                    });
                if in_checkpoint {
                    return Err("cause_retained");
                }
            }
        }
        Ok(())
    }

    async fn recover_native_history_after_manual_compact(
        &mut self,
    ) -> Result<
        Option<xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use crate::persistence::native::NativeContentLatchState;
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let Some(previous) = self.state.native.unavailable else {
            return Ok(None);
        };
        let needs_content_check = !Self::manual_compact_recovery_may_clear(previous)
            || !matches!(self.state.native.content_latch, NativeContentLatchState::None);
        if needs_content_check
            && !matches!(
                &self.state.native.content_latch,
                NativeContentLatchState::Causes(causes) if !causes.is_empty()
            )
        {
            self.record_native_refusal(
                "manual_compact_recover",
                "cause_unknown",
                Some(previous),
            );
            return Err(previous);
        }
        if self.state.native.reload_after_reject
            || self.state.native.pending_projection.is_some()
            || self.state.native.timed_out_rewrite.is_some()
            || self.state.native.pending_rewrite.is_some()
            || !self.state.native.cancel_ack.is_empty()
            || !self.state.native.unsettled_primary_commits.is_empty()
        {
            self.record_native_refusal(
                "manual_compact_recover",
                "pending_state",
                Some(NativeUnavailable::Indeterminate),
            );
            return Err(NativeUnavailable::Indeterminate);
        }
        if self.state.native.leases.values().any(|lease| {
            !lease.pending.is_empty()
                || lease.primary_pending.is_some()
                || lease.unsettled_primary_commit.is_some()
                || !lease.capability.is_finished()
        }) {
            self.record_native_refusal(
                "manual_compact_recover",
                "pending_lease_evidence",
                Some(NativeUnavailable::Indeterminate),
            );
            return Err(NativeUnavailable::Indeterminate);
        }
        let reply = self.persistence.read_native_history();
        let read = self
            .await_native_reply(
                "manual_compact_recover_read",
                self.native_timeouts().reload_read,
                reply,
            )
            .await?;
        if let Some(expected) = self.state.native.lineage.as_deref() {
            if expected != read.lineage {
                self.record_native_refusal(
                    "manual_compact_recover",
                    "lineage_mismatch",
                    Some(NativeUnavailable::StaleHistory),
                );
                return Err(NativeUnavailable::StaleHistory);
            }
        } else if read.lineage.is_empty() {
            self.record_native_refusal(
                "manual_compact_recover",
                "empty_lineage",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        let disk_gen = read
            .checkpoint
            .as_ref()
            .map_or(0, |checkpoint| checkpoint.record.generation);
        if (read.checkpoint.is_none() && self.state.native.confirmed_generation > 0)
            || disk_gen < self.state.native.confirmed_generation
        {
            self.record_native_refusal(
                "manual_compact_recover",
                "generation_regressed",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        if let Some(checkpoint) = &read.checkpoint {
            if let Err(reason) = checkpoint.validate() {
                self.record_native_refusal(
                    "manual_compact_recover",
                    "checkpoint_invalid",
                    Some(reason),
                );
                return Err(reason);
            }
            if let Err(reason) = checkpoint.matches_history(&self.state.conversation) {
                self.record_native_refusal(
                    "manual_compact_recover",
                    "history_mismatch",
                    Some(reason),
                );
                return Err(reason);
            }
        }
        // Positively verify on-disk chat history bytes/digest equal memory (and when disk has no
        // checkpoint, that no authority file is present) before clearing any latch.
        let reconcile_reply = self.persistence.read_native_reconcile();
        let reconcile = self
            .await_native_reply(
                "manual_compact_recover_reconcile",
                self.native_timeouts().reload_read,
                reconcile_reply,
            )
            .await?;
        if read.checkpoint.is_none() && reconcile.authority.is_some() {
            self.record_native_refusal(
                "manual_compact_recover",
                "authority_present",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        let expected = match crate::persistence::native::canonical_before(&self.state.conversation)
        {
            Ok(expected) => expected,
            Err(reason) => {
                self.record_native_refusal(
                    "manual_compact_recover",
                    "history_mismatch",
                    Some(reason),
                );
                return Err(reason);
            }
        };
        if reconcile.chat.len() as u64 != expected.byte_len
            || crate::persistence::native::digest(&reconcile.chat) != expected.raw_digest
        {
            self.record_native_refusal(
                "manual_compact_recover",
                "history_mismatch",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        if needs_content_check
            && let Err(branch) =
                self.check_content_latch_causes_cleared(read.checkpoint.as_deref())
        {
            self.record_native_refusal("manual_compact_recover", branch, Some(previous));
            return Err(previous);
        }
        let epoch_before_floors = self.state.native.unavailable_epoch;
        self.state.native.lineage = Some(read.lineage);
        self.install_native_checkpoint(read.checkpoint);
        let floors_ok = self.raise_native_generation_floors();
        // Formal L1: if raising generation floors overflowed (`Capacity`), leave the newly-derived
        // `Capacity` latch in place and refuse recovery rather than clearing it unconditionally.
        if !floors_ok || self.state.native.unavailable_epoch != epoch_before_floors {
            self.state.native.unavailable = Some(NativeUnavailable::Capacity);
            self.state.native.unavailable_clearable = false;
            self.state.native.content_latch = NativeContentLatchState::Unknown;
            self.state.native.content_latch_prior_codex_digests.clear();
            self.state.native.persisted_content_latch_dirty = true;
            let _ = self
                .persist_native_content_latch_if_needed("manual_compact_recover")
                .await;
            self.record_native_refusal(
                "manual_compact_recover",
                "generation_floor_overflow",
                Some(NativeUnavailable::Capacity),
            );
            return Err(NativeUnavailable::Capacity);
        }
        if needs_content_check || self.state.native.persisted_content_latch_present {
            self.clear_persisted_native_content_latch("manual_compact_recover")
                .await?;
        }
        self.state.native.unavailable = None;
        self.state.native.unavailable_clearable = false;
        self.state.native.content_latch = NativeContentLatchState::None;
        self.state.native.content_latch_prior_codex_digests.clear();
        self.state.native.last_timeout_site = None;
        self.finish_native_reload_post_steps(true).await;
        Ok(Some(previous))
    }

    fn has_pending_rejected_discovery_slice(&self) -> bool {
        self.state.native.deferred_dangling_rejected_slice
            || (self
                .state
                .conversation
                .iter()
                .any(|item| matches!(item, ConversationItem::Discovery { .. }))
                && self.state.native.checkpoint.as_ref().is_some_and(|cp| {
                    cp.rejected_primary_slice_candidates()
                        .is_ok_and(|candidates| !candidates.is_empty())
                }))
    }

    /// Resolve any rejected primary slice whose strip was deferred because a sibling tool call
    /// had no `ToolResult` yet (`deferred_dangling_rejected_slice`), or that arrived on disk after
    /// a non-selected reload (`reload_native_history_from_disk`).
    ///
    /// Called right before building a `Selected` plan (`bound_build` for `OwningPrimary`/
    /// `SwitchStore`, or `project_native_switch_history`): if not already marked deferred, first
    /// runs `reconcile_rejected_primary_slices_from_disk(true)` (a 0-write check when no rejected
    /// window matches, preserving unrelated `LivePending` calls); if a dangling-sibling rejected
    /// window is deferred, repairs the dangling sibling with a stamped synthetic `ToolResult`,
    /// settles any queued cancel/integrity rewrite, and re-runs
    /// `reconcile_rejected_primary_slices_from_disk(true)` so the deferred `Discovery` is
    /// stripped before the plan freezes history.
    async fn resolve_deferred_dangling_rejected_slices_for_selected_plan(&mut self) {
        if !self.state.native.deferred_dangling_rejected_slice {
            if !self.has_pending_rejected_discovery_slice() {
                return;
            }
            if !self.state.native.reload_after_reject && self.state.native.unavailable.is_none() {
                self.reconcile_rejected_primary_slices_from_disk(true).await;
            }
            if !self.state.native.deferred_dangling_rejected_slice {
                return;
            }
        }
        self.state.native.last_bound_requirement = Some(
            xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement::Selected,
        );
        self.ensure_conversation_integrity();
        if !self.state.native.cancel_ack.is_empty() {
            self.settle_native_cancel_ack().await;
        }
        if self.state.native.pending_rewrite.is_some() {
            self.settle_native_rewrite().await;
        }
        if !self.state.native.reload_after_reject && self.state.native.unavailable.is_none() {
            self.reconcile_rejected_primary_slices_from_disk(true).await;
        }
    }

    async fn register_native_history_owner(
        &mut self,
        key: xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRegistrationKey,
        lineage: String,
        request: String,
        target: xai_grok_sampling_types::conversation::native_search_history::NativeReplayDomain,
        owner_class: xai_grok_sampling_types::conversation::native_search_history::NativeProjectionOwner,
        run_active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<
        crate::NativeHistoryOwnerGuard,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        if !self.state.native.issuer.accepts_registration_key(&key) {
            self.record_native_refusal(
                "register_owner",
                "key_rejected",
                Some(NativeUnavailable::Incomplete),
            );
            return Err(NativeUnavailable::Incomplete);
        }
        if request.is_empty()
            || (owner_class == NativeProjectionOwner::OwningPrimary)
                != run_active.load(std::sync::atomic::Ordering::Acquire)
            || self
                .state
                .native
                .owner
                .as_ref()
                .is_some_and(|owner| owner.seal().is_live())
        {
            self.record_native_refusal(
                "register_owner",
                "invalid_owner_state",
                Some(NativeUnavailable::Incomplete),
            );
            return Err(NativeUnavailable::Incomplete);
        }
        if self.state.native.reload_after_reject {
            self.record_native_refusal(
                "register_owner",
                "reload_pending",
                Some(NativeUnavailable::Indeterminate),
            );
            return Err(NativeUnavailable::Indeterminate);
        }
        self.reconcile_native_projection().await?;
        let reply = self.persistence.read_native_history();
        let read = self
            .await_native_reply("register_read", self.native_timeouts().register_read, reply)
            .await?;
        if read.lineage != lineage {
            self.record_native_refusal(
                "register_owner",
                "lineage_mismatch",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        if let Some(checkpoint) = &read.checkpoint
            && let Err(reason) = checkpoint.matches_history(&self.state.conversation)
        {
            self.record_native_refusal("register_owner", "history_mismatch", Some(reason));
            return Err(reason);
        }
        self.state.native.lineage = Some(read.lineage);
        self.install_native_checkpoint(read.checkpoint);
        if let Err(reason) = NativeProjectionDomain::from(&target).validate() {
            self.record_native_refusal("register_owner", "domain_invalid", Some(reason));
            return Err(reason);
        }
        if target.model != self.state.sampling_config.model
            || target.backend != self.state.sampling_config.api_backend
            || !target
                .endpoint
                .starts_with(self.state.sampling_config.base_url.trim_end_matches('/'))
        {
            self.record_native_refusal(
                "register_owner",
                "target_mismatch",
                Some(NativeUnavailable::UnknownIdentity),
            );
            return Err(NativeUnavailable::UnknownIdentity);
        }
        self.state.native.next_run = match self.state.native.next_run.checked_add(1) {
            Some(next) => next,
            None => {
                self.record_native_refusal(
                    "register_owner",
                    "run_capacity",
                    Some(NativeUnavailable::Capacity),
                );
                return Err(NativeUnavailable::Capacity);
            }
        };
        let purpose = match owner_class {
            NativeProjectionOwner::OwningPrimary => NativeHistorySealPurpose::OwningPrimary,
            NativeProjectionOwner::SwitchStore => NativeHistorySealPurpose::SwitchStore,
        };
        let seal = self.state.native.issuer.issue_owner(
            purpose,
            self.actor_nonce,
            lineage,
            self.state.native.next_run,
        )?;
        // kp-port-b load pass: an owner registration is a Selected send. It runs
        // only after every refusal above, so a refused registration writes no
        // cancel (k) and no stamped history (h); nothing above reads its effects.
        self.apply_native_orphan_primary_rejects(true).await;
        self.reconcile_rejected_primary_slices_from_disk(true).await;
        if let Some(reason) = self.state.native.unavailable {
            return Err(reason);
        }
        self.apply_native_load_cancels(true);
        let token = crate::NativeHistoryOwnerToken::new(seal);
        self.state.native.owner = Some(token.clone());
        self.state.native.owner_target = Some(target);
        self.state.native.run_active = Some(run_active);
        Ok(crate::NativeHistoryOwnerGuard::new(token))
    }

    fn native_owner_is_current(&self, token: &crate::NativeHistoryOwnerToken) -> bool {
        self.state.native.owner.as_ref() == Some(token)
            && self.state.native.issuer.owns(token.seal())
            && token.actor_instance() == self.actor_nonce
            && self.state.native.lineage.as_deref() == Some(token.lineage())
            && self.state.native.run_active.as_ref().is_some_and(|active| {
                let live = active.load(std::sync::atomic::Ordering::Acquire);
                match token.seal().purpose() {
                    xai_grok_sampling_types::conversation::native_search_history::NativeHistorySealPurpose::SwitchStore => !live,
                    xai_grok_sampling_types::conversation::native_search_history::NativeHistorySealPurpose::OwningPrimary => live,
                    _ => false,
                }
            })
    }

    async fn reconcile_native_projection(
        &mut self,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let Some(pending) = self.state.native.pending_projection.clone() else {
            return Ok(());
        };
        // n15 (RECON=split): a refused turn's projection can land after the refusal, and memory
        // can grow before this runs. Only an unchanged memory re-sends the staged write.
        let count = match usize::try_from(pending.stage.write.commit.before.boundary.items) {
            Ok(count) => count,
            Err(_) => {
                self.record_native_refusal(
                    "reconcile_projection",
                    "invalid_count",
                    Some(NativeUnavailable::InvalidReference),
                );
                return Err(NativeUnavailable::InvalidReference);
            }
        };
        let intact = self.state.conversation.len() >= count
            && crate::persistence::native::history_boundary(&self.state.conversation[..count])?
                == pending.stage.write.commit.before.boundary;
        if !intact || self.state.conversation.len() != count {
            return self.reconcile_moved_native_projection(pending, count, intact).await;
        }
        self.state.native.loaded_pin = None; // kp-wedge item 1: a whole-file write
        self.state.native.load_disk_baseline = None;
        let reply = self
            .persistence
            .persist_native_projection_and_ack(pending.stage.write.clone());
        let acknowledgement = self
            .await_native_reply(
                "reconcile_ack",
                self.native_timeouts().reconcile_ack,
                reply,
            )
            .await?;
        let expected = &pending.stage.write;
        if acknowledgement.transaction() != expected.commit.transaction
            || acknowledgement.generation() != expected.commit.high_water
            || acknowledgement.checkpoint().digest
                != crate::persistence::native::digest(&expected.checkpoint.bytes)
            || acknowledgement.authority_digest()
                != crate::persistence::native::digest(&expected.authority_bytes)
            || acknowledgement.before() != &expected.commit.before.boundary
            || acknowledgement.after() != &expected.checkpoint.record.history_boundary
        {
            self.record_native_refusal(
                "reconcile_projection",
                "ack_mismatch",
                Some(NativeUnavailable::InvalidReference),
            );
            return Err(NativeUnavailable::InvalidReference);
        }
        let conversation = pending.stage.durable_after.clone();
        self.adopt_native_projection(&pending, conversation)
    }

    /// Reconcile a pending projection after memory moved past its staged `before`; nothing is
    /// re-sent. The worker flushes queued chat writes first, and a prior append that never
    /// reached the chat file refuses here once (the flush reports it).
    /// - Never landed (the authority on disk is not the staged one): drop the pending record,
    ///   keep memory.
    /// - Landed, memory's prefix is `before`, and the chat file is the after image followed by a
    ///   prefix of memory's later items (guards 1, 2 and 4): memory becomes after ++ those items,
    ///   and the items the chat file lacks (lost to a failed append) are appended again.
    /// - Landed, memory's prefix is not `before` (guard 3): unreachable once prefix rewrites are
    ///   compounds; logged as a defect and refused.
    /// - Landed and the chat file diverged otherwise (an outside writer): memory is re-derived
    ///   from the chat file and the disk checkpoint, as a restart would.
    async fn reconcile_moved_native_projection(
        &mut self,
        pending: crate::persistence::native::NativePendingProjection,
        count: usize,
        intact: bool,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use crate::persistence::native::{digest, history_jsonl, strict_history_jsonl};
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        let reply = self.persistence.read_native_reconcile();
        let read = self
            .await_native_reply(
                "reconcile_moved_read",
                self.native_timeouts().reconcile_moved_read,
                reply,
            )
            .await?;
        let commit = &pending.stage.write.commit;
        if read.authority.as_deref() != Some(pending.stage.write.authority_bytes.as_ref()) {
            tracing::info!("native projection superseded: the staged write never landed");
            self.state.native.pending_projection = None;
            return Ok(());
        }
        if !intact {
            crate::persistence::native::DEFECT_LOG_COUNT
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::error!(
                classification = "native_history_defect",
                "native projection landed but memory's before prefix was rewritten"
            );
            self.record_native_refusal(
                "reconcile_moved",
                "landed_projection_prefix_changed",
                Some(NativeUnavailable::Indeterminate),
            );
            return Err(NativeUnavailable::Indeterminate);
        }
        let image = commit
            .after_image
            .as_ref()
            .ok_or(NativeUnavailable::InvalidReference)?;
        let split =
            usize::try_from(image.blob.byte_len).map_err(|_| NativeUnavailable::InvalidReference)?;
        let later = &self.state.conversation[count..];
        if read.chat.len() >= split && digest(&read.chat[..split]) == image.blob.digest {
            let on_disk = &read.chat[split..];
            let mut offset = 0usize;
            let mut kept = 0usize;
            for item in later {
                if offset == on_disk.len() {
                    break;
                }
                let line = history_jsonl(std::slice::from_ref(item))?;
                if on_disk.get(offset..offset + line.len()) != Some(&line[..]) {
                    break;
                }
                offset += line.len();
                kept += 1;
            }
            if offset == on_disk.len() {
                let missing = later[kept..].to_vec();
                if !missing.is_empty() {
                    tracing::warn!(
                        missing = missing.len(),
                        "native projection rebased: appending items the chat file lacks"
                    );
                }
                let mut conversation = pending.stage.durable_after.clone();
                conversation.extend_from_slice(later);
                for item in &missing {
                    self.persistence.persist_message(item);
                }
                tracing::info!(later = later.len(), "native projection rebased onto later items");
                return self.adopt_native_projection(&pending, conversation);
            }
        }
        let history = strict_history_jsonl(&read.chat)?;
        let reply = self.persistence.read_native_history();
        let disk = self
            .await_native_reply(
                "reconcile_moved_disk_read",
                self.native_timeouts().reconcile_moved_disk_read,
                reply,
            )
            .await?;
        let checkpoint = disk.checkpoint.ok_or(NativeUnavailable::StaleHistory)?;
        checkpoint.matches_history(&history)?;
        tracing::warn!(
            classification = "operator_repair_required",
            "native projection landed under a divergent chat file: memory re-derived from disk"
        );
        self.record_native_refusal("reconcile_moved", "divergent_chat_re_derived", None);
        self.snapshot_turn_slice();
        self.swap_native_conversation(history);
        self.state.native.loaded_pin = None;
        self.state.native.load_disk_baseline = None;
        self.rebase_turn_capture_offset();
        self.state.native.history_revision = self
            .state
            .native
            .history_revision
            .checked_add(1)
            .ok_or(NativeUnavailable::Capacity)?;
        if checkpoint.bytes == pending.stage.write.checkpoint.bytes {
            self.state.native.loaded = pending.stage.send_core.loaded.clone();
        }
        self.state.native.lineage = Some(disk.lineage);
        self.install_native_checkpoint(Some(checkpoint));
        self.state.native.pending_projection = None;
        Ok(())
    }

    /// kp-bud: a reconcile that swaps memory's history must not leave the budget estimate
    /// behind it (`GetEstimatedTotalTokens` is `total_tokens + estimated_tokens_since_model`, and
    /// neither follows a plain swap). Every reconcile swap (adopt, re-derive, commit) goes through
    /// here, so none can skip the raise. `since += max(delta, history - estimate)`, where `delta`
    /// is what the swap grew the history's own estimate by and `history - estimate` is the gap
    /// from the current estimate to the new history: the delta keeps a provider overhead already
    /// in the estimate, and the floor lifts a base that already lags the history. Never lower it
    /// (an over-count only compacts early, and the next model response reseeds).
    fn swap_native_conversation(
        &mut self,
        conversation: Vec<xai_grok_sampling_types::ConversationItem>,
    ) {
        // kp-bud N-me1: add what the swap added to the history's own estimate, so a provider
        // overhead already in the estimate is kept. Flooring the estimate to the new history's
        // size lost that overhead and let a history over the window by it through.
        let before = state::estimate_conversation_tokens(&self.state.conversation);
        let ends_before = self.unsettled_end_snapshot();
        self.state.conversation = conversation;
        self.retarget_unsettled_primary_ends(ends_before);
        let after = state::estimate_conversation_tokens(&self.state.conversation);
        // kp-bud N-me2 (formal HANDOFF-formal-kpbud-estimate-delta.md): the delta alone inherits a
        // base that already lags the history (a resumed session whose persisted total predates
        // appended items, or growth that bypassed this helper). Take the larger of the delta and
        // the gap from the current estimate to the new history, so the estimate ends at
        // max(estimate + delta, after) and never above it by more than the delta.
        let delta = after.saturating_sub(before);
        let estimate = self
            .state
            .total_tokens
            .saturating_add(self.state.estimated_tokens_since_model);
        let floor_gap = after.saturating_sub(estimate);
        self.state.estimated_tokens_since_model += delta.max(floor_gap);
    }

    fn adopt_native_projection(
        &mut self,
        pending: &crate::persistence::native::NativePendingProjection,
        conversation: Vec<xai_grok_sampling_types::ConversationItem>,
    ) -> Result<(), xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable>
    {
        use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
        self.snapshot_turn_slice();
        self.swap_native_conversation(conversation);
        self.state.native.loaded_pin = None;
        self.state.native.load_disk_baseline = None;
        self.rebase_turn_capture_offset();
        self.state.native.history_revision = self
            .state
            .native
            .history_revision
            .checked_add(1)
            .ok_or(NativeUnavailable::Capacity)?;
        self.install_native_checkpoint(Some(pending.stage.write.checkpoint.clone()));
        self.state.native.loaded = pending.stage.send_core.loaded.clone();
        self.state.native.pending_projection = None;
        Ok(())
    }

    async fn commit_native_history_projection(
        &mut self,
        preparation: xai_grok_sampling_types::conversation::native_search_history::NativeBoundPreparation,
        request: xai_grok_sampling_types::ConversationRequest,
        route: xai_grok_sampling_types::conversation::projection::TargetRoute,
    ) -> Result<
        crate::persistence::native::NativeProjectionCompletion,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        if let Some(reason) = self.state.native.unavailable {
            self.record_native_refusal("commit_projection", "native_unavailable", Some(reason));
            return Err(reason);
        }
        if self.state.native.reload_after_reject {
            self.record_native_refusal(
                "commit_projection",
                "reload_pending",
                Some(NativeUnavailable::Indeterminate),
            );
            return Err(NativeUnavailable::Indeterminate);
        }
        let token = self
            .state
            .native
            .owner
            .clone()
            .ok_or(NativeUnavailable::Incomplete)?;
        if self.is_messages_client_row() {
            tracing::warn!("native commit refused: Messages + Client row is Inactive for native history");
            return Err(NativeUnavailable::StaleHistory);
        }
        if !self.native_owner_is_current(&token) {
            tracing::warn!("native commit stale: owner");
            self.record_native_refusal(
                "commit_projection",
                "stale_owner",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        if self.state.native.issued.as_ref() != Some(&preparation) {
            tracing::warn!("native commit stale: issued preparation");
            self.record_native_refusal(
                "commit_projection",
                "stale_issued_preparation",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        if !preparation
            .seal()
            .is_some_and(|seal| self.state.native.issuer.owns(seal))
        {
            tracing::warn!("native commit stale: seal");
            self.record_native_refusal(
                "commit_projection",
                "stale_seal",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        if preparation.history_revision() != Some(self.state.native.history_revision) {
            tracing::warn!(
                prepared = ?preparation.history_revision(),
                current = self.state.native.history_revision,
                "native commit stale: history revision"
            );
            self.record_native_refusal(
                "commit_projection",
                "stale_history_revision",
                Some(NativeUnavailable::StaleHistoryRace),
            );
            return Err(NativeUnavailable::StaleHistoryRace);
        }
        if crate::persistence::native::history_boundary(&self.state.conversation)?
            != *preparation.history()
        {
            tracing::warn!("native commit stale: history boundary");
            self.record_native_refusal(
                "commit_projection",
                "stale_history_boundary",
                Some(NativeUnavailable::StaleHistoryRace),
            );
            return Err(NativeUnavailable::StaleHistoryRace);
        }
        let checkpoint = match self.state.native.checkpoint.clone() {
            Some(checkpoint) => checkpoint,
            None => std::sync::Arc::new(
                crate::persistence::native::NativeCheckpoint::empty_projection_input(
                    token.lineage().into(),
                    &self.state.conversation,
                )?,
            ),
        };
        // Disk divergence is checked whenever a generation exists. A digest
        // left by the previous projection commit must not skip the read:
        // a native write can land on disk after the actor times out, and the
        // jsonl CAS would then return a plain StaleHistory (u1a).
        let checkpoint =
            if checkpoint.record.generation != 0 {
                let reply = self.persistence.read_native_history();
                let read = self
                    .await_native_reply(
                        "prepare_read",
                        self.native_timeouts().prepare_read,
                        reply,
                    )
                    .await?;
                let persisted = match read.checkpoint {
                    Some(checkpoint) => checkpoint,
                    None => {
                        tracing::warn!("native commit stale: persisted checkpoint missing");
                        self.record_native_refusal(
                            "commit_projection",
                            "persisted_checkpoint_missing",
                            Some(NativeUnavailable::StaleHistoryDurable),
                        );
                        return Err(NativeUnavailable::StaleHistoryDurable);
                    }
                };
                if read.lineage != token.lineage()
                    || persisted.bytes != checkpoint.bytes
                    || persisted.authority_digest.is_none()
                {
                    tracing::warn!("native commit stale: persisted checkpoint mismatch");
                    self.record_native_refusal(
                        "commit_projection",
                        "persisted_checkpoint_mismatch",
                        Some(NativeUnavailable::StaleHistoryDurable),
                    );
                    return Err(NativeUnavailable::StaleHistoryDurable);
                }
                self.install_native_checkpoint(Some(persisted.clone()));
                persisted
            } else {
                checkpoint
            };
        let context = preparation.context().ok_or(NativeUnavailable::Incomplete)?;
        if checkpoint.record.generation != context.capture().native_generation
            || checkpoint.record.high_water != context.capture().high_water
        {
            tracing::warn!(
                checkpoint_generation = checkpoint.record.generation,
                capture_generation = context.capture().native_generation,
                checkpoint_high_water = checkpoint.record.high_water,
                capture_high_water = context.capture().high_water,
                "native commit stale: checkpoint generation"
            );
            self.record_native_refusal(
                "commit_projection",
                "stale_checkpoint_generation",
                Some(NativeUnavailable::StaleHistoryDurable),
            );
            return Err(NativeUnavailable::StaleHistoryDurable);
        }
        let stage = match checkpoint.prepare_projection(&preparation, &request, &route) {
            Ok(stage) => stage,
            Err(reason) => {
                self.record_native_refusal(
                    "commit_projection",
                    "prepare_projection_refused",
                    Some(reason),
                );
                return Err(reason);
            }
        };
        self.commit_native_prepared_projection(preparation, stage)
            .await
    }

    async fn commit_native_prepared_projection(
        &mut self,
        preparation: xai_grok_sampling_types::conversation::native_search_history::NativeBoundPreparation,
        stage: crate::persistence::native::NativePreparedProjection,
    ) -> Result<
        crate::persistence::native::NativeProjectionCompletion,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        if let Some(reason) = self.state.native.unavailable {
            self.record_native_refusal("commit_projection", "native_unavailable", Some(reason));
            return Err(reason);
        }
        if self.state.native.reload_after_reject {
            self.record_native_refusal(
                "commit_projection",
                "reload_pending",
                Some(NativeUnavailable::Indeterminate),
            );
            return Err(NativeUnavailable::Indeterminate);
        }
        let token = self
            .state
            .native
            .owner
            .clone()
            .ok_or(NativeUnavailable::Incomplete)?;
        if !self.native_owner_is_current(&token)
            || self.state.native.issued.as_ref() != Some(&preparation)
        {
            self.record_native_refusal(
                "commit_prepared_projection",
                "stale_owner_or_preparation",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        if crate::persistence::native::history_boundary(&self.state.conversation)?
            != *preparation.history()
        {
            self.record_native_refusal(
                "commit_prepared_projection",
                "stale_history_boundary",
                Some(NativeUnavailable::StaleHistoryRace),
            );
            return Err(NativeUnavailable::StaleHistoryRace);
        }
        self.state.native.pending_projection =
            Some(crate::persistence::native::NativePendingProjection {
                preparation: preparation.clone(),
                stage: stage.clone(),
            });
        self.state.native.loaded_pin = None; // kp-wedge item 1: a whole-file write
        self.state.native.load_disk_baseline = None;
        let first_reply = self
            .persistence
            .persist_native_projection_and_ack(stage.write.clone());
        let first = self
            .await_native_reply(
                "projection_ack",
                self.native_timeouts().projection_ack,
                first_reply,
            )
            .await;
        let acknowledgement = match first {
            Ok(acknowledgement) => acknowledgement,
            Err(NativeUnavailable::Indeterminate) if self.native_owner_is_current(&token) => {
                let retry_reply = self
                    .persistence
                    .persist_native_projection_and_ack(stage.write.clone());
                self.await_native_reply(
                    "projection_ack_retry",
                    self.native_timeouts().projection_retry_ack,
                    retry_reply,
                )
                .await?
            }
            Err(reason) => return Err(reason),
        };
        if acknowledgement.transaction() != stage.write.commit.transaction
            || acknowledgement.generation() != stage.write.commit.high_water
            || acknowledgement.authority_digest()
                != crate::persistence::native::digest(&stage.write.authority_bytes)
            || acknowledgement.checkpoint().digest
                != crate::persistence::native::digest(&stage.write.checkpoint.bytes)
            || acknowledgement.before() != preparation.history()
            || acknowledgement.after() != &stage.write.checkpoint.record.history_boundary
        {
            self.record_native_refusal(
                "commit_prepared_projection",
                "ack_mismatch",
                Some(NativeUnavailable::InvalidReference),
            );
            return Err(NativeUnavailable::InvalidReference);
        }
        self.snapshot_turn_slice();
        self.swap_native_conversation(stage.durable_after.clone());
        self.rebase_turn_capture_offset();
        self.state.native.history_revision = self
            .state
            .native
            .history_revision
            .checked_add(1)
            .ok_or(NativeUnavailable::Capacity)?;
        self.install_native_checkpoint(Some(stage.write.checkpoint.clone()));
        self.state.native.loaded = stage.send_core.loaded.clone();
        self.state.native.pending_projection = None;
        if !self.native_owner_is_current(&token) {
            self.record_native_refusal(
                "commit_prepared_projection",
                "owner_lost_after_ack",
                Some(NativeUnavailable::Incomplete),
            );
            return Err(NativeUnavailable::Incomplete);
        }
        let certificate = self.state.native.issuer.confirm_compound(
            &preparation,
            acknowledgement,
            &stage.write.checkpoint.record.history_boundary,
        )?;
        Ok(crate::persistence::native::NativeProjectionCompletion {
            preparation,
            certificate,
            send_record: stage.send_record,
            send_ledger_bytes: stage.send_ledger_bytes,
            send_before: stage.send_before,
            send_after: stage.send_after,
            core: stage.send_core,
        })
    }
}

impl ChatStateActor {
    /// Rows that may be native Selected: Messages rows whose tool_search is not Client. This is a
    /// superset of the shell's row_native_history_eligible == Selected (which also needs
    /// supports_search_tool and a searchable tool surface). What the R2b clear relies on is the
    /// complement: an answer window only opens on a row where this is false (formal np-ship
    /// 989fd449f item 4, harness-lab ecfa177).
    pub(super) fn row_can_be_native_selected(&self) -> bool {
        self.state.sampling_config.api_backend == xai_grok_sampling_types::ApiBackend::Messages
            && self.state.sampling_config.tool_search
                != xai_grok_sampling_types::ToolSearchMode::Client
    }

    pub(super) fn is_messages_client_row(&self) -> bool {
        self.state.sampling_config.api_backend == xai_grok_sampling_types::ApiBackend::Messages
            && self.state.sampling_config.tool_search
                == xai_grok_sampling_types::ToolSearchMode::Client
    }

    /// Atomically clear any leftover `pending_projection` (and `issued` preparation) from an
    /// earlier `Selected` non-M2 row inside the exact same chat-state actor command that installs
    /// a `Messages` + `ToolSearchMode::Client` row (`InstallTransportBinding`,
    /// `ReplaceExpectedTransportBinding`, `UpdateSamplingConfig`, `RestoreSnapshot`), before the
    /// command returns and before any `reconcile_native_projection` (including `CompactSession`
    /// or `settle_native_rewrite`) can run (`steer-m2-atomic-clear.md`).
    ///
    /// R2b (formal xcheck point 5): the clear covers every row that cannot be Selected, i.e.
    /// where xai-grok-shell's row_native_history_eligible is not Selected (any non-Messages row
    /// and any Messages row with ToolSearchMode::Client), not only Messages + Client: a Selected
    /// row's leftover pending projection must not survive into a Responses + Client row, where
    /// an answer window can be open when the next prelude swap runs.
    pub(super) fn clear_pending_projection_if_messages_client(&mut self) {
        if !self.row_can_be_native_selected() {
            self.state.native.pending_projection = None;
            self.state.native.issued = None;
        }
    }

    /// Shared native-history execution pick for both `bound_build` and
    /// `project_native_switch_history`: `Server` only on Messages rows whose
    /// `tool_search` is not `Client` (matching `row_native_history_eligible` in
    /// `xai-grok-shell`, which marks Messages + `Client` `Inactive`), `Client`
    /// everywhere else.
    pub(super) fn native_history_execution_for_row(
        backend: &xai_grok_sampling_types::ApiBackend,
        tool_search: xai_grok_sampling_types::ToolSearchMode,
    ) -> xai_grok_sampling_types::conversation::native_search_history::NativeHistoryExecution {
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryExecution;
        if *backend == xai_grok_sampling_types::ApiBackend::Messages
            && tool_search != xai_grok_sampling_types::ToolSearchMode::Client
        {
            NativeHistoryExecution::Server
        } else {
            NativeHistoryExecution::Client
        }
    }

    async fn project_native_switch_history(
        &mut self,
        candidates: crate::NativeToolCandidates,
        target_model: String,
        target_pin: Option<String>,
        route: xai_grok_sampling_types::conversation::projection::TargetRoute,
    ) -> Result<
        Option<crate::persistence::native::NativeProjectionCompletion>,
        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
    > {
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let entry = candidates.history_entry()?.clone();
        let crate::NativeHistoryEntryIntent::SwitchStore(token) = entry.intent() else {
            self.record_native_refusal(
                "switch_projection",
                "not_switch_store",
                Some(NativeUnavailable::Incomplete),
            );
            return Err(NativeUnavailable::Incomplete);
        };
        if entry.requirement() != NativeHistoryRequirement::Selected
            || !self.native_owner_is_current(token)
            || self.state.sampling_config.model != target_model
            || self.state.sampling_config.api_backend != route.backend()
            || self.is_messages_client_row()
        {
            self.record_native_refusal(
                "switch_projection",
                "stale_owner_or_target",
                Some(NativeUnavailable::StaleHistory),
            );
            return Err(NativeUnavailable::StaleHistory);
        }
        if let Some(reason) = self.state.native.unavailable {
            self.record_native_refusal("switch_projection", "native_unavailable", Some(reason));
            return Err(reason);
        }
        if self.state.native.reload_after_reject {
            self.record_native_refusal(
                "switch_projection",
                "reload_pending",
                Some(NativeUnavailable::Indeterminate),
            );
            return Err(NativeUnavailable::Indeterminate);
        }
        let (tools, native_eligible_inputs, _, generation, drops) =
            candidates.select_for_bound_build(&self.state.sampling_config)?;
        for notice in self.hosted_mcp_drop_ledger.observe(generation, &drops) {
            self.send_event(ChatStateEvent::McpToolRegistrationFailed {
                server_name: notice.server_name,
                tool_name: notice.tool_name,
                error: notice.reason,
            });
        }
        let admission = xai_grok_sampling_types::SearchAdmission::for_row(
            self.state.sampling_config.supports_search_tool,
            &tools,
        );
        if admission != route.admission() {
            self.record_native_refusal(
                "switch_projection",
                "admission_mismatch",
                Some(NativeUnavailable::UnknownIdentity),
            );
            return Err(NativeUnavailable::UnknownIdentity);
        }
        self.replace_history_releasing_answer_window(
            AnswerWindowReleaseMode::TransformExisting,
            |_| (),
        )
        .await;
        // After validation and the window release (the flush reconciles only when deferred pushes
        // were waiting): roll back any rejected unsettled primary before the projection reads
        // history, then resolve deferred dangling rejected slices (its integrity pass must not
        // cancel a call the reconcile is about to roll back; formal np-ship item 2), then re-check
        // the latch (L2 check #2), since either step can latch it.
        self.reconcile_unsettled_if_queued().await;
        if self.has_pending_rejected_discovery_slice() {
            self.resolve_deferred_dangling_rejected_slices_for_selected_plan()
                .await;
        }
        if let Some(reason) = self.state.native.unavailable {
            self.record_native_refusal("switch_projection", "native_unavailable", Some(reason));
            return Err(reason);
        }
        if self.state.native.reload_after_reject {
            self.record_native_refusal(
                "switch_projection",
                "reload_pending",
                Some(NativeUnavailable::Indeterminate),
            );
            return Err(NativeUnavailable::Indeterminate);
        }
        let history = crate::persistence::native::history_boundary(&self.state.conversation)?;
        let checkpoint = match self.state.native.checkpoint.clone() {
            Some(checkpoint) => checkpoint,
            None => std::sync::Arc::new(
                crate::persistence::native::NativeCheckpoint::empty_projection_input(
                    token.lineage().into(),
                    &self.state.conversation,
                )?,
            ),
        };
        let mut entries = Vec::with_capacity(self.state.conversation.len());
        for (index, item) in self.state.conversation.iter().enumerate() {
            let digest = crate::persistence::native::digest(
                &serde_json::to_vec(item).map_err(|_| NativeUnavailable::Fidelity)?,
            );
            entries.push(NativeHistoryMappingEntry::durable(
                u32::try_from(index).map_err(|_| NativeUnavailable::Capacity)?,
                digest.clone(),
                digest,
                vec![NativeHistoryTransform::Kept],
                None,
            ));
        }
        let mapping =
            NativeHistoryTransformMapping::checked(history.clone(), history.clone(), entries)?;
        self.native_build_sequence = self
            .native_build_sequence
            .checked_add(1)
            .ok_or(NativeUnavailable::Capacity)?;
        self.state.native.binding_generation = self
            .state
            .native
            .binding_generation
            .checked_add(1)
            .ok_or(NativeUnavailable::Capacity)?;
        let request_id = format!(
            "switch:{}:{}",
            self.state.native.install_generation, target_model
        );
        let capture = NativeHistoryCapture {
            history: history.clone(),
            history_revision: self.state.native.history_revision,
            lineage: checkpoint.record.lineage.clone(),
            native_generation: checkpoint.record.generation,
            high_water: checkpoint.record.high_water,
            projection_revision: checkpoint.active.projection_revision,
            strict_append_sequence: 0,
            binding_generation: self.state.native.binding_generation,
            install_generation: self.state.native.install_generation,
            issued_request: request_id.clone(),
            target: self
                .state
                .native
                .owner_target
                .clone()
                .ok_or(NativeUnavailable::Incomplete)?,
            execution: Self::native_history_execution_for_row(
                &self.state.sampling_config.api_backend,
                self.state.sampling_config.tool_search,
            ),
            original_admission: admission,
            versions: NativeHistoryVersions {
                schema: checkpoint.record.schema_version,
                policy: 1,
                projection: 1,
                reader: checkpoint.record.reader_floor,
                limits: checkpoint.record.limits_revision,
            },
        };
        let seal = self
            .state
            .native
            .issuer
            .issue_bound(token.seal(), capture.clone())?;
        let context = NativeHistoryRequestContext::captured(
            NativeHistoryRequirement::Selected,
            capture,
            NativeHistoryWriteAuthority::SwitchStore {
                lineage: token.lineage().into(),
                binding_generation: self.state.native.binding_generation,
            },
        );
        let preparation = NativeBoundPreparation::issued(
            NativeHistoryRequirement::Selected,
            NativePreparationGrant::SwitchStore,
            request_id,
            history,
            mapping,
            Some(self.state.native.history_revision),
            Some(self.state.native.install_generation),
            self.native_build_sequence,
            self.actor_nonce,
        )
        .with_issued_context(
            context,
            seal,
            serde_json::to_vec(&self.state.conversation)
                .map_err(|_| NativeUnavailable::Fidelity)?
                .into(),
        )?
        .with_switch_projection(NativeSwitchProjection::captured(
            target_model.clone(),
            target_pin,
            &route,
        ))?;
        self.state.native.issued = Some(preparation.clone());
        let request = xai_grok_sampling_types::ConversationRequest {
            items: self.state.conversation.clone(),
            tools,
            search_admission: Some(admission),
            tool_search: self.state.sampling_config.tool_search,
            tool_search_variants: self.state.sampling_config.tool_search_variants.clone(),
            responses_dialect: self.state.sampling_config.responses_dialect,
            native_eligible_inputs,
            model: Some(target_model),
            native_bound_preparation: Some(preparation.clone()),
            ..Default::default()
        };
        let stage = checkpoint.prepare_projection(&preparation, &request, &route)?;
        if let Some(previous) = &checkpoint.compound_proof {
            let metadata: NativeProjectionMetadata =
                serde_json::from_slice(&stage.write.metadata_bytes)
                    .map_err(|_| NativeUnavailable::InvalidReference)?;
            if previous.metadata() == &metadata
                && stage.write.commit.before.boundary
                    == stage.write.checkpoint.record.history_boundary
                && checkpoint.active.dispositions == stage.write.checkpoint.active.dispositions
                && checkpoint.active.loaded_invalidations
                    == stage.write.checkpoint.active.loaded_invalidations
            {
                return Ok(None);
            }
        }
        self.commit_native_prepared_projection(preparation, stage)
            .await
            .map(Some)
    }

    async fn handle_append_working_directory_switch_and_ack(
        &mut self,
        content: String,
        cwd_generation: std::num::NonZeroU64,
        reply: tokio::sync::oneshot::Sender<
            Result<StrictAppendAck, crate::commands::StrictAppendError>,
        >,
    ) {
        let generation = cwd_generation.get();
        let candidate = ConversationItem::working_directory_switch(content, generation);
        // Pop a crash-stranded reminder BEFORE the strict append: the
        // pop rewrites history from the in-memory image, which must
        // not yet contain the acked append, or the rewrite erases it.
        self.pop_stranded_continue_reminder();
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
            if matches!(
                result,
                Ok(StrictAppendAck::Appended)
                    | Err(crate::commands::StrictAppendError::Committed {
                        acknowledgement: StrictAppendAck::Appended,
                        ..
                    })
            ) && let Some((disk_items, _)) = self.state.native.load_disk_baseline.as_mut()
            {
                disk_items.push(authoritative.clone());
            }
            self.converge_working_directory_switch(generation, authoritative.clone());
        }
        let _ = reply.send(result);
    }

    /// Shared C10 release gate for every whole-history replacement path
    /// (`ReplaceConversation`, `ReplaceConversationGuarded`, `ReplaceConversationGuardedAcked`,
    /// `ReplaceConversationForCompactionAcked`, `RestoreSnapshot`, `TruncateToPromptIndex`,
    /// non-dry-run `RepairHistory`, `ProjectSwitchHistory`, and `ProjectNativeSwitchHistory`).
    ///
    /// Matches `TruncateToPromptIndex` semantics:
    /// - `Overwrite` (rewind/restore/plain replace/truncation): closes `answer_window` and
    ///   flushes `deferred_pushes` onto the pre-replacement history first (acking every waiter
    ///   in FIFO order), then overwrites or truncates the old history so deferred pushes can
    ///   never be flushed into a history they were not queued against.
    /// - `TransformExisting` (compaction carry-window, history repair, switch projection):
    ///   repairs any open `answer_window` client discovery calls first (so a retained/carried
    ///   `Call` is never left dangling with `answer_window` closed, even when `deferred_pushes`
    ///   is empty), flushes `deferred_pushes` onto the live history, then runs the transform.
    async fn replace_history_releasing_answer_window<R>(
        &mut self,
        mode: AnswerWindowReleaseMode,
        replace: impl FnOnce(&mut Self) -> R,
    ) -> R {
        match mode {
            AnswerWindowReleaseMode::Overwrite => {
                self.state.answer_window.clear();
            }
            AnswerWindowReleaseMode::TransformExisting => {
                if !self.state.answer_window.is_empty() {
                    let open = std::mem::take(&mut self.state.answer_window);
                    self.repair_dangling_client_discovery_only_for(&open);
                }
            }
        }
        self.flush_deferred_pushes().await;
        replace(self)
    }

    /// Rolls back rejected unsettled primary slices when any are queued.
    ///
    /// Callers choose the placement (formal HANDOFF-formal-reconcile-order-xcheck.md, lab
    /// 03811e6): user arms only in the non-deferred branch and at the top of the FIFO flush
    /// (B_pre); halt and request build before integrity repair; bound build and the native switch
    /// inside, after validation. No window-empty assert: settle and halt/build reach the
    /// reconcile with a window open on benign paths (AssertQuietSettle / AssertQuietSites V).
    async fn reconcile_unsettled_if_queued(&mut self) {
        if self.state.native.unsettled_primary_commits.is_empty() {
            return;
        }
        let _ = self.reconcile_unsettled_primary_commits().await;
    }

    /// C10 FIFO flush: replays every deferred user push through its original path,
    /// in order, once `state.answer_window` is closed.
    ///
    /// F3: the FIFO is strictly in-memory (not persisted). A process kill drops any
    /// deferred reminders/notifications/`NoteInterruptedTurn`, and `ChatState::new`
    /// load repair restores C10/C11 on restart.
    async fn flush_deferred_pushes(&mut self) {
        debug_assert!(
            self.state.answer_window.is_empty(),
            "flush_deferred_pushes must only run after answer_window is closed"
        );
        if self.state.deferred_pushes.is_empty() {
            return;
        }
        // Reconcile once before replaying: deferred pushes see any entry armed while
        // they waited, and the rollback never runs with the window open.
        self.reconcile_unsettled_if_queued().await;
        while let Some(deferred) = self.state.deferred_pushes.pop_front() {
            match deferred {
                state::DeferredUserPush::PushUserMessage { item } => {
                    self.push_user_message(item);
                }
                state::DeferredUserPush::PushUserMessagesBatch { items } => {
                    self.push_user_messages_batch(items);
                }
                state::DeferredUserPush::PushUserMessagesBatchAndAck { items, reply } => {
                    self.push_user_messages_batch(items);
                    let _ = reply.send(());
                }
                state::DeferredUserPush::PushUserMessageAndAck { item, reply } => {
                    self.push_user_message(item);
                    let _ = reply.send(());
                }
                state::DeferredUserPush::AppendWorkingDirectorySwitchAndAck {
                    content,
                    cwd_generation,
                    reply,
                } => {
                    self.handle_append_working_directory_switch_and_ack(
                        content,
                        cwd_generation,
                        reply,
                    )
                    .await;
                }
                state::DeferredUserPush::PushUserMessageWithRepairReason { item, reason } => {
                    self.push_user_message_with_repair_reason(item, reason);
                }
            }
        }
    }
}

#[cfg(test)]
mod m2_c10_c11_tests;
