use super::*;
use crate::session::compaction_config::{PrefiredNote, StopTicket};
use xai_chat_state::persistence::{CompactionChange, CompactionCommit, SummaryCommit};
use xai_grok_sampling_types::{HistoryProjector, ReplayAffinity, ReplayPlan};
use xai_grok_session_kernel::compaction::CompactionCommitted;
use xai_grok_session_kernel::frame::CasBlobRef;

pub(crate) struct CompactionPin {
    pub(super) id: uuid::Uuid,
    pub(super) trigger: &'static str,
    bridge: Arc<xai_grok_tools::bridge::ToolBridge>,
    pub(super) turn: xai_chat_state::TurnSnapshot,
    pub(super) items: Vec<ConversationItem>,
    pub(super) branch: shake::Branch,
    pub(super) stop: StopTicket,
    inventory: Arc<xai_grok_tools::contract::ToolInventory>,
    pub(super) prefix_binding: u64,
    pub(super) prefired: Option<PrefiredNote>,
}

impl SessionActor {
    pub(crate) async fn pin_compaction(&self) -> Option<CompactionPin> {
        let stop = self.compaction.cancel.ticket();
        let inventory = self.turn_inventory();
        let (turn, items) = self.capture_turn_history().await?;
        let id = uuid::Uuid::new_v4();
        let branch = shake::Branch::capture(&items, id.as_u128() as u64).ok()?;
        let prefix_binding = ReplayPlan::capture(&items).watermark();
        Some(CompactionPin {
            id,
            trigger: "manual",
            bridge: self.tool_bridge_handle(),
            turn,
            items,
            branch,
            stop,
            inventory,
            prefix_binding,
            prefired: None,
        })
    }

    pub(crate) async fn run_compact(self: &Arc<Self>) -> Result<(), acp::Error> {
        self.compaction
            .cancel
            .worker()
            .scope(async {
                let pin = self.pin_compaction().await;
                self.run_compact_pinned(pin).await
            })
            .await
    }

    pub(crate) async fn run_prefire_pinned(
        self: &Arc<Self>,
        pin: Option<CompactionPin>,
    ) -> Result<PrefiredNote, acp::Error> {
        let pin = pin.ok_or_else(Self::unacked_compaction_error)?;
        pin.check(self).await?;
        let split = pin
            .branch
            .split(&pin.items)
            .map_err(|_| Self::unacked_compaction_error())?;
        let older = &pin.items[..split];
        let mut binding = pin.turn.binding.clone();
        let tools = self.prepare_compaction_tool_surface(&binding).await?;
        let tool_tokens = xai_chat_state::estimate_tool_specs_tokens(&tools.tools);
        let client = self
            .prepare_chat_completion_from_binding(&mut binding, false)
            .await?;
        let mut passes = passes::Passes {
            actor: self,
            pin: &pin,
            client: pin.guard_client(self.chat_state_handle.clone(), client),
            tools,
            tool_tokens,
            prompt: build_compaction_prompt(self.goal_compaction_user_context().as_deref(), false),
            attempts: 0,
            overflows: 0,
            lossy: false,
        };
        let content = passes
            .older_note(older)
            .await
            .map_err(CompactFailure::into_acp_error)?;
        Ok(PrefiredNote {
            head: pin.turn.head,
            prefix: fingerprint_prefix(older),
            binding: pin.prefix_binding,
            generation: pin.stop.generation(),
            inventory: Arc::downgrade(&pin.inventory),
            prompt: passes.prompt,
            content,
        })
    }

    pub(crate) async fn run_compact_only(
        self: &Arc<Self>,
        trigger: AutoCompactTriggerInfo,
        lossy: bool,
    ) -> Result<(), acp::Error> {
        let mut pin = self.pin_compaction().await;
        if let Some(pin) = &mut pin {
            let window = pin.turn.binding.config.context_window;
            if self.compaction.prefire.has_handle()
                && !lossy
                && self
                    .should_auto_compact(trigger.tokens_used, window)
                    .is_some()
            {
                let note = self.compaction.prefire.take_note(&pin.stop).await;
                pin.check(self).await?;
                let used = self.chat_state_handle.get_estimated_total_tokens().await;
                if self.should_auto_compact(used, window).is_some() {
                    pin.prefired = note;
                }
            } else {
                drop(self.compaction.prefire.take_handle());
            }
        }
        self.run_auto_pinned(trigger, lossy, pin).await
    }
}

