//! Mutation handlers for the ChatStateActor.

use std::collections::HashMap;

use xai_grok_sampling_types::{
    ContentPart, ConversationItem, DanglingToolCallReason, dedup_duplicate_tool_results,
    repair_dangling_tool_calls_stamped, synthetic_dangling_result_text,
};

use super::ChatStateActor;
use super::request_builder::HARD_CLEAR_PLACEHOLDER;
use crate::events::ChatStateEvent;
use crate::types::ChatStateSnapshot;

/// Static string label for tracing on `ConversationItem` (avoids pulling
/// the `Role` enum into the format string).
fn item_kind_str(item: &ConversationItem) -> &'static str {
    match item {
        ConversationItem::System(_) => "system",
        ConversationItem::User(_) => "user",
        ConversationItem::Assistant(_) => "assistant",
        ConversationItem::ToolResult(_) => "tool_result",
        ConversationItem::BackendToolCall(_) => "backend_tool_call",
        ConversationItem::Reasoning(_) => "reasoning",
        ConversationItem::Discovery { .. } => "discovery",
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum HistoryRewrite {
    IntegrityRepair,
    RetainedPrune,
}

/// A candidate owned by the reducer until the storage owner accepts the exact
/// conversation it was built on. Commands may append to this prefix while
/// preparing a repair, so keep that tail when installing the replacement.
pub(super) struct PendingRewrite {
    base: crate::CompactionSnapshot,
    items: Vec<ConversationItem>,
    compaction: bool,
    reseed: bool,
}

impl ChatStateActor {
    pub(super) fn note_history_change(&mut self) {
        self.state.history_revision = self.state.history_revision.saturating_add(1);
    }

    pub(super) fn rewrite_history(
        &mut self,
        kind: HistoryRewrite,
        mutate: impl FnOnce(&mut Vec<ConversationItem>) -> usize,
    ) -> usize {
        if self.persistence.acked_history_rewrites() {
            let mut items = self.state.pending_rewrite.as_ref().map_or_else(
                || self.state.conversation.clone(),
                |pending| pending.items.clone(),
            );
            let changed = mutate(&mut items);
            if changed > 0 {
                if let Some(pending) = &mut self.state.pending_rewrite {
                    pending.items = items;
                } else {
                    self.stage_rewrite(items, false, false);
                }
            }
            return 0;
        }
        let rebase = matches!(kind, HistoryRewrite::IntegrityRepair);
        if rebase {
            self.snapshot_turn_slice();
        }
        let changed = mutate(&mut self.state.conversation);
        if changed > 0 {
            self.note_history_change();
            self.persistence.replace_history(&self.state.conversation);
        }
        if rebase {
            self.rebase_turn_capture_offset();
        }
        changed
    }

    pub(super) fn stage_rewrite(
        &mut self,
        items: Vec<ConversationItem>,
        compaction: bool,
        reseed: bool,
    ) {
        self.state.pending_rewrite = Some(PendingRewrite {
            base: crate::CompactionSnapshot::of(&self.state.conversation),
            items,
            compaction,
            reseed,
        });
    }

    pub(super) async fn settle_history_rewrite(&mut self) -> bool {
        let Some(mut pending) = self.state.pending_rewrite.take() else {
            return true;
        };
        let before = &self.state.conversation;
        if !pending.base.is_prefix_of(before) {
            return false;
        }
        let expected = if let Some(tail) = before
            .get(pending.base.len..)
            .filter(|items| !items.is_empty())
        {
            pending.items.extend_from_slice(tail);
            crate::CompactionSnapshot::of(before)
        } else {
            pending.base
        };
        // The local FIFO owns reconciliation. Cancelling an in-flight receipt
        // here would let the next command race a write that can still land.
        match self
            .persistence
            .persist_history_rewrite_and_ack(expected, pending.items.clone())
            .await
        {
            Ok(Ok(())) => {
                self.install_rewritten_conversation(
                    pending.items,
                    pending.compaction,
                    pending.reseed,
                );
                true
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "history rewrite refused");
                false
            }
            Err(_) => {
                tracing::error!("history rewrite acknowledgement lost");
                false
            }
        }
    }
    /// kp-compact-race, kp-compact-window: carry the window into `image`. The compaction's image
    /// is built from a read at `snapshot_len`, and its replace takes the whole conversation as its
    /// base, so every item memory took after the first `snapshot_len` items would otherwise be
    /// dropped: a result leaves its call unanswered, and a new assistant tool call with its result
    /// is lost, so the turn's later results come back as orphans.
    ///
    /// The window is taken in conversation order. A tool result is kept only when its call is
    /// present, either in the image or carried earlier in the window, and the call has no result
    /// there yet; a result whose call the image holds goes right after that call's group (see
    /// the end of the retained call group), and one whose call came from the window follows it the same
    /// way. A result for a call the compaction summarised has nothing to answer and is left out.
    /// Every other item goes at the end of the image, in order: it happened after everything the
    /// image holds.
    ///
    /// `false` when memory no longer starts with the items the snapshot digested: shorter, or
    /// rewritten under the compaction. An integrity repair (a synthetic result inserted, a
    /// duplicate result removed) in that prefix shifts every later index, so `memory[len..]` would
    /// carry an item the summary covers or drop one it does not.
    pub(super) fn carry_window_after_snapshot(
        &self,
        image: &mut Vec<ConversationItem>,
        snapshot: &crate::CompactionSnapshot,
    ) -> bool {
        if !snapshot.is_prefix_of(&self.state.conversation) {
            return false;
        }
        let Some(window) = self.state.conversation.get(snapshot.len..) else {
            return false;
        };
        crate::CompactionSnapshot::append_window(image, window);
        true
    }

    pub(super) fn replace_conversation_guarded(&mut self, items: Vec<ConversationItem>) {
        self.replace_conversation(items, false);
    }
    /// Memory takes a committed rewrite; a compaction or a full replace also reseeds token totals.
    fn install_rewritten_conversation(
        &mut self,
        items: Vec<ConversationItem>,
        compaction: bool,
        reseed: bool,
    ) {
        self.snapshot_turn_slice();
        if compaction && let Some(cap) = &mut self.state.turn_capture {
            cap.compaction_occurred = true;
        }
        let base_estimate = super::state::estimate_conversation_tokens(&items);
        let estimated_tokens = reseed.then(|| self.reseed_total_tokens(base_estimate));
        self.state.conversation = items;
        self.note_history_change();
        if let Some(estimated_tokens) = estimated_tokens {
            self.state.estimated_tokens_since_model = 0;
            self.state.total_tokens = estimated_tokens;
            self.state.estimate_at_last_response = base_estimate;
        }
        self.rebase_turn_capture_offset();
        self.send_event(ChatStateEvent::ConversationReset {
            new_len: self.state.conversation.len(),
        });
        if let Some(total_tokens) = estimated_tokens {
            self.send_event(ChatStateEvent::TokensUpdated { total_tokens });
        }
    }

    /// Include every sibling and delivered result of a live search. The
    /// compaction window carries anything at or beyond the snapshot cut.
    pub(super) fn live_pending_discovery_items(&self, before: usize) -> Vec<ConversationItem> {
        let items = &self.state.conversation;
        let indices = xai_grok_sampling_types::tool_search::pending_discovery_indices(items);
        let Some(first) = indices.first().copied() else {
            return Vec::new();
        };
        let mut clients = std::collections::HashSet::<&str>::new();
        let mut retained = Vec::new();
        for (index, item) in items.iter().take(before).enumerate().skip(first) {
            let keep = match item {
                ConversationItem::Assistant(assistant) if !assistant.tool_calls.is_empty() => {
                    clients.extend(assistant.tool_calls.iter().map(|call| call.id.as_ref()));
                    true
                }
                ConversationItem::ToolResult(result) => {
                    clients.remove(result.tool_call_id.as_str())
                }
                _ => indices.binary_search(&index).is_ok(),
            };
            if keep {
                retained.push(item.clone());
            }
        }
        retained
    }

    /// Install a completed attempt as a single accepted group. No tool may
    /// be dispatched and no deferred schema may be exposed before this ack.
    pub(super) async fn accept_attempt(
        &mut self,
        mut items: Vec<ConversationItem>,
        usage_reported: bool,
    ) -> bool {
        items.retain(|item| !self.is_late_tool_result(item));
        if !items.is_empty()
            && !matches!(
                self.persistence.persist_attempt_and_ack(&items).await,
                Ok(Ok(()))
            )
        {
            return false;
        }
        for item in items {
            if !usage_reported
                || item
                    .discovery()
                    .is_some_and(|search| search.is_client_output())
            {
                self.state.estimated_tokens_since_model +=
                    super::state::estimate_item_tokens(&item);
            }
            self.state.conversation.push(item);
            self.note_history_change();
        }
        true
    }
    /// Repair dangling tool calls (assistant call IDs with no `ToolResult`) and persist.
    /// Idempotent. Only call at write boundaries where the previous turn is over.
    /// Do not call from read handlers — concurrent tool execution would look dangling.
    pub(super) fn ensure_conversation_integrity(&mut self) {
        self.ensure_conversation_integrity_with_reason(DanglingToolCallReason::UserCancelled);
    }

    /// Like [`Self::ensure_conversation_integrity`] but takes an explicit reason.
    pub(super) fn ensure_conversation_integrity_with_reason(
        &mut self,
        reason: DanglingToolCallReason,
    ) {
        self.ensure_conversation_integrity_answering(reason, HashMap::new());
    }

    fn ensure_conversation_integrity_answering(
        &mut self,
        reason: DanglingToolCallReason,
        mut answers: HashMap<String, String>,
    ) {
        let stamp = Some(xai_grok_sampling_types::ToolResultRepair::from(reason));
        self.rewrite_history(HistoryRewrite::IntegrityRepair, |conversation| {
            let deduped = dedup_duplicate_tool_results(conversation);
            if deduped > 0 {
                tracing::info!(
                    deduped_count = deduped,
                    "Removed duplicate tool results in conversation"
                );
            }
            // add31: stamp only the synthesized fallback, never a supplied answer.
            let repaired = repair_dangling_tool_calls_stamped(conversation, |id, name| {
                match answers.remove(id) {
                    Some(answer) => (answer, None),
                    None => (synthetic_dangling_result_text(name, reason), stamp),
                }
            });
            if repaired > 0 || deduped > 0 {
                tracing::info!(
                    repaired_count = repaired,
                    "Repaired dangling tool calls in conversation"
                );
            }
            repaired + deduped
        });
        if !answers.is_empty() {
            tracing::debug!(
                leftover = answers.len(),
                "answers for tool calls that already had a result were not written"
            );
        }
    }

    /// Repair dangling tool calls after a harness-initiated halt so the on-disk tail is clean.
    /// The next push repairs the same way lazily as a backstop.
    pub(super) fn repair_dangling_after_harness_halt(
        &mut self,
        class: &'static str,
        answers: HashMap<String, String>,
    ) {
        self.pop_stranded_continue_reminder();
        self.ensure_conversation_integrity_answering(
            DanglingToolCallReason::HarnessHalted { class },
            answers,
        );
    }

    /// Drop a trailing continue reminder whose continuation will never sample.
    /// Only where the turn is known dead — a live reminder must survive integrity repair.
    /// `IntegrityRepair` leaves token totals untouched, so the reminder's estimate lingers until reseed.
    pub(super) fn pop_stranded_continue_reminder(&mut self) {
        if !matches!(
            self.state.conversation.last(),
            Some(xai_grok_sampling_types::ConversationItem::User(u))
                if u.synthetic_reason
                    == xai_grok_sampling_types::SyntheticReason::LengthContinue
        ) {
            return;
        }
        self.rewrite_history(HistoryRewrite::IntegrityRepair, |conversation| {
            let mut stranded = 0;
            while matches!(
                conversation.last(),
                Some(xai_grok_sampling_types::ConversationItem::User(u))
                    if u.synthetic_reason
                        == xai_grok_sampling_types::SyntheticReason::LengthContinue
            ) {
                conversation.pop();
                stranded += 1;
            }
            tracing::info!(stranded, "Dropped stranded length-continue reminder");
            stranded
        });
    }

    /// Out-of-band history repair: run [`crate::compaction_utils::repair_history`] and persist.
    /// Unlike integrity repair, this also removes orphaned `ToolResult`s that brick sessions with 400s.
    /// `dry_run` only reports.
    pub(super) fn repair_history(
        &mut self,
        dry_run: bool,
    ) -> crate::compaction_utils::HistoryRepairReport {
        if dry_run {
            let mut copy = self.state.conversation.clone();
            return crate::compaction_utils::repair_history(&mut copy);
        }
        let mut items = self.state.conversation.clone();
        let report = crate::compaction_utils::repair_history(&mut items);
        if report.changed() {
            tracing::warn!(
                duplicates_removed = report.duplicates_removed,
                stripped_tool_result_ids = ?report.stripped_tool_result_ids,
                synthetic_results_inserted = report.synthetic_results_inserted,
                "History repair modified the conversation"
            );
            // The command replies after the replacement commits and token totals are reseeded.
            self.replace_conversation_guarded(items);
        }
        report
    }

    /// Make memory match the disk-authoritative switch for one generation.
    pub(super) fn converge_working_directory_switch(
        &mut self,
        generation: u64,
        authoritative: ConversationItem,
    ) {
        let existing = self
            .state
            .conversation
            .iter_mut()
            .find(|item| item.working_directory_switch_generation() == Some(generation));
        if let Some(existing) = existing {
            let old_tokens = super::state::estimate_item_tokens(existing);
            let new_tokens = super::state::estimate_item_tokens(&authoritative);
            self.state.estimated_tokens_since_model = if new_tokens >= old_tokens {
                self.state
                    .estimated_tokens_since_model
                    .saturating_add(new_tokens - old_tokens)
            } else {
                self.state
                    .estimated_tokens_since_model
                    .saturating_sub(old_tokens - new_tokens)
            };
            *existing = authoritative;
        } else {
            self.state.estimated_tokens_since_model +=
                super::state::estimate_item_tokens(&authoritative);
            self.state.conversation.push(authoritative);
        }
        self.note_history_change();
    }

    /// Push any conversation item (user, assistant, or tool result) and persist it.
    pub(super) fn push_message(&mut self, item: ConversationItem) {
        let count_in_delta = !matches!(item, ConversationItem::Assistant(_));
        if count_in_delta {
            let estimated_tokens = super::state::estimate_item_tokens(&item);
            self.state.estimated_tokens_since_model += estimated_tokens;
            tracing::debug!(
                item_kind = item_kind_str(&item),
                estimated_tokens_delta = estimated_tokens,
                estimated_total = self.state.total_tokens + self.state.estimated_tokens_since_model,
                model_reported_total = self.state.total_tokens,
                "ChatState: push_message updated estimated_tokens_since_model"
            );
        }
        self.persist_and_push_message(item);
    }

    /// Push a tool result, keeping the first result for a call.
    /// A result for a call that already has one (a late real result after a
    /// cancel or harness halt answered it) is neither persisted nor appended:
    /// the model already saw the first answer, and the cancel stamp and ledger
    /// stay with it. Not in [`Self::push_message`], which assistant pushes share.
    pub(super) fn push_tool_result(&mut self, item: ConversationItem) {
        if self.is_late_tool_result(&item) {
            return;
        }
        self.push_message(item);
    }

    /// The keep-first check shared by every append path that can carry a
    /// `ToolResult`: [`Self::push_tool_result`], model output and the
    /// user-message pushes. Logs and returns `true` when `item` is a
    /// result for a call that already has one. (b′) in the integrity pass is the
    /// backstop for anything installed wholesale (load, replace, compaction).
    fn is_late_tool_result(&self, item: &ConversationItem) -> bool {
        let ConversationItem::ToolResult(result) = item else {
            return false;
        };
        if !xai_grok_sampling_types::tool_call_has_result(
            &self.state.conversation,
            &result.tool_call_id,
        ) {
            return false;
        }
        tracing::info!(
            tool_call_id = %result.tool_call_id,
            "Dropped a late tool result: the call already has a result (keep-first)"
        );
        true
    }

    /// Persist model output already included in the provider's usage total.
    pub(super) fn push_model_output(&mut self, item: ConversationItem) {
        if self.is_late_tool_result(&item) {
            return;
        }
        self.persist_and_push_message(item);
    }

    /// Persist model output whose provider response omitted usage.
    pub(super) fn push_unreported_model_output(&mut self, item: ConversationItem) {
        if self.is_late_tool_result(&item) {
            return;
        }
        self.state.estimated_tokens_since_model += super::state::estimate_item_tokens(&item);
        self.persist_and_push_message(item);
    }

    fn persist_and_push_message(&mut self, item: ConversationItem) {
        self.persistence.persist_message(&item);
        self.state.conversation.push(item);
        self.note_history_change();
    }

    /// Push a user message, repairing dangling tool calls first so cancel/crash tails stay consistent.
    /// Also runs [`prune_retained_conversation`] to hard-clear very old tool results in memory.
    pub(super) fn push_user_message(&mut self, item: ConversationItem) {
        self.push_user_message_with_repair_reason(item, DanglingToolCallReason::UserCancelled);
    }

    /// Like [`Self::push_user_message`] but takes an explicit repair reason.
    pub(super) fn push_user_message_with_repair_reason(
        &mut self,
        item: ConversationItem,
        reason: DanglingToolCallReason,
    ) {
        // Checked before integrity repair, so a result that answers a still-dangling
        // call is appended exactly as before; only a second result is dropped.
        if self.is_late_tool_result(&item) {
            return;
        }
        // A turn-starting or mid-turn user item landing on a trailing continue reminder
        // means the continuation is dead — the stranded reminder must not sit before the new instruction.
        // A live reminder is never trailing here: its continuation is still in flight.
        {
            use xai_grok_sampling_types::SyntheticReason as R;
            if matches!(
                &item,
                ConversationItem::User(u)
                    if u.synthetic_reason.starts_prompt_turn()
                        || matches!(
                            u.synthetic_reason,
                            R::AutoRecovery
                                | R::StopHookFeedback
                                | R::GoalSummary
                                | R::WorkingDirectorySwitch
                                | R::Interjection
                        )
            ) {
                self.pop_stranded_continue_reminder();
            }
        }
        self.ensure_conversation_integrity_with_reason(reason);
        let estimated_tokens = super::state::estimate_item_tokens(&item);
        self.state.estimated_tokens_since_model += estimated_tokens;
        tracing::debug!(
            item_kind = item_kind_str(&item),
            estimated_tokens_delta = estimated_tokens,
            estimated_total = self.state.total_tokens + self.state.estimated_tokens_since_model,
            model_reported_total = self.state.total_tokens,
            "ChatState: push_user_message updated estimated_tokens_since_model"
        );
        self.persistence.persist_message(&item);
        self.state.conversation.push(item);
        self.note_history_change();
        self.prune_retained_conversation();
    }

    /// Eagerly hard-clear tool results from very old turns in the retained conversation.
    /// Unlike API-copy pruning, this mutates `self.state.conversation` after every user turn.
    /// `updates.jsonl` is never touched, so replay stays intact; synthetic User items raise the age threshold.
    pub(super) fn prune_retained_conversation(&mut self) -> usize {
        if !self.pruning_config.enabled {
            return 0;
        }
        // Fast exit: not enough turns have elapsed for any hard-clear to apply.
        if self.state.prompt_index < self.pruning_config.hard_clear_age_turns {
            return 0;
        }

        // Synthetic User items are not real turns (they do not increment `prompt_index`).
        // Raise the clearing threshold by their count so a result is never cleared before
        // `hard_clear_age_turns` real turns have elapsed.
        let total_user_items = self
            .state
            .conversation
            .iter()
            .filter(|i| matches!(i, ConversationItem::User(_)))
            .count();
        let synthetic_count = total_user_items.saturating_sub(self.state.prompt_index);
        let effective_threshold = self
            .pruning_config
            .hard_clear_age_turns
            .saturating_add(synthetic_count);

        let before_bytes = self.conversation_content_bytes();
        let cleared = self.rewrite_history(HistoryRewrite::RetainedPrune, |conversation| {
            let mut cleared = 0usize;
            let mut turn_from_end: usize = 0;
            let mut seen_first_user = false;

            for item in conversation.iter_mut().rev() {
                if matches!(item, ConversationItem::User(_)) {
                    if seen_first_user {
                        turn_from_end += 1;
                    }
                    seen_first_user = true;
                    continue;
                }

                let ConversationItem::ToolResult(tr) = item else {
                    continue;
                };

                if turn_from_end < effective_threshold {
                    continue;
                }

                if tr.content.as_ref() != HARD_CLEAR_PLACEHOLDER {
                    tr.content = std::sync::Arc::<str>::from(HARD_CLEAR_PLACEHOLDER);
                    cleared += 1;
                }
            }
            cleared
        });

        if cleared > 0 {
            let after_bytes = self.conversation_content_bytes();
            tracing::debug!(
                hard_cleared = cleared,
                bytes_freed = before_bytes.saturating_sub(after_bytes),
                conversation_len = self.state.conversation.len(),
                "ChatState: in-memory tool-result prune"
            );
        }

        cleared
    }

    /// Approximate byte footprint of all string content in the conversation.
    /// Used for before/after measurement logging when pruning runs.
    fn conversation_content_bytes(&self) -> usize {
        self.state
            .conversation
            .iter()
            .map(item_content_bytes)
            .sum()
    }
}

