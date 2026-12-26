//! Session initialization concern for `SessionActor`.
//! Covers `initialize`, prefix readiness, skills reload and reminders, session info, and model-metadata refresh.
use super::*;
use xai_grok_tools::types::skill_discovery_tracker::SkillUpdateKind;
impl SessionActor {
    /// `true` for session-based ACP auth methods.
    fn is_session_based_auth(&self) -> bool {
        self.auth_method_id
            .load()
            .as_deref()
            .is_some_and(crate::agent::auth_method::is_session_based_method)
    }
    pub(super) fn to_acp_error(&self, err: SamplingError) -> acp::Error {
        if err.is_auth_error() {
            let method_guard = self.auth_method_id.load();
            let method = method_guard.as_deref();
            let msg = if method.is_some_and(crate::agent::auth_method::is_session_based_method) {
                crate::agent::auth_method::AUTH_ERROR_SESSION_EXPIRED
            } else {
                crate::agent::auth_method::AUTH_ERROR_API_KEY
            };
            xai_grok_telemetry::unified_log::error(
                "sampling auth error",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "method": method.map(|id| id.0.as_ref()),
                    "error": format!("{err}"),
                })),
            );
            return acp::Error::auth_required().data(msg);
        }
        map_sampling_err_to_acp(err)
    }
    /// Set up `[system, skill_reminder?]`; the prefix is deferred to background.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn initialize(&self, system_prompt: String) {
        let bridge = self.agent.borrow().tool_bridge().clone();
        bridge.on_skill_discovery_clear().await;
        save_system_prompt(&self.session_info, &system_prompt);
        let system_message = ConversationItem::system(system_prompt);
        let mut messages = vec![system_message];
        if let Some(effects) = self.inject_baseline_skill_reminder(&mut messages).await
            && effects.send_available_commands
        {
            self.send_available_commands_update(AdvertiseTrigger::SessionStart)
                .await;
        }
        self.chat_state_handle
            .replace_conversation(messages.clone());
        persist_chat_history_jsonl_sync(&self.session_info, &messages);
    }
    /// Idempotent: strips any existing baseline skill reminder before injecting.
    /// `rewrite_zero_turn_prefix` keeps the inherited reminder unless the target renders inline.
    /// Without the strip, a rebuild from one reminder-using agent to another would list the baseline twice.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn inject_baseline_skill_reminder(
        &self,
        conversation: &mut Vec<ConversationItem>,
    ) -> Option<xai_grok_tools::types::skill_discovery_tracker::SkillUpdateEffects> {
        let bridge = self.agent.borrow().tool_bridge().clone();
        let is_cursor = self.is_cursor_harness();
        if is_cursor {
            bridge.set_skill_listing_xml_format(true).await;
        }
        conversation.retain(|item| {
            !matches!(
                item,
                ConversationItem::User(u)
                    if u.synthetic_reason
                        == xai_grok_sampling_types::SyntheticReason::SystemReminder
            )
        });
        let effects = bridge.apply_pending_skill_update().await;
        let skill_text = effects.as_ref().and_then(|update| {
            if is_cursor && update.kind == SkillUpdateKind::BaselineChange {
                None
            } else {
                update.system_reminder.as_deref()
            }
        });
        if let Some(body) = crate::session::workflow::listing::merge_listing_sections(
            skill_text,
            self.workflow_listing_for_prompt().as_deref(),
        ) {
            let tag = self.reminder_wrapper_tag();
            conversation.push(ConversationItem::system_reminder(format!(
                "<{tag}>\n{body}\n</{tag}>"
            )));
        }
        effects
    }
    /// The one prefix build every path uses: `full_wait` (delivery-tools sessions) waits for the handshakes (bounded) first,
    /// otherwise the prefix waits only the startup grace. Callers that defer the build pass the same flag to
    /// [`DeferredPrefix`], so the budget in [`Self::ensure_prefix_ready`] cannot disagree with the wait taken here.
    #[tracing::instrument(skip_all)]
    pub(super) async fn build_prefix_after_mcp_wait(&self, full_wait: bool) -> String {
        let start = std::time::Instant::now();
        if full_wait {
            let deadline = tokio::time::Instant::now() + self.delivery_prefix_wait();
            self.wait_for_mcp_handshakes(|_| deadline).await;
        }
        let prefix = self.build_user_message_prefix().await;
        tracing::info!(
            session_id = %self.session_info.id.0,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "build_prefix_after_mcp_wait: done"
        );
        prefix
    }
    fn delivery_prefix_wait(&self) -> std::time::Duration {
        use xai_grok_agent::prompt::user_message::UserMessageTemplate;
        match self.agent.borrow().definition().user_message_template {
            UserMessageTemplate::Default => DELIVERY_TOOLS_DEFAULT_PREFIX_WAIT,
            _ => DELIVERY_TOOLS_TEMPLATED_PREFIX_WAIT,
        }
    }
    /// Await the background prefix and inject at conversation index 1.
    #[tracing::instrument(skip_all)]
    pub(super) async fn ensure_prefix_ready(&self) {
        let Some((mut handle, full_wait)) = self.deferred_prefix.take() else {
            return;
        };
        let start = std::time::Instant::now();
        const WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
        let (prefix, source) = if self.requires_full_mcp_wait() && !full_wait {
            handle.abort();
            (
                self.build_prefix_after_mcp_wait(true).await,
                "policy_changed",
            )
        } else {
            let budget = if full_wait {
                self.delivery_prefix_wait() + WAIT_TIMEOUT
            } else {
                WAIT_TIMEOUT
            };
            match tokio::time::timeout(budget, &mut handle).await {
                Ok(Ok(p)) => (p, "background"),
                Ok(Err(join_err)) => {
                    tracing::warn!(
                        session_id = %self.session_info.id.0,
                        error = %join_err,
                        "ensure_prefix_ready: background task panicked, sync fallback"
                    );
                    (
                        self.build_prefix_after_mcp_wait(full_wait).await,
                        "sync_fallback",
                    )
                }
                Err(_elapsed) => {
                    handle.abort();
                    tracing::warn!(
                        session_id = %self.session_info.id.0,
                        timeout_ms = budget.as_millis() as u64,
                        "ensure_prefix_ready: background task not ready, sync fallback"
                    );
                    (self.build_user_message_prefix().await, "sync_fallback")
                }
            }
        };
        let mut conversation = self.chat_state_handle.get_conversation().await;
        let insert_at = conversation.len().min(1);
        conversation.insert(insert_at, ConversationItem::user(prefix));
        if !self.startup_hints.preserve_inherited_system
            && !conversation_has_project_instructions(&conversation)
            && let Some(agents_md_reminder) = self.agent.borrow().agents_md_user_reminder()
        {
            let agents_md_at = (insert_at + 1).min(conversation.len());
            conversation.insert(
                agents_md_at,
                ConversationItem::project_instructions(agents_md_reminder),
            );
        }
        if let Some(personas_reminder) = self.agent.borrow().personas_user_reminder() {
            let personas_at = conversation
                .len()
                .min(
                    conversation
                        .iter()
                        .position(|item| {
                            matches!(item, ConversationItem::User(u) if u.synthetic_reason.is_human())
                        })
                        .unwrap_or(conversation.len()),
                );
            conversation.insert(
                personas_at,
                ConversationItem::system_reminder(personas_reminder),
            );
        }
        self.chat_state_handle.replace_conversation_guarded(conversation);
        tracing::info!(
            session_id = %self.session_info.id.0,
            source,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "ensure_prefix_ready: done"
        );
    }
    /// Re-discover skills from disk, update the SkillManager baseline, and re-advertise slash commands to the client.
    /// Returns the number of skills discovered.
    #[tracing::instrument(skip_all)]
    pub(super) async fn reload_skills_from_disk(&self) -> usize {
        let cwd = &self.session_info.cwd;
        let skills_config = crate::util::config::load_config().await.skills;
        let plugin_snapshot = self.plugin_registry.borrow().clone();
        let new_skills = xai_grok_agent::prompt::skills::list_skills_with_plugins(
            Some(cwd),
            &skills_config,
            plugin_snapshot.as_deref(),
            self.rebuild_spec.compat,
            crate::agent::folder_trust::project_scope_allowed(std::path::Path::new(cwd)),
        )
        .await;
        let skill_count = new_skills.len();
        tracing::info!(
            session_id = %self.session_info.id.0,
            skill_count,
            "Reloaded skills from disk",
        );
        let bridge = self.agent.borrow().tool_bridge().clone();
        bridge.update_skill_baseline(new_skills).await;
        match bridge.apply_pending_skill_update().await {
            Some(effects) => self.apply_skill_update_effects(effects).await,
            None => {
                self.send_available_commands_update(AdvertiseTrigger::SkillsReload)
                    .await
            }
        }
        skill_count
    }
    /// Skills used for slash resolve, mid-turn interjection expansion, and prompt skill listings.
    /// Same source as ACU: product REST for chat-kind (TTL-cached; never disk), `SkillManager` for Build.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(crate) async fn slash_skills_for_resolve(
        &self,
    ) -> Vec<xai_grok_tools::implementations::skills::types::SkillInfo> {
        #[cfg(test)]
        crate::session::slash_authority::record_skill_catalog_call();
        match slash_commands::acu_skill_source(self.is_chat_kind) {
            slash_commands::AcuSkillSource::Product => Vec::new(),
            slash_commands::AcuSkillSource::Disk => {
                let bridge = self.tool_bridge_handle();
                bridge.slash_skills().await
            }
        }
    }
    /// Send `AvailableCommandsUpdate` to the client.
    /// Chat never falls back to disk.
    /// If none exists yet, it advertises builtins only (never invents product skill names, never disk).
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn send_available_commands_update(&self, trigger: AdvertiseTrigger) {
        let bridge = self.agent.borrow().tool_bridge().clone();
        let skills = match slash_commands::acu_skill_source(self.is_chat_kind) {
            slash_commands::AcuSkillSource::Product => {
                return;
            }
            slash_commands::AcuSkillSource::Disk => bridge.slash_skills().await,
        };
        let tool_names: Vec<String> = bridge
            .tool_definitions()
            .await
            .into_iter()
            .map(|td| td.function.name)
            .collect();
        let has_workflow_runs = !self.workflow_tracker().await.lock().list().is_empty();
        let availability = self.build_command_availability(&tool_names, has_workflow_runs);
        self.maybe_reconcile_active_goal_without_plan().await;
        let (_, workflows) = self.named_workflow_snapshot();
        let commands = slash_commands::available_commands(&skills, availability, &workflows);
        let meta = Some(slash_commands::build_tools_meta(&tool_names));
        if !matches!(trigger, AdvertiseTrigger::UsageMeta) {
            let mut names: Vec<&str> = commands.iter().map(|c| c.name.as_str()).collect();
            names.sort_unstable();
            xai_grok_telemetry::unified_log::info(
                "slash.advertise",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "trigger": trigger.as_label(),
                    "count": commands.len(),
                    "names": names,
                })),
            );
        }
        tracing::info!(
            session_id = %self.session_info.id.0,
            trigger = trigger.as_label(),
            command_count = commands.len(),
            tool_count = tool_names.len(),
            is_chat_kind = self.is_chat_kind,
            "Advertising available slash commands",
        );
        self.send_update(
            acp::SessionUpdate::AvailableCommandsUpdate(
                acp::AvailableCommandsUpdate::new(commands).meta(meta),
            ),
            None,
        )
        .await;
    }
    /// Centralized here so new call sites cannot accidentally drift the gating or tag selection.
    /// The compat preamble snapshots the full skill baseline in `<agent_skills>`, so a `BaselineChange` reminder fired for it would be redundant.
    /// The preamble cannot list those.
    pub(super) fn wrap_skill_reminder(
        &self,
        effects: &xai_grok_tools::types::skill_discovery_tracker::SkillUpdateEffects,
    ) -> Option<ConversationItem> {
        let is_cursor = self.is_cursor_harness();
        if is_cursor && effects.kind == SkillUpdateKind::BaselineChange {
            return None;
        }
        let text = effects.system_reminder.as_deref()?;
        let tag = self.reminder_wrapper_tag();
        Some(ConversationItem::system_reminder(format!(
            "<{tag}>\n{text}\n</{tag}>"
        )))
    }
    /// The tools layer (`SkillManager`) owns skill state and the views derived from it.
    /// Injecting a `<system-reminder>` user message (skill announcement).
    /// Slash command data is read from `bridge.slash_skills()`.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn apply_skill_update_effects(
        &self,
        effects: xai_grok_tools::types::skill_discovery_tracker::SkillUpdateEffects,
    ) {
        if effects.send_available_commands {
            self.send_available_commands_update(AdvertiseTrigger::from(effects.kind))
                .await;
        }
        let Some(item) = self.wrap_skill_reminder(&effects) else {
            self.persist_announcement_state().await;
            return;
        };
        let turn_running = self.current_prompt_id.lock().map_or_else(
            |poisoned| poisoned.into_inner().is_some(),
            |guard| guard.is_some(),
        );
        if turn_running {
            self.pending_skill_reminders.lock().push(item);
        } else {
            self.chat_state_handle.push_user_message(item);
            self.persist_announcement_state().await;
        }
    }
    /// Flush buffered native (v2) agent messages into chat state. Provenance:
    /// open-grok@240c99c9 session_setup.rs `flush_native_agent_messages`.
    /// Returns whether anything was submitted.
    ///
    /// Inactive keeps the plain flush. Under Selected the resident prefix stays
    /// put while this session's turn is in flight, still heads its queue and
    /// K2's continuation is owed; otherwise it is copied, submitted as one
    /// fallible batch, and only the submitted prefix is removed. An unreadable
    /// native history never retains.
    pub(super) async fn flush_native_agent_messages(&self) -> bool {
        use xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement;
        if self.current_row_native_history().await != NativeHistoryRequirement::Selected {
            let items = match self.pending_native_agent_messages.lock() {
                Ok(mut buffered) => std::mem::take(&mut *buffered),
                Err(_) => Vec::new(),
            };
            let has_items = !items.is_empty();
            for item in items {
                self.chat_state_handle.push_tool_result(item);
            }
            return has_items;
        }
        match self.pending_native_agent_messages.lock() {
            Ok(buffered) if !buffered.is_empty() => {}
            _ => return false,
        }
        let turn_heads_queue = self
            .session_turn_active
            .load(std::sync::atomic::Ordering::SeqCst)
            && {
                let state = self.state.lock().await;
                state.running_prompt_id().is_some_and(|running| {
                    state
                        .pending_inputs
                        .front()
                        .is_some_and(|front| front.prompt_id == running)
                })
            };
        if turn_heads_queue
            && self
                .chat_state_handle
                .read_native_history()
                .await
                .is_ok_and(|read| {
                    read.checkpoint.is_some_and(|checkpoint| {
                        checkpoint
                            .source
                            .producing_bindings
                            .last()
                            .is_some_and(|origin| {
                                checkpoint
                                    .ledger
                                    .lifecycle
                                    .exchanges
                                    .get(&origin.request)
                                    .map(String::as_str)
                                    == Some("LiveBound")
                                    && checkpoint.ledger.groups.iter().any(|group| {
                                        group.state == "LivePending"
                                            && group.origin_ref == origin.origin_ref
                                    })
                            })
                    })
                })
        {
            return false;
        }
        let Ok(prefix) = self
            .pending_native_agent_messages
            .lock()
            .map(|buffered| buffered.clone())
        else {
            return false;
        };
        let submitted = prefix.len();
        if self
            .chat_state_handle
            .try_push_user_messages_batch(prefix)
            .is_err()
        {
            return false;
        }
        if let Ok(mut buffered) = self.pending_native_agent_messages.lock() {
            let submitted = submitted.min(buffered.len());
            buffered.drain(..submitted);
        }
        true
    }
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn flush_pending_skill_reminders(&self) {
        let retaining = {
            let mut state = self.state.lock().await;
            let ledger = &state.message_delivery.held_input;
            if ledger.terminal {
                return;
            }
            let retaining = ledger.retaining();
            let custody = if !retaining {
                false
            } else if !ledger.entries.is_empty() {
                true
            } else {
                let parents = ledger.latch.as_ref().zip(ledger.latch_meta.as_ref())
                    .map(|(latch, meta)| (latch.binding.clone(), meta.clone()));
                let pin_owner = ledger.pin_owner;
                let pinned = pin_owner.zip(ledger.pinned_in.as_ref()).is_some_and(|(owner, buffer)| {
                    buffer.release_view(owner, |_| false).iter().next().is_some()
                });
                let pending_parent = parents.is_some_and(|(binding, meta)| {
                    !self.held_parent_views(&state, &binding, &meta).is_empty()
                        || !self.held_projecting_parent_views(&mut state, &binding, &meta).is_empty()
                });
                pending_parent || pinned
                    || !self.pending_interjections.is_empty()
                    || !self.pending_skill_reminders.lock().is_empty()
                    || self.plan_mode.lock().has_pending_activation()
                    || self.tool_context.monitor_event_buffer.as_ref().is_some_and(|buffer| {
                        let owner = pin_owner.unwrap_or_else(xai_interjection_core::events::next_occurrence);
                        buffer.release_view(owner, |event| {
                            event.owned_by_session(Some(self.session_info.id.0.as_ref()))
                        }).iter().next().is_some()
                    })
            };
            if retaining && custody {
                return;
            }
            retaining
        };
        if retaining {
            self.flush_native_agent_messages().await;
            return;
        }
        self.flush_native_agent_messages().await;
        let activation = self.plan_mode.lock().take_pending_activation();
        if let Some(text) = activation {
            self.chat_state_handle
                .push_user_message(ConversationItem::system_reminder(text));
            self.plan_mode.lock().record_reminder_injected();
            self.persist_plan_mode_state();
        }
        let items: Vec<ConversationItem> =
            std::mem::take(&mut *self.pending_skill_reminders.lock());
        if items.is_empty() {
            return;
        }
        for item in items {
            self.chat_state_handle.push_user_message(item);
        }
        self.persist_announcement_state().await;
    }
    /// Idle threshold for proactive model metadata refresh on session resume.
    /// A session idle longer than this fetches fresh model config from cli-chat-proxy before the next API request to catch context_window changes.
    pub(super) const IDLE_REFRESH_THRESHOLD_SECS: i64 = 600;
    pub(super) fn record_api_request_time(&self) {
        let now_ms = chrono::Utc::now().timestamp_millis();
        self.last_api_request_at
            .store(now_ms, std::sync::atomic::Ordering::Relaxed);
    }
    /// Check if the session has been idle and proactively refresh model metadata.
    /// When idle exceeds `IDLE_REFRESH_THRESHOLD_SECS`, fetches `/models-v2` from cli-chat-proxy.
    /// Skipped for BYOK users (no remote settings, no `/models-v2`).
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn maybe_refresh_model_metadata_on_resume(&self) {
        if !self.is_session_based_auth() {
            return;
        }
        let last_request_ms = self
            .last_api_request_at
            .load(std::sync::atomic::Ordering::Relaxed);
        if last_request_ms == 0 {
            return;
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        let idle_secs = (now_ms - last_request_ms) / 1000;
        if idle_secs < Self::IDLE_REFRESH_THRESHOLD_SECS {
            return;
        }
        let Some(captured) = self.chat_state_handle.capture_transport_binding().await else {
            return;
        };
        let current_config = &captured.config;
        let current_model = &current_config.model;
        let base_url = &current_config.base_url;
        let route = crate::agent::config::captured_route(
            &captured.credentials,
            current_config,
            &self.models_manager.models(),
        );
        if route.provider.deployment != xai_grok_shell_base::provider::Deployment::ManagedProxy
            || !route.provider.allows_session(base_url)
        {
            return;
        }
        tracing::info!(
            idle_secs,
            threshold_secs = Self::IDLE_REFRESH_THRESHOLD_SECS,
            "Session resumed after idle — refreshing model metadata from cli-chat-proxy"
        );
        let Some(ref am) = self.auth_manager else {
            tracing::debug!("No auth manager available for model metadata refresh");
            return;
        };
        let _ = am.auth().await;
        let provider: Arc<dyn xai_grok_auth::AuthCredentialProvider> = Arc::new(
            xai_grok_login::credential_provider::ShellAuthCredentialProvider::new(
                am.clone(),
                None,
                None,
            ),
        );
        let middleware_client =
            crate::http::with_auth_retry(crate::http::shared_client(), provider);
        let url = format!("{}/models-v2", base_url);
        let parse_models_response =
            |json: serde_json::Value| -> Option<(std::num::NonZeroU64, Option<u32>)> {
                let data = json.get("data")?.as_array()?;
                for entry in data {
                    let parsed =
                        crate::remote::client::parse_remote_model_value(entry, base_url, &indexmap::IndexMap::new())?;
                    if parsed.model == *current_model {
                        return Some((parsed.context_window, parsed.max_completion_tokens));
                    }
                }
                None
            };
        #[allow(unused_mut)]
        let mut request = middleware_client
            .get(&url)
            .header("X-XAI-Token-Auth", "xai-grok-cli")
            .header("x-grok-client-version", xai_grok_version::VERSION)
            .header(
                crate::http::CLIENT_MODE_HEADER,
                crate::http::process_client_mode(),
            )
            .timeout(std::time::Duration::from_secs(5));
        let built = match request.build() {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "Failed to build idle-refresh models request");
                return;
            }
        };
        let (response, stamp) =
            match xai_grok_auth::execute_with_stamp(&middleware_client, built).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(error = %e, "Failed to fetch models for idle refresh");
                    return;
                }
            };
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            xai_grok_login::attribution::record_consumer_401(
                am,
                None,
                xai_grok_login::attribution::ConsumerKind::IdleResumeModelRefresh,
                "",
                stamp.as_ref().map(|s| s.0.as_str()),
            );
        }
        let result = if !response.status().is_success() {
            tracing::warn!(
                status = response.status().as_u16(),
                "Failed to fetch models for idle refresh"
            );
            None
        } else {
            response
                .json::<serde_json::Value>()
                .await
                .ok()
                .and_then(parse_models_response)
        };
        let Some((new_context_window, new_max_completion_tokens)) = result else {
            tracing::debug!("Model metadata refresh: no update or fetch failed");
            return;
        };
        let mut config_changed = false;
        let mut updated_config = current_config.clone();
        if current_config.context_window != new_context_window
            && !self.is_context_window_fixed(current_config.context_window)
        {
            tracing::info!(
                old_context_window = current_config.context_window.get(),
                new_context_window = new_context_window.get(),
                "Context window updated on session resume"
            );
            updated_config.context_window = new_context_window;
            config_changed = true;
        }
        if let Some(new_mct) = new_max_completion_tokens
            && current_config.max_completion_tokens != Some(new_mct)
        {
            tracing::info!(
                old_max_completion_tokens = current_config.max_completion_tokens,
                new_max_completion_tokens = new_mct,
                "Max completion tokens updated on session resume"
            );
            updated_config.max_completion_tokens = Some(new_mct);
            config_changed = true;
        }
        if config_changed {
            self.apply_expected_model_metadata(
                &captured,
                (updated_config.context_window != current_config.context_window)
                    .then_some(updated_config.context_window),
                if updated_config.max_completion_tokens != current_config.max_completion_tokens {
                    updated_config.max_completion_tokens
                } else {
                    None
                },
            )
            .await;
        }
    }
    async fn apply_expected_model_metadata(
        &self,
        captured: &xai_chat_state::RequestTransportBinding,
        context_window: Option<std::num::NonZeroU64>,
        completion: Option<u32>,
    ) {
        if context_window.is_none() && completion.is_none() {
            return;
        }
        self.chat_state_handle
            .patch_sampling_fields(
                captured.clone(),
                xai_chat_state::SamplingFieldPatch {
                    context_window,
                    max_completion_tokens: completion.map(Some),
                    ..Default::default()
                },
            )
            .await;
    }
    /// Update cached sampling config if model metadata changed (from response headers).
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn handle_model_metadata_update(
        &self,
        metadata: crate::sampling::ResponseModelMetadata,
    ) {
        let Some(captured) = self.chat_state_handle.capture_transport_binding().await else {
            return;
        };
        if let Some(ref etag) = metadata.models_etag {
            self.models_manager.refresh_if_new_etag(etag.clone()).await;
        }
        let current_config = &captured.config;
        let mut config_changed = false;
        let mut new_context_window = current_config.context_window;
        let mut new_max_completion_tokens = current_config.max_completion_tokens;
        if let Some(new_cw) = metadata.context_window.and_then(std::num::NonZeroU64::new)
            && current_config.context_window != new_cw
            && !self.is_context_window_fixed(current_config.context_window)
        {
            if new_cw < current_config.context_window {
                tracing::warn!(
                    current_context_window = current_config.context_window.get(),
                    header_context_window = new_cw.get(),
                    "Ignoring context_window downgrade from response header"
                );
            } else {
                tracing::info!(
                    old_context_window = current_config.context_window.get(),
                    new_context_window = new_cw.get(),
                    "Model context_window upgraded via response header"
                );
                new_context_window = new_cw;
                config_changed = true;
            }
        }
        if let Some(new_mct) = metadata.max_completion_tokens
            && current_config.max_completion_tokens != Some(new_mct)
        {
            tracing::info!(
                old_max_completion_tokens = current_config.max_completion_tokens,
                new_max_completion_tokens = new_mct,
                "Model max_completion_tokens changed via response header"
            );
            new_max_completion_tokens = Some(new_mct);
            config_changed = true;
        }
        if !config_changed {
            return;
        }
        self.apply_expected_model_metadata(
            &captured,
            (new_context_window != current_config.context_window).then_some(new_context_window),
            if new_max_completion_tokens != current_config.max_completion_tokens {
                new_max_completion_tokens
            } else {
                None
            },
        )
        .await;
    }
    /// Uses a kept selection once the catalog lists it, as after a resume without a catalog.
    pub(super) async fn apply_supported_context_window_selection(&self) {
        let Some(selection) = crate::session::handle::load_context_window_selection(
            &self.compaction.context_window_selection,
        ) else {
            return;
        };
        let Some(cfg) = self.chat_state_handle.get_sampling_config().await else {
            return;
        };
        if cfg.context_window == selection
            || self.compaction.context_window_override.is_some()
            || !self
                .models_manager
                .model_supports_context_window(&cfg.model, selection)
        {
            return;
        }
        self.chat_state_handle
            .update_sampling_config(xai_grok_sampling_types::SamplingConfig {
                context_window: selection,
                // `responses_dialect` is `#[serde(skip)]`, so a resumed config
                // decodes as `None`. Re-derive from the catalog row, not the slug.
                responses_dialect: Some(
                    xai_grok_sampling_types::ResponsesReplayDialect::for_model_family(
                        self.models_manager.model_family(&cfg.model),
                    ),
                ),
                ..cfg
            });
    }
    /// True when the debug override or the selection in use set `current`.
    pub(super) fn is_context_window_fixed(&self, current: std::num::NonZeroU64) -> bool {
        self.compaction.context_window_override.is_some()
            || crate::session::handle::load_context_window_selection(
                &self.compaction.context_window_selection,
            ) == Some(current)
    }
    /// Inject the actor's managed Read-deny globs into the current ToolBridge so the Grep tool excludes policy-forbidden paths.
    /// No-op when empty.
    /// Called on session setup and re-called after an agent rebuild (the rebuilt bridge
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn inject_deny_read_globs(&self) {
        if self.deny_read_globs.is_empty() {
            return;
        }
        self.agent
            .borrow()
            .tool_bridge()
            .update_resource(xai_grok_tools::types::resources::DenyReadGlobs(
                self.deny_read_globs.clone(),
            ))
            .await;
    }
    /// Shared by `/session-info`, `/context`, and `GetSessionInfo`.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn build_session_info(&self) -> SessionInfoData {
        let config = self.chat_state_handle.get_sampling_config().await;
        let model = config.as_ref().map(|c| c.model.clone());
        let context_window = config.as_ref().map(|c| c.context_window.get()).unwrap_or(0);
        let model_metadata = self.chat_state_handle.get_last_model_metadata().await;
        let total_tokens = self.chat_state_handle.get_estimated_total_tokens().await;
        let counts = self.chat_state_handle.get_conversation_counts().await;
        let turns = counts.user;
        let turn_index = self.chat_state_handle.get_prompt_index().await as u64;
        tracing::info!(turn_index, turns, resolved_model_id = ?model_metadata.resolved_model_id, model_fingerprint = ?model_metadata.model_fingerprint, "build_session_info");
        let model_fingerprint = model_metadata.model_fingerprint;
        let show_model_fingerprint = model
            .as_deref()
            .map(|id| self.models_manager.model_show_model_fingerprint(id))
            .unwrap_or(false);
        let resolved_model_id = model_metadata.resolved_model_id.filter(|resolved| {
            model
                .as_deref()
                .is_some_and(|m| should_show_resolved_model(m, resolved, show_model_fingerprint))
        });
        let signals = self.signals_handle().snapshot().await;
        let compaction_count = signals.as_ref().map(|s| s.compaction_count).unwrap_or(0);
        let turn_count = signals.as_ref().map(|s| s.turn_count).unwrap_or(0);
        let tool_call_count = signals.as_ref().map(|s| s.tool_call_count).unwrap_or(0);
        let system_message = self.chat_state_handle.get_system_message().await;
        let system_prompt_tokens = system_message
            .as_ref()
            .map(xai_chat_state::estimate_system_message_tokens)
            .unwrap_or(0);
        let backend_search_active = self.backend_search_active();
        let tool_defs: Vec<_> = self
            .prepare_tool_definitions_inner()
            .await
            .into_iter()
            .filter(|td| !backend_search_active || td.function.name != "web_search")
            .collect();
        let tool_definitions_count = tool_defs.len();
        let tool_definitions_tokens = xai_chat_state::estimate_tool_definitions_tokens(&tool_defs);
        let message_count = self.chat_state_handle.get_conversation_len().await;
        let message_tokens = self.chat_state_handle.get_estimated_messages_tokens().await;
        let usage_categories = self.usage_categories().await;
        let free_tokens = xai_token_estimation::free_tokens(context_window, total_tokens);
        let usage_pct = xai_token_estimation::usage_percentage_u8(total_tokens, context_window);
        let api_backend = config.as_ref().map(|c| format!("{:?}", c.api_backend));
        let agent_name = self.agent.borrow().definition().name.clone();
        let conversation_id = None;
        use super::context_snapshot::BoundProjectionSurface;
        use crate::session::{
            LAST_BOUND_SCHEMA_VERSION, LastBoundCounts, LastBoundOrigin, LastBoundProjectionReport,
            LastBoundState, LastBoundView,
        };
        let slot = self.last_bound_projection_slot().await;
        let captured = { slot.0.lock().clone() };
        let last_bound = match captured {
            None => Some(LastBoundProjectionReport {
                schema_version: LAST_BOUND_SCHEMA_VERSION,
                state: LastBoundState::NotCaptured,
                ..Default::default()
            }),
            Some(summary) => {
                let report = (|| {
                    let counts = LastBoundCounts {
                        selected: u32::try_from(summary.selected_functions).ok()?,
                        removed: u32::try_from(summary.removed_functions).ok()?,
                        retained: u32::try_from(summary.retained_functions).ok()?,
                    };
                    let vendor_entries =
                        summary.vendor_entries.map(u32::try_from).transpose().ok()?;
                    let names = if summary.declaration_view_truncated {
                        None
                    } else if summary.declaration_view.is_empty() && summary.retained_functions == 0
                    {
                        Some(Vec::new())
                    } else {
                        summary
                            .declaration_view
                            .strip_suffix('\n')
                            .map(|text| text.split('\n').map(str::to_owned).collect::<Vec<_>>())
                            .filter(|names| names.len() == summary.retained_functions)
                    };
                    let view = match names {
                        Some(names) => LastBoundView { names, omitted: 0 },
                        None => LastBoundView {
                            names: Vec::new(),
                            omitted: counts.retained,
                        },
                    };
                    let state = if config.as_ref().is_some_and(|current| {
                        current.model == summary.model && current.api_backend == summary.backend
                    }) {
                        LastBoundState::LastBound
                    } else {
                        LastBoundState::StaleCapturedRow
                    };
                    Some(LastBoundProjectionReport {
                        schema_version: LAST_BOUND_SCHEMA_VERSION,
                        state,
                        origin: match summary.surface {
                            BoundProjectionSurface::Main => LastBoundOrigin::Main,
                            BoundProjectionSurface::RebuiltChild => LastBoundOrigin::Rebuilt,
                            BoundProjectionSurface::Fork => LastBoundOrigin::Fork,
                        },
                        bound_model: Some(summary.model),
                        bound_backend: Some(format!("{:?}", summary.backend)),
                        admitted: summary
                            .admission
                            .map(xai_grok_sampling_types::SearchAdmission::admitted),
                        counts,
                        view,
                        vendor_entries,
                    })
                })();
                if report.is_none() {
                    tracing::warn!("context_report_unrepresentable");
                }
                report
            }
        };
        SessionInfoData {
            model,
            model_display_name: None,
            resolved_model_id,
            model_fingerprint,
            show_model_fingerprint,
            api_backend,
            conversation_id,
            agent_name: Some(agent_name),
            turns: turns as u64,
            turn_index,
            context: ContextInfo {
                used: total_tokens,
                total: context_window,
                system_prompt_tokens,
                tool_definitions_count: tool_definitions_count as u64,
                tool_definitions_tokens,
                compaction_count: compaction_count as u64,
                turn_count: turn_count as u64,
                tool_call_count: tool_call_count as u64,
                message_count: message_count as u64,
                message_tokens,
                free_tokens,
                usage_pct,
                auto_compact_threshold_percent: self.compaction.threshold_percent.get(),
                usage_categories,
            },
            last_bound,
        }
    }
    /// Build the `/context` usage rows for the skills listing, the workflow listing, the MCP server listing, and AGENTS.md.
    /// Under templated sessions, the skills row estimates the mid-session envelope.
    /// The baseline lives in the first-message preamble with the same rows, so the difference is a few dozen tokens of envelope text.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) async fn usage_categories(&self) -> Vec<TokenUsageCategory> {
        let bridge = self.tool_bridge_handle();
        let mut rows = Vec::new();
        if let Some(listing) = bridge.skill_listing_snapshot().await {
            rows.push(TokenUsageCategory::skills_listing(
                &listing.text,
                listing.skill_count,
            ));
        }
        if let Some((listing, count)) = self.workflow_listing_snapshot() {
            rows.push(TokenUsageCategory::workflows_listing(&listing, count));
        }
        if let Some(announcement) = self.mcp_announcement_snapshot().await {
            rows.push(TokenUsageCategory::mcp_servers(
                &announcement.text,
                announcement.server_count,
            ));
        }
        if let Some(row) = self.agents_md_category() {
            rows.push(row);
        }
        rows
    }
    /// AGENTS.md row for `/context` and the session-start snapshot.
    pub(super) fn agents_md_category(&self) -> Option<TokenUsageCategory> {
        let agent = self.agent.borrow();
        let file_count = agent.prompt_context().agents_md_files.len();
        if file_count == 0 {
            return None;
        }
        Some(TokenUsageCategory::agents_md(
            &agent.agents_md_section()?,
            file_count,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::super::support::{actor_on_row, manager_with_entries};
    use super::*;
    async fn metadata_actor() -> (Arc<SessionActor>, xai_chat_state::RequestTransportBinding) {
        let (manager, _tmp) = manager_with_entries();
        let actor = actor_on_row("metadata-a", manager).await;
        let mut a = actor
            .chat_state_handle
            .capture_transport_binding()
            .await
            .unwrap();
        a.config.base_url = "https://metadata-a.example/v1".into();
        a.credentials.api_key = Some("metadata-a-key".into());
        actor
            .chat_state_handle
            .install_transport_binding(a.clone())
            .await
            .unwrap();
        (actor, a)
    }
    #[tokio::test(flavor = "current_thread")]
    async fn resume_metadata_patch_refuses_stale_row() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, a) = metadata_actor().await;
                let mut b = a.clone();
                b.config.model = "metadata-b".into();
                b.config.base_url = "https://metadata-b.example/v1".into();
                b.credentials.api_key = Some("metadata-b-key".into());
                actor
                    .chat_state_handle
                    .install_transport_binding(b.clone())
                    .await
                    .unwrap();
                actor
                    .apply_expected_model_metadata(
                        &a,
                        Some(std::num::NonZeroU64::new(400000).unwrap()),
                        Some(42),
                    )
                    .await;
                let after = actor
                    .chat_state_handle
                    .capture_transport_binding()
                    .await
                    .unwrap();
                assert_eq!(
                    serde_json::to_value(after.config).unwrap(),
                    serde_json::to_value(b.config).unwrap(),
                    "resume metadata patch must refuse stale A after B publication"
                );
                assert_eq!(after.credentials, b.credentials);
            })
            .await;
    }
    #[tokio::test(flavor = "current_thread")]
    async fn response_metadata_patch_preserves_unrelated_fields() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, a) = metadata_actor().await;
                let mut updated = a.clone();
                updated.config.temperature = Some(0.9);
                updated
                    .config
                    .extra_headers
                    .insert("unrelated-new".into(), "preserve-me".into());
                actor
                    .chat_state_handle
                    .install_transport_binding(updated.clone())
                    .await
                    .unwrap();
                actor
                    .apply_expected_model_metadata(&a, None, Some(42))
                    .await;
                let after = actor
                    .chat_state_handle
                    .capture_transport_binding()
                    .await
                    .unwrap();
                assert_eq!(after.config.max_completion_tokens, Some(42));
                assert_eq!(
                    after.config.temperature, updated.config.temperature,
                    "response metadata must not replace unrelated same-row updates"
                );
                assert_eq!(after.config.extra_headers, updated.config.extra_headers);
                assert_eq!(after.credentials, updated.credentials);
                actor
                    .apply_expected_model_metadata(&after, None, None)
                    .await;
                assert_eq!(
                    actor
                        .chat_state_handle
                        .capture_transport_binding()
                        .await
                        .unwrap()
                        .config
                        .temperature,
                    Some(0.9)
                );
            })
            .await;
    }
}
