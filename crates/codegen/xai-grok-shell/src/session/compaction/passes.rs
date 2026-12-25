use super::*;
use xai_grok_sampler::SamplingClient;
use xai_grok_sampling_types::{HistoryProjector, ReplayAffinity};

pub(super) struct Summary {
    pub output: CompactOutput,
    pub recent: Option<String>,
    pub native: Option<ConversationItem>,
    pub usage: Option<xai_grok_sampling_types::TokenUsage>,
    pub source: ReplayAffinity,
}

pub(super) struct Passes<'a> {
    pub actor: &'a SessionActor,
    pub pin: &'a CompactionPin,
    pub client: SamplingClient,
    pub tools: CompactionToolSurface,
    pub tool_tokens: u64,
    pub prompt: String,
    pub attempts: u32,
    pub overflows: u32,
    pub lossy: bool,
}

impl Passes<'_> {
    async fn sample(
        &mut self,
        items: Vec<ConversationItem>,
        warm: bool,
    ) -> Result<CompactOutput, CompactFailure> {
        self.pin
            .check(self.actor)
            .await
            .map_err(CompactFailure::Deterministic)?;
        let client = if warm {
            prefix_reuse::warm_client(self.client.clone(), self.pin.prefix_binding)
        } else {
            self.client.clone()
        };
        let budget = self
            .actor
            .agent
            .borrow()
            .compaction_policy()
            .wall_clock_budget_secs;
        self.attempts += 1;
        let result = Box::pin(generate_session_compact(
            items,
            self.tool_tokens,
            self.tools.clone(),
            client,
            self.actor.session_info.id.clone(),
            &self.pin.turn.binding.config,
            self.actor.inference_idle_timeout,
            budget,
            self.actor.compaction.tool_choice,
            &self.pin.stop.token(),
        ))
        .await;
        self.pin
            .check(self.actor)
            .await
            .map_err(CompactFailure::Deterministic)?;
        result
    }

    async fn cold_pass(
        &mut self,
        mut items: Vec<ConversationItem>,
        instruction: &str,
    ) -> Result<CompactOutput, CompactFailure> {
        let window = self.pin.turn.binding.config.context_window.get();
        let budget = lossy_input_budget(window, self.tool_tokens);
        if !self.lossy
            && self.actor.compaction.verbatim_input
            && fitted_input_budget(window, self.tool_tokens) > 0
        {
            items = start_verbatim_compact_turns(items, self.tool_tokens, window).0;
        } else if xai_chat_state::estimate_conversation_tokens(&items) > budget {
            items = xai_chat_state::compaction_utils::fit_conversation_to_budget(items, budget);
        }
        let prompt = format!("{instruction}\n\n{}", self.prompt);
        let history = build_two_pass_pass1_history(&items, &prompt);
        match self.sample(history, false).await {
            Err(CompactFailure::Overflow(error)) => {
                // Rebudget only the immutable slice for this pass. Do not reopen
                // the warm path or silently discard a tail that arrived later.
                let tokens = xai_chat_state::estimate_conversation_tokens(&items);
                let fitted =
                    xai_chat_state::compaction_utils::fit_conversation_to_budget(items, tokens / 2);
                if fitted.is_empty()
                    || xai_chat_state::estimate_conversation_tokens(&fitted) >= tokens
                {
                    return Err(CompactFailure::Overflow(error));
                }
                self.overflows += 1;
                self.sample(build_two_pass_pass1_history(&fitted, &prompt), false)
                    .await
            }
            result => result,
        }
    }

    async fn warm(&mut self, source: &ReplayAffinity) -> Result<Option<Summary>, CompactFailure> {
        let pin = self.pin;
        if self
            .actor
            .agent
            .borrow()
            .compaction_policy()
            .remote_compaction_v2
            && self.client.supports_codex_compaction()
            && pin
                .turn
                .binding
                .config
                .max_completion_tokens
                .is_none_or(|cap| cap >= 20_000)
        {
            let system_len = pin
                .items
                .iter()
                .take_while(|row| matches!(row, ConversationItem::System(_)))
                .count();
            let (system, rest) = pin.items.split_at(system_len);
            let instructions = system
                .iter()
                .map(ConversationItem::text_content)
                .collect::<Vec<_>>()
                .join("\n\n");
            let request = self.tools.clone().compile(
                &pin.turn.binding.config,
                rest.to_vec(),
                &self.actor.session_info.id,
                None,
            );
            #[cfg(test)]
            {
                binding_tests::record_remote_request(&request);
                record_remote_v2_attempt(&request);
            }
            self.attempts += 1;
            let start = std::time::Instant::now();
            let token = pin.stop.token();
            let result = tokio::select! {
                biased;
                _ = token.cancelled() => return Err(CompactFailure::Cancelled),
                result = self.client.compact_codex_conversation(request, &instructions) => result,
            };
            let remote = match result {
                Err(error) if error.is_policy_refusal() => return Err(CompactFailure::Refusal),
                Err(_) => return Ok(None),
                Ok(response) => response,
            };
            let Some(content) = remote.summary.filter(|s| !s.trim().is_empty()) else {
                return Ok(None);
            };
            let mut native = remote.compaction_item;
            HistoryProjector::stamp(
                std::slice::from_mut(&mut native),
                source,
                pin.prefix_binding,
                &Default::default(),
            );
            return Ok(Some(Summary {
                source: source.clone(),
                recent: None,
                native: Some(native),
                usage: remote.usage.as_ref().map(codex_compaction_v2_token_usage),
                output: CompactOutput {
                    content,
                    truncated: false,
                    stop_reason: Some("stop".to_owned()),
                    ttft_ms: None,
                    stream_ms: Some(start.elapsed().as_millis() as u64),
                    delta_count: 0,
                    itl_max_ms: None,
                },
            }));
        }
        if !self.client.has_compaction_prefix() {
            return Ok(None);
        }
        let items = build_two_pass_pass1_history(&pin.items, &self.prompt);
        match self.sample(items, true).await {
            Ok(output) if !is_degenerate_summary(&output.content) => Ok(Some(Summary {
                output,
                source: source.clone(),
                recent: None,
                native: None,
                usage: None,
            })),
            Err(error @ (CompactFailure::Refusal | CompactFailure::Cancelled)) => Err(error),
            _ => Ok(None),
        }
    }

    pub(super) async fn summarize(&mut self) -> Result<Summary, CompactFailure> {
        let pin = self.pin;
        let request = self.tools.clone().compile(
            &pin.turn.binding.config,
            pin.items.clone(),
            &self.actor.session_info.id,
            None,
        );
        let mut source = self.client.replay_affinity(&request);
        pin.check(self.actor)
            .await
            .map_err(CompactFailure::Deterministic)?;
        let warm = if source.opaque_compatible(&source) {
            self.warm(&source).await?
        } else {
            // Unattributed transports can produce neutral text only. A unique
            // scope prevents this receipt from matching any subsequent route.
            if source.account_scope.is_empty() {
                source.account_scope = format!("unattributed:{}", pin.id);
            }
            None
        };
        pin.check(self.actor)
            .await
            .map_err(CompactFailure::Deterministic)?;
        if let Some(summary) = warm {
            return Ok(summary);
        }
        let split = pin
            .branch
            .split(&pin.items)
            .map_err(|_| CompactFailure::Deterministic(SessionActor::unacked_compaction_error()))?;
        let (older, recent) = pin.items.split_at(split);
        let systems = || {
            older
                .iter()
                .take_while(|item| matches!(item, ConversationItem::System(_)))
                .cloned()
                .collect::<Vec<_>>()
        };
        let older_note = self
            .cold_pass(older.to_vec(), "Summarize the older history.")
            .await?;
        let mut recent_items = systems();
        recent_items.extend_from_slice(recent);
        let recent_note = self
            .cold_pass(
                recent_items,
                "Record recent state, unresolved work and the latest user intent exactly.",
            )
            .await?
            .content;
        let mut merge = systems();
        merge.push(ConversationItem::user_meta(older_note.content));
        merge.push(ConversationItem::user_meta(recent_note.clone()));
        let mut output = self.cold_pass(merge, "Merge the older history using the recent note to resolve conflicts. The recent note will be appended verbatim.").await?;
        let cleaned = xai_chat_state::compaction_utils::format_compact_summary(&output.content);
        if cleaned.trim().is_empty() {
            return Err(CompactFailure::Deterministic(
                acp::Error::internal_error().data("empty merged summary"),
            ));
        }
        output.content = xai_grok_session_kernel::compaction::cold_summary(&cleaned, &recent_note);
        Ok(Summary {
            output,
            source,
            recent: Some(recent_note),
            native: None,
            usage: None,
        })
    }
}