/// One item's byte footprint for `ChatStateActor::conversation_content_bytes`, split out
/// so the per-variant accounting — which is a decision, not arithmetic — is testable
/// without driving the actor (cut review R2L2-10).
fn item_content_bytes(item: &ConversationItem) -> usize {
    match item {
        ConversationItem::System(s) => s.content.len(),
        ConversationItem::User(u) => u
            .content
            .iter()
            .map(|p| match p {
                ContentPart::Text { text } => text.len(),
                ContentPart::Image { url } => url.len(),
            })
            .sum::<usize>(),
        ConversationItem::Assistant(a) => a.content.len(),
        ConversationItem::ToolResult(tr) => tr.content.len(),
        ConversationItem::BackendToolCall(b) => b.text_summary().len(),
        ConversationItem::Reasoning(r) => {
            xai_grok_sampling_types::reasoning_item_text(r).len()
                + r.encrypted_content.as_deref().map(str::len).unwrap_or(0)
        }
        // The whole payload, not the ~30-byte summary: this number is the
        // before/after signal for the retained-prune pass, and a
        // `tool_search_output` carries the loaded tool definitions — charging
        // it at its summary would report a multi-KB retained item as noise and
        // hide exactly the weight the prune is measured against.
        ConversationItem::Discovery { item } => item.estimated_model_visible_len(),
    }
}