impl CompactionPin {
    pub(super) fn cached_older(&self, prompt: &str) -> Option<&PrefiredNote> {
        let note = self.prefired.as_ref()?;
        let head = self.turn.head;
        let cut = note.prefix.len;
        (note.generation == self.stop.generation()
            && note.head.branch == head.branch
            && note.head.install_generation == head.install_generation
            && note.head.switch_gen == head.switch_gen
            && note.binding == self.prefix_binding
            && note.prompt == prompt
            && note.inventory.ptr_eq(&Arc::downgrade(&self.inventory))
            && cut < self.items.len()
            && note.prefix.matches(&self.items[..cut])
            && xai_grok_session_kernel::compaction::validate_cut(
                self.items.len() as u64,
                cut as u64,
                &self.branch.pairs,
            )
            .is_ok())
        .then_some(note)
    }

    pub(super) async fn check(&self, actor: &SessionActor) -> Result<(), acp::Error> {
        let current = actor.chat_state_handle.capture_turn_snapshot().await;
        if !self.stop.is_current() {
            return Err(CompactFailure::cancelled_error());
        }
        if !Arc::ptr_eq(&self.inventory, &actor.turn_inventory())
            || current.is_none_or(|s| s.head != self.turn.head)
        {
            return Err(SessionActor::prefix_changed_compaction_error());
        }
        Ok(())
    }

    pub(super) fn guard_client(
        &self,
        handle: xai_chat_state::ChatStateHandle,
        client: xai_grok_sampler::SamplingClient,
    ) -> xai_grok_sampler::SamplingClient {
        let head = self.turn.head;
        let current: Arc<dyn Fn() -> bool + Send + Sync> = self.guard().into();
        client.with_compaction_check(Arc::new(move || {
            let handle = handle.clone();
            let current = current.clone();
            Box::pin(async move {
                handle
                    .capture_turn_snapshot()
                    .await
                    .is_some_and(|s| s.head == head)
                    && current()
            })
        }))
    }

    pub(super) async fn shake(&mut self, actor: &SessionActor) -> Result<bool, acp::Error> {
        let protected = actor
            .chat_state_handle
            .live_pending_discovery_items(self.items.len())
            .await;
        let Some((overlay, reduced)) = self
            .branch
            .reduce(&self.items, &protected)
            .map_err(|_| SessionActor::unacked_compaction_error())?
        else {
            return Ok(false);
        };
        // The pinned view may contain a switch prompt or a previous reduction.
        // Copy only the new replay selectors into the canonical rows.
        let mut canonical = actor.chat_state_handle.get_conversation().await;
        if canonical.len() != reduced.len() {
            return Err(SessionActor::prefix_changed_compaction_error());
        }
        for (old, new) in canonical.iter_mut().zip(&reduced) {
            if let (ConversationItem::Assistant(a), ConversationItem::Assistant(b)) = (old, new)
                && let Some(meta) = &b.replay
            {
                a.replay
                    .get_or_insert_with(Default::default)
                    .shaken_results
                    .clone_from(&meta.shaken_results);
            }
        }
        HistoryProjector::prefix_rewritten(&mut canonical, overlay.prefix_binding);
        let mut head = self.turn.head;
        head.history_revision = head
            .history_revision
            .checked_add(1)
            .ok_or_else(SessionActor::unacked_compaction_error)?;
        self.publish(
            actor,
            CompactionCommit {
                current: self.guard(),
                operation_id: format!("shake:{}:{}", self.trigger, self.id),
                items: canonical,
                change: CompactionChange::Shake(overlay),
            },
        )
        .await?;
        let (turn, items) = actor
            .capture_turn_history()
            .await
            .ok_or_else(SessionActor::unacked_compaction_error)?;
        if turn.head != head || ReplayPlan::capture(&items).watermark() != overlay.prefix_binding {
            return Err(SessionActor::prefix_changed_compaction_error());
        }
        self.turn = turn;
        self.items = items;
        self.prefix_binding = overlay.prefix_binding;
        self.check(actor).await?;
        Ok(true)
    }

    fn guard(&self) -> Box<dyn Fn() -> bool + Send + Sync> {
        let ticket = self.stop.clone();
        let inventory = self.inventory.clone();
        let bridge = self.bridge.clone();
        Box::new(move || Arc::ptr_eq(&inventory, &bridge.inventory()) && ticket.is_current())
    }