impl ChatStateActor {
    /// Record accumulated token usage and emit an event.
    pub(super) fn record_token_usage(&mut self, total_tokens: u64) {
        self.state.estimated_tokens_since_model = 0;
        self.state.estimate_at_last_response =
            super::state::estimate_conversation_tokens(&self.state.conversation);
        self.state.total_tokens = total_tokens;
        self.send_event(ChatStateEvent::TokensUpdated { total_tokens });
    }

    /// Stash the per-turn `TokenUsage` from the most recent model response.
    /// No event is emitted — this slot is read on demand at `PromptResponse`
    /// construction time, not pushed to subscribers.
    pub(super) fn record_last_turn_usage(&mut self, usage: xai_grok_sampling_types::TokenUsage) {
        self.state.last_turn_usage = Some(usage);
    }

    pub(super) fn record_model_call_usage(
        &mut self,
        model_id: Option<String>,
        usage: &xai_grok_sampling_types::TokenUsage,
        api_duration_ms: Option<u64>,
        cost_usd_ticks: Option<i64>,
    ) {
        let model_key = match model_id.as_deref() {
            Some(id) if !id.is_empty() => id,
            _ => self.state.sampling_config.model.as_str(),
        }
        .to_owned();
        self.state
            .prompt_usage
            .get_or_insert_default()
            .record_main_loop_call(&model_key, usage, api_duration_ms, cost_usd_ticks);
        self.state.session_usage.record_main_loop_call(
            &model_key,
            usage,
            api_duration_ms,
            cost_usd_ticks,
        );
    }

    pub(super) fn record_subagent_usage(
        &mut self,
        by_model: &[(String, crate::usage::UsageTotals)],
        attribute_to_prompt: bool,
        incomplete: bool,
    ) {
        if by_model.is_empty() && !incomplete {
            return;
        }
        if attribute_to_prompt {
            self.state
                .prompt_usage
                .get_or_insert_default()
                .record_subagent(by_model, incomplete);
        }
        // The session ledger always folds, even when usage is not attributable to the open prompt.
        // Reporting that gap is the coordinator's sticky flag — never mark a different live prompt's ledger.
        self.state
            .session_usage
            .record_subagent(by_model, incomplete);
    }

    pub(super) fn mark_usage_incomplete(&mut self, prompt: bool, session: bool) {
        if prompt {
            self.state
                .prompt_usage
                .get_or_insert_default()
                .mark_incomplete();
        }
        if session {
            self.state.session_usage.mark_incomplete();
        }
    }

    pub(super) fn increment_prompt_index(&mut self) {
        self.state.prompt_usage = None;
        self.state.prompt_index += 1;
        self.send_event(ChatStateEvent::PromptIndexChanged {
            new_index: self.state.prompt_index,
        });
    }

    /// Reseed `total_tokens` after a conversation rewrite.
    /// Scales `base_estimate` by the provider-confirmed ratio, capped at the pre-rewrite total.
    pub(super) fn reseed_total_tokens(&self, base_estimate: u64) -> u64 {
        // kp-bud: the cap is the full estimate, model-reported total plus the delta since it
        // (formal HANDOFF-formal-kpbud-compaction-discovery.md section B). Capping at
        // `total_tokens` alone dropped a delta a reconcile or a push had added.
        let pre_replace_total = self.state.total_tokens;
        let pre_replace_estimate = self
            .state
            .total_tokens
            .saturating_add(self.state.estimated_tokens_since_model);
        let mut estimated_tokens =
            if pre_replace_total > 0 && self.state.estimate_at_last_response > 0 {
                let ratio = pre_replace_total as f64 / self.state.estimate_at_last_response as f64;
                (base_estimate as f64 * ratio).round() as u64
            } else {
                base_estimate
            };
        // Over-counting fires premature compaction; an under-count self-heals
        // on the next model response.
        if pre_replace_total > 0 {
            estimated_tokens = estimated_tokens.min(pre_replace_estimate);
        }
        estimated_tokens
    }