    async fn publish(
        &self,
        actor: &SessionActor,
        commit: CompactionCommit,
    ) -> Result<(), acp::Error> {
        self.check(actor).await?;
        let snapshot = xai_chat_state::CompactionSnapshot::of(&self.items);
        match actor
            .chat_state_handle
            .publish_compaction(self.turn.head, snapshot, commit)
            .await
        {
            xai_chat_state::CompactionInstall::Installed => Ok(()),
            _ if !self.stop.is_current() => Err(CompactFailure::cancelled_error()),
            xai_chat_state::CompactionInstall::PrefixChanged => {
                Err(SessionActor::prefix_changed_compaction_error())
            }
            _ => Err(SessionActor::unacked_compaction_error()),
        }
    }

    pub(super) async fn install(
        &self,
        actor: &SessionActor,
        items: Vec<ConversationItem>,
        source_binding: ReplayAffinity,
        canonical: String,
        recent: Option<String>,
        use_native: bool,
    ) -> Result<(), acp::Error> {
        use crate::extensions::notification::{
            CompactionCheckpointFile, CompactionCheckpointInfo, SessionNotification, SessionUpdate,
        };
        use crate::session::storage::{SessionUpdateEnvelope, to_jsonl_bytes};
        let failed = SessionActor::unacked_compaction_error;
        let native = items
            .iter()
            .rev()
            .find_map(HistoryProjector::compaction_native)
            .filter(|raw| use_native && raw.source_affinity.as_deref() == Some(&source_binding))
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|_| failed())?;
        if use_native && native.is_none() {
            return Err(failed());
        }
        let through = *self.branch.ids.last().ok_or_else(failed)?;
        let checkpoint = CompactionCommitted {
            base_seq: self.branch.ids.len() as u64,
            canonical_through_entry_id: through,
            source_binding,
            canonical_summary_blob: Some(CasBlobRef::new(canonical.as_bytes())),
            provider_replay_through_entry_id: native.as_ref().map(|_| through),
            native_compaction_blob: native.as_deref().map(CasBlobRef::new),
        };
        checkpoint.validate_shape().map_err(|_| failed())?;
        let prompt_index = actor.chat_state_handle.get_prompt_index().await;
        let checkpoint_id = self.id.to_string();
        let created_at = chrono::Utc::now().to_rfc3339();
        let file = CompactionCheckpointFile {
            checkpoint_id: checkpoint_id.clone(),
            prompt_index_at_compaction: prompt_index,
            compacted_history: items.clone(),
            schema_version: 1,
            created_at: created_at.clone(),
            original_user_info: self.items.get(1).and_then(|item| match item {
                ConversationItem::User(u) => u.content.first().and_then(|part| match part {
                    xai_grok_sampling_types::ContentPart::Text { text } => Some(text.to_string()),
                    _ => None,
                }),
                _ => None,
            }),
            reread_file_paths: vec![],
        };
        let info = CompactionCheckpointInfo {
            checkpoint_file: format!("compaction_checkpoints/{checkpoint_id}.json"),
            checkpoint_id,
            prompt_index_at_compaction: prompt_index,
            auto_continue: None,
            schema_version: 1,
            created_at,
        };
        let notification = SessionNotification {
            session_id: actor.session_info.id.clone(),
            update: SessionUpdate::CompactionCheckpoint(Box::new(info)),
            meta: Some(actor.build_notification_meta()),
        };
        let marker = SessionUpdateEnvelope::from_update(
            &crate::session::storage::SessionUpdate::Xai(Box::new(notification)),
        )
        .map_err(|_| failed())?;
        let file = serde_json::to_vec(&file).map_err(|_| failed())?;
        if let Some(note) = &recent {
            let anchor = xai_grok_session_kernel::compaction::cold_summary("", note);
            if !canonical.ends_with(&anchor)
                || !items.iter().any(|i| i.text_content().contains(&anchor))
            {
                return Err(failed());
            }
        }
        self.publish(
            actor,
            CompactionCommit {
                current: self.guard(),
                operation_id: format!("compact:{}:{}", self.trigger, self.id),
                items,
                change: CompactionChange::Summary(Box::new(SummaryCommit {
                    checkpoint,
                    canonical,
                    native,
                    recent,
                    branch: self.branch.ids.clone(),
                    pairs: self.branch.pairs.clone(),
                    prompt_index,
                    file_id: *self.id.as_bytes(),
                    file,
                    marker: to_jsonl_bytes(&[marker]).map_err(|_| failed())?,
                })),
            },
        )
        .await
    }
}