    /// Replace the entire conversation, persist, re-estimate `total_tokens`, and emit reset events.
    /// `is_compaction` only marks the turn capture; the reseed math is the same for every rewrite.
    pub(super) fn replace_conversation(
        &mut self,
        items: Vec<ConversationItem>,
        is_compaction: bool,
    ) {
        if self.persistence.acked_history_rewrites() {
            self.stage_rewrite(items, is_compaction, true);
        } else {
            self.persistence.replace_history(&items);
            self.install_rewritten_conversation(items, is_compaction, true);
        }
    }

    /// Atomically swap the leading `System` message with `prompt` (or insert one).
    /// Runs in the actor loop so it serializes with turn pushes — no lost-update on mid-turn reconnect.
    /// Clone, do not `mem::take`: `replace_conversation` snapshots the turn-capture tail first.
    pub(super) fn replace_system_head(&mut self, prompt: &str) -> bool {
        if let Some(ConversationItem::System(sys)) = self.state.conversation.first()
            && crate::conversation_util::canonical_system_prompt_eq(sys.content.as_ref(), prompt)
        {
            return false;
        }
        let mut conversation = self.state.conversation.clone();
        let changed =
            crate::conversation_util::replace_or_insert_system_head(&mut conversation, prompt);
        debug_assert!(changed, "head mismatch must produce a change");
        self.replace_conversation(conversation, false);
        changed
    }

    /// Restore all state fields from a snapshot.
    pub(super) fn restore_snapshot(&mut self, snap: ChatStateSnapshot) {
        self.state.install_generation = self.state.install_generation.saturating_add(1);
        self.state.sampling_config = snap.sampling_config.clone();
        self.state.credentials = snap.credentials.clone();
        self.restore_history(snap);
    }

    pub(super) fn restore_history(&mut self, snap: ChatStateSnapshot) {
        self.snapshot_turn_slice();
        // Harness trace buffers are transient (not part of the snapshot) and
        // intentionally survive a restore — see `replace_conversation`.
        self.state.conversation = snap.conversation;
        self.note_history_change();
        self.rebase_turn_capture_offset();
        self.state.prompt_index = snap.prompt_index;
        self.state.total_tokens = snap.total_tokens;
        self.state.estimated_tokens_since_model = 0;
        self.state.estimate_at_last_response = if snap.estimate_at_last_response > 0 {
            snap.estimate_at_last_response
        } else {
            super::state::estimate_conversation_tokens(&self.state.conversation)
        };
        self.state.agent_edited_paths = snap.agent_edited_paths;
        self.state.prompt_texts = snap.prompt_texts;
        self.state.stream_start_ms = snap.stream_start_ms;
        self.state.turn_start_ms = snap.turn_start_ms;
        self.state.last_compaction_prompt_index = snap.last_compaction_prompt_index;
        // Drop abandoned prompt billing; session ledger is lifetime.
        self.state.prompt_usage = None;
    }

    /// If turn capture is active, append the current turn's tail items into
    /// `pre_replacement_messages` before an in-place mutation shifts or drops them.
    pub(super) fn snapshot_turn_slice(&mut self) {
        if let Some(cap) = &mut self.state.turn_capture {
            cap.pre_replacement_messages
                .extend_from_slice(Self::turn_tail(
                    &self.state.conversation,
                    cap.turn_start_offset,
                ));
        }
    }

    /// Re-base an active turn capture's start offset to the current conversation
    /// length after an in-place mutation, keeping the tail slice valid.
    pub(super) fn rebase_turn_capture_offset(&mut self) {
        if let Some(cap) = &mut self.state.turn_capture {
            cap.turn_start_offset = self.state.conversation.len();
        }
    }

    /// Fail-safe `conversation[offset..]` for turn capture.
    /// An out-of-range offset yields an empty slice — a raw index here SIGABRT-crashed a live CLI.
    /// Loud in dev via `debug_assert!`, with a prod breadcrumb via `error!`.
    pub(super) fn turn_tail(
        conversation: &[ConversationItem],
        offset: usize,
    ) -> &[ConversationItem] {
        debug_assert!(
            offset <= conversation.len(),
            "turn_start_offset {offset} > len {}",
            conversation.len()
        );
        conversation.get(offset..).unwrap_or_else(|| {
            tracing::error!(
                offset,
                len = conversation.len(),
                "turn-capture offset past conversation end; trace tail dropped"
            );
            &[]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::item_content_bytes;
    use xai_grok_sampling_types::ConversationItem;

    /// A realistic loaded-tool set: the payload a `tool_search_output` carries back
    /// after the provider answers a search.
    fn loaded_set_output() -> ConversationItem {
        use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;
        let tools: Vec<serde_json::Value> = (0..40)
            .map(|i| {
                serde_json::json!({
                    "type": "function",
                    "name": format!("crm_prune_fixture_tool_{i:02}"),
                    "parameters": { "type": "object", "properties": {
                        "customer_id": { "type": "string" } } }
                })
            })
            .collect();
        ConversationItem::Discovery {
            item: ToolSearchItem::from_wire(serde_json::json!({
                "type": "tool_search_output",
                "id": "tso_prune_fixture",
                "call_id": "call_prune_fixture",
                "status": "completed",
                "execution": "client",
                "tools": tools
            }))
            .expect("fixture is a tool_search item"),
        }
    }

    /// The retained-prune before/after signal must charge a discovery row at its whole
    /// payload. Charging it at the bounded summary reports a multi-KB retained item as
    /// noise and hides exactly the weight the prune is measured against (cut review
    /// R2L2-10: this arm was booked as "no behavioural claim" with no test).
    #[test]
    fn the_prune_charge_of_a_discovery_row_is_its_payload_not_its_summary() {
        let item = loaded_set_output();
        let payload = item
            .discovery()
            .expect("fixture is a discovery row")
            .estimated_model_visible_len();
        assert!(
            payload > 4_000,
            "fixture must be a realistically large loaded set, got {payload} bytes"
        );
        assert_eq!(item_content_bytes(&item), payload, "the payload is the charge");
        assert!(
            item_content_bytes(&item) > item.text_content().len(),
            "the summary must never be the charge: summary {} bytes vs charge {}",
            item.text_content().len(),
            payload
        );
    }
}
