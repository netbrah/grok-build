use super::*;
use crate::remote::DEFAULT_CONTEXT_WINDOW;
#[cfg(test)]
use xai_grok_sampling_types::conversation::projection::TargetRoute;
#[cfg(test)]
thread_local! {
    static MODEL_PAIR_PROBE: std::cell::RefCell<Option<tokio::sync::oneshot::Sender<xai_chat_state::RequestTransportBinding>>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
async fn observe_model_pair_seam(actor: &SessionActor) {
    let probe = MODEL_PAIR_PROBE.with(|probe| probe.borrow_mut().take());
    if let Some(probe) = probe
        && let Some(binding) = actor.chat_state_handle.capture_transport_binding().await
    {
        let _ = probe.send(binding);
    }
}
#[cfg(test)]
thread_local! {
    static EFFORT_PAIR_PROBE: std::cell::RefCell<Option<xai_chat_state::RequestTransportBinding>> = const { std::cell::RefCell::new(None) };
}
type SwitchResult = Result<acp::ModelId, acp::Error>;
type SwitchReply = oneshot::Sender<Result<crate::session::PublishedModelSwitch, acp::Error>>;

pub(super) enum SwitchIntent {
    Model(
        oneshot::Receiver<(
            crate::session::SessionModelSwitch,
            Option<xai_grok_agent::AgentDefinition>,
        )>,
    ),
    Effort(
        xai_grok_sampling_types::ReasoningEffort,
        Option<acp::ModelId>,
    ),
    Override(
        String,
        indexmap::IndexMap<String, String>,
        Option<std::num::NonZeroU64>,
    ),
    Prompt(String),
    Rebuild(Box<xai_grok_agent::AgentDefinition>, String),
}

#[cfg(test)]
fn resolved_model(switch: crate::session::SessionModelSwitch) -> SwitchIntent {
    let (tx, rx) = oneshot::channel();
    assert!(tx.send((switch, None)).is_ok());
    SwitchIntent::Model(rx)
}

/// A reservation stays pending while the winning candidate prepares, even
/// across the boundary. A superseded callback can never reopen a reservation.
#[derive(Default)]
pub(crate) struct SwitchCoordinator {
    #[cfg(test)]
    pub(super) mock_session_server: Option<String>,
    highest: std::cell::Cell<u64>,
    active: std::cell::Cell<u64>,
    pending: std::cell::Cell<bool>,
    ready: std::cell::RefCell<Option<PreparedSwitch>>,
    reply: std::cell::RefCell<Option<SwitchReply>>,
    pub(super) turn: std::cell::RefCell<Option<std::rc::Rc<super::turn_task::TurnContext>>>,
}

impl SwitchCoordinator {
    pub(super) fn pending(&self) -> bool {
        self.pending.get()
    }

    fn reserve(&self, reply: Option<SwitchReply>) -> Result<u64, acp::Error> {
        let next = self
            .highest
            .get()
            .checked_add(1)
            .ok_or_else(|| acp::Error::internal_error().data("switch generation exhausted"))?;
        self.highest.set(next);
        self.pending.set(true);
        self.ready.take();
        if let Some(old) = self.reply.replace(reply) {
            let _ = old.send(Err(superseded()));
        }
        Ok(next)
    }

    fn current(&self, generation: u64) -> bool {
        self.pending() && self.highest.get() == generation
    }
}

fn superseded() -> acp::Error {
    acp::Error::invalid_params().data("model switch superseded or cancelled")
}

fn unavailable() -> acp::Error {
    acp::Error::internal_error().data("session binding unavailable or changed")
}

struct PreparedSwitch {
    source: xai_chat_state::TurnSnapshot,
    binding: xai_chat_state::RequestTransportBinding,
    model: Option<(
        crate::session::SessionModelSwitch,
        Option<std::num::NonZeroU64>,
    )>,
    prompt: Option<String>,
    rendered: Option<xai_grok_agent::prompt::context::RenderedPrompt>,
    rebuilt: Option<(
        xai_grok_agent::Agent,
        crate::agent::remote_config::task_model_policy::TaskModelPresentation,
    )>,
    inventory: Arc<xai_grok_tools::contract::ToolInventory>,
    edit_only: bool,
    effort: bool,
    override_model: bool,
}

pub(super) struct SwitchCompletion {
    generation: u64,
    result: Result<PreparedSwitch, acp::Error>,
}

/// Exactly one stock edit tool must be callable on each side of the swap.
fn live_edit_slot(inventory: &xai_grok_tools::contract::ToolInventory) -> Option<&'static str> {
    use xai_grok_tools::types::tool::{ToolKind, ToolNamespace};
    let mut live = None;
    for (name, namespace) in [
        ("apply_patch", ToolNamespace::Codex),
        ("search_replace", ToolNamespace::GrokBuild),
        ("hashline_edit", ToolNamespace::GrokBuildHashline),
    ] {
        if let Some(identity) = inventory.tool_identity(name) {
            if live.is_some() || identity != (ToolKind::Edit, namespace) {
                return None;
            }
            live = Some(name);
        }
    }
    live
}

impl SessionActor {
    /// Resolve the full row together. Only conversation identity and local
    /// client metadata can cross endpoint boundaries.
    pub(super) fn transport_for_model(
        &self,
        captured: &xai_chat_state::RequestTransportBinding,
        model: &str,
    ) -> Result<Option<xai_chat_state::RequestTransportBinding>, ()> {
        let credentials = &captured.credentials;
        let session = (credentials.auth_type == xai_chat_state::AuthType::SessionToken)
            .then_some(credentials.api_key.as_deref())
            .flatten();
        let Some((entry, resolved)) = crate::agent::config::resolve_routed_model(
            model,
            session,
            Some(&self.models_manager.models()),
        )?
        else {
            return Ok(None);
        };
        let auth_type = resolved.auth_type;
        let sampler = crate::agent::config::sampling_config_for_model(
            &entry,
            resolved,
            credentials.alpha_test_key.clone(),
            credentials.client_version.clone(),
            None,
            None,
        );
        let mut config = super::chat_state_sampling_config(
            &sampler,
            xai_grok_sampler::resolve_max_retries(sampler.max_retries),
            self.compaction
                .context_window_override
                .unwrap_or(entry.info.context_window),
            &self.models_manager,
        );
        config.model = model.to_owned();
        config
            .conversation_group_id
            .clone_from(&captured.config.conversation_group_id);
        Ok(Some(xai_chat_state::RequestTransportBinding {
            config,
            credentials: xai_chat_state::Credentials {
                route: sampler.route,
                api_key: sampler.api_key,
                auth_type,
                alpha_test_key: credentials.alpha_test_key.clone(),
                client_version: credentials.client_version.clone(),
            },
        }))
    }

    /// Called only by the session loop. Keep that loop available to accept a
    /// newer intent and to finalize/cancel the turn while a rebuild awaits I/O.
    pub(super) fn begin_switch(
        self: &Arc<Self>,
        intent: SwitchIntent,
        reply: Option<SwitchReply>,
        completed: &mpsc::UnboundedSender<SwitchCompletion>,
    ) {
        if matches!(intent, SwitchIntent::Effort(..)) && self.switches.pending() {
            if let Some(reply) = reply {
                let _ = reply.send(Err(acp::Error::invalid_params()
                    .data("reasoning effort requires a settled target model")));
            }
            return;
        }
        let Ok(generation) = self.switches.reserve(reply) else {
            tracing::error!("switch generation exhausted");
            return;
        };
        let session = self.clone();
        let completed = completed.clone();
        tokio::task::spawn_local(async move {
            let result = session.prepare_switch(intent).await;
            let _ = completed.send(SwitchCompletion { generation, result });
        });
    }

    fn edit_switch_restricted(&self) -> bool {
        self.startup_hints.preserve_inherited_system
            || self
                .startup_hints
                .permission_ceiling
                .is_some_and(|p| !p.allow_mutations)
            || self
                .rebuild_spec
                .permission_ceiling
                .is_some_and(|p| !p.allow_mutations)
            || self.plan_mode.lock().is_active()
    }

    async fn prepare_switch(&self, intent: SwitchIntent) -> Result<PreparedSwitch, acp::Error> {
        let source = self
            .chat_state_handle
            .capture_turn_snapshot()
            .await
            .ok_or_else(unavailable)?;
        let mut candidate = PreparedSwitch {
            binding: source.binding.clone(),
            source,
            inventory: self.tool_bridge_handle().inventory(),
            model: None,
            prompt: None,
            rendered: None,
            rebuilt: None,
            edit_only: false,
            effort: false,
            override_model: false,
        };
        let mut rebuild = None;
        match intent {
            SwitchIntent::Model(receiver) => {
                let (switch, definition) = receiver.await.map_err(|_| superseded())?;
                let sampler = &switch.sampling_config;
                let selection = match switch.context_window_selection {
                    crate::session::SwitchContextWindow::Preserve => {
                        crate::session::handle::load_context_window_selection(
                            &self.compaction.context_window_selection,
                        )
                    }
                    crate::session::SwitchContextWindow::Set(selection) => {
                        selection.filter(|w| switch.supported_context_windows.contains(w))
                    }
                };
                let window = self
                    .compaction
                    .context_window_override
                    .or_else(|| selection.filter(|w| switch.supported_context_windows.contains(w)))
                    .or_else(|| std::num::NonZeroU64::new(sampler.context_window))
                    .unwrap_or_else(|| {
                        std::num::NonZeroU64::new(DEFAULT_CONTEXT_WINDOW).expect("nonzero window")
                    });
                let mut config = super::chat_state_sampling_config(
                    sampler,
                    xai_grok_sampler::resolve_max_retries(sampler.max_retries),
                    window,
                    &self.models_manager,
                );
                if let Some(id) = candidate
                    .source
                    .binding
                    .config
                    .conversation_group_id
                    .clone()
                {
                    config.conversation_group_id = Some(id);
                }
                config.responses_dialect = Some(
                    xai_grok_sampling_types::ResponsesReplayDialect::for_model_family(
                        self.models_manager.model_family(&config.model),
                    ),
                );
                let session_key = self
                    .auth_manager
                    .as_ref()
                    .and_then(|am| am.current_or_expired().map(|auth| auth.key));
                let existing = &candidate.source.binding.credentials;
                candidate.binding = xai_chat_state::RequestTransportBinding {
                    config,
                    credentials: xai_chat_state::Credentials {
                        route: sampler.route.clone(),
                        api_key: sampler.api_key.clone(),
                        auth_type: crate::agent::config::resolve_chat_state_auth_type(
                            sampler.model.as_str(),
                            session_key.as_deref(),
                            existing.auth_type,
                        ),
                        alpha_test_key: existing.alpha_test_key.clone(),
                        client_version: sampler.client_version.clone(),
                    },
                };
                let definition = if let Some(profile) = switch.file_edit_profile {
                    let mut live = self.agent.borrow().definition().clone();
                    if definition.is_some() {
                        return Err(
                            acp::Error::invalid_params().data("incompatible file edit profile")
                        );
                    }
                    if live
                        .select_file_edit_profile(profile)
                        .map_err(|reason| acp::Error::invalid_params().data(reason))?
                    {
                        if !live.supports_file_edit_switch()
                            || !switch.apply_prompt_override
                            || self.edit_switch_restricted()
                            || live_edit_slot(&candidate.inventory).is_none_or(|name| {
                                (name == "apply_patch") == profile.uses_apply_patch()
                            })
                        {
                            return Err(
                                acp::Error::invalid_params().data("file edit switch is restricted")
                            );
                        }
                        candidate.edit_only = true;
                        Some(live)
                    } else {
                        None
                    }
                } else {
                    definition
                };
                if let Some(definition) = definition {
                    rebuild = Some((definition, switch.system_prompt_label.clone()));
                } else if switch.apply_prompt_override
                    && !switch.skip_prompt_rewrite
                    && candidate.source.binding.config.model != sampler.model
                {
                    let (mut context, bridge, mut prompt) = {
                        let agent = self.agent.borrow();
                        (
                            agent.prompt_context().clone(),
                            agent.tool_bridge().clone(),
                            agent.system_prompt().to_owned(),
                        )
                    };
                    if context.system_prompt_label != switch.system_prompt_label {
                        context
                            .system_prompt_label
                            .clone_from(&switch.system_prompt_label);
                        let rendered = context.render_paired(&bridge).await.ok_or_else(|| {
                            acp::Error::internal_error().data("model prompt rendering failed")
                        })?;
                        prompt = rendered.system_prompt().to_owned();
                        candidate.rendered = Some(rendered);
                    }
                    candidate.prompt = Some(if switch.use_concise {
                        xai_grok_agent::prompt::template::COMPACT_SYSTEM_PROMPT.to_owned()
                    } else {
                        prompt
                    });
                }
                candidate.model = Some((switch, selection));
            }
            SwitchIntent::Effort(effort, expected_model) => {
                let captured = &candidate.source.binding;
                let model = &captured.config.model;
                if expected_model.is_some_and(|expected| expected.0.as_ref() != model.as_str()) {
                    return Err(superseded());
                }
                if !self.models_manager.model_supports_reasoning_effort(model) {
                    return Err(acp::Error::invalid_params()
                        .data("the session's current model does not support reasoning effort"));
                }
                let routed = self
                    .models_manager
                    .model_for_effort(model, effort)
                    .unwrap_or_else(|| model.clone());
                #[cfg(test)]
                {
                    let updated = EFFORT_PAIR_PROBE.with(|probe| probe.borrow_mut().take());
                    if let Some(updated) = updated {
                        self.chat_state_handle
                            .install_transport_binding(updated)
                            .await;
                    }
                }
                if &routed != model
                    && let Some(binding) =
                        self.transport_for_model(captured, &routed).map_err(|()| {
                            acp::Error::internal_error()
                                .data("routed model credential resolution failed")
                        })?
                {
                    candidate.binding = binding;
                }
                let config = &mut candidate.binding.config;
                config.model = routed;
                config.reasoning_effort = Some(effort);
                config.ultra_wire_effort = self.models_manager.ultra_wire_effort_for(&config.model);
                self.refresh_switch_capabilities(config);
                candidate.effort = true;
            }
            SwitchIntent::Override(name, headers, window) => {
                if let Some(binding) = self
                    .transport_for_model(&candidate.source.binding, &name)
                    .map_err(|()| unavailable())?
                {
                    candidate.binding = binding;
                }
                let cfg = &mut candidate.binding.config;
                cfg.model = name;
                cfg.extra_headers.extend(headers);
                self.refresh_switch_capabilities(cfg);
                if let Some(w) = window
                    && self.compaction.context_window_override.is_none()
                {
                    cfg.context_window = w;
                }
                candidate.override_model = true;
            }
            SwitchIntent::Prompt(prompt) => candidate.prompt = Some(prompt),
            SwitchIntent::Rebuild(definition, label) => rebuild = Some((*definition, label)),
        }
        if let Some((definition, label)) = rebuild {
            let (agent, presentation) = self
                .rebuild_spec
                .build_agent_for_model(
                    definition,
                    label,
                    acp::ModelId::new(candidate.binding.config.model.clone()),
                )
                .await
                .map_err(|_| acp::Error::internal_error().data("model agent rebuild failed"))?;
            self.prepare_rebuilt_bridge(&agent).await;
            if candidate.edit_only {
                let profile = candidate
                    .model
                    .as_ref()
                    .and_then(|(switch, _)| switch.file_edit_profile)
                    .ok_or_else(unavailable)?;
                if live_edit_slot(&agent.tool_bridge().inventory())
                    .is_none_or(|name| (name == "apply_patch") != profile.uses_apply_patch())
                {
                    return Err(
                        acp::Error::invalid_params().data("target file edit tool is unavailable")
                    );
                }
            }
            candidate.prompt = Some(agent.system_prompt().to_owned());
            candidate.rebuilt = Some((agent, presentation));
        }
        Ok(candidate)
    }

    fn refresh_switch_capabilities(&self, cfg: &mut xai_grok_sampling_types::SamplingConfig) {
        cfg.supports_search_tool = self.models_manager.model_supports_search_tool(&cfg.model);
        cfg.tool_search = self.models_manager.model_tool_search(&cfg.model);
        cfg.tool_search_variants = self.models_manager.model_tool_search_variants(&cfg.model);
        cfg.responses_dialect = Some(
            xai_grok_sampling_types::ResponsesReplayDialect::for_model_family(
                self.models_manager.model_family(&cfg.model),
            ),
        );
    }

    fn finish_switch(&self, generation: u64, result: SwitchResult) -> SwitchResult {
        if !self.switches.current(generation) {
            return Err(superseded());
        }
        self.switches.pending.set(false);
        if let Some(reply) = self.switches.reply.take() {
            let _ =
                reply.send(
                    result
                        .clone()
                        .map(|model_id| crate::session::PublishedModelSwitch {
                            model_id,
                            generation,
                            agent_name: self.agent.borrow().definition().name.clone(),
                        }),
                );
        }
        result
    }

    pub(super) async fn complete_switch(&self, completion: SwitchCompletion) -> SwitchResult {
        let SwitchCompletion { generation, result } = completion;
        if !self.switches.current(generation) {
            return Err(superseded());
        }
        let candidate = match result {
            Ok(candidate) => candidate,
            Err(error) => return self.finish_switch(generation, Err(error)),
        };
        let id = acp::ModelId::new(candidate.binding.config.model.clone());
        self.switches.ready.replace(Some(candidate));
        let busy = {
            let state = self.state.lock().await;
            state.running_task.is_some() || state.finalization_gate.is_active()
        };
        if busy || self.switches.turn.borrow().is_some() {
            // A staging acknowledgement is local. Only finish_switch() replies to ACP.
            return Ok(id);
        }
        self.publish_ready_switch()
            .await
            .unwrap_or_else(|| Err(superseded()))
    }

    pub(super) async fn publish_ready_switch(&self) -> Option<SwitchResult> {
        if self.switches.turn.borrow().is_some() {
            return None;
        }
        let candidate = self.switches.ready.take()?;
        let generation = self.switches.highest.get();
        let result = self.publish_switch(generation, candidate).await;
        Some(self.finish_switch(generation, result))
    }

    async fn publish_switch(&self, generation: u64, mut candidate: PreparedSwitch) -> SwitchResult {
        let source = &candidate.source;
        let target = &candidate.binding.config;
        if candidate.rebuilt.is_some()
            && !candidate.edit_only
            && candidate.model.is_some()
            && self
                .signals_handle()
                .snapshot()
                .await
                .is_none_or(|s| s.turn_count > 0)
        {
            return Err(
                acp::Error::invalid_params().data("cannot change harness after the first turn")
            );
        }
        // A finishing turn may have appended to its own branch. Rebase only
        // the winning prompt view, never an old copy of the conversation.
        let latest = self
            .chat_state_handle
            .capture_turn_snapshot()
            .await
            .ok_or_else(unavailable)?;
        let same_row = source.binding.config.model == latest.binding.config.model
            && source.binding.config.base_url == latest.binding.config.base_url
            && source.binding.config.api_backend == latest.binding.config.api_backend
            && source.binding.credentials.route == latest.binding.credentials.route
            && source.binding.credentials.auth_type == latest.binding.credentials.auth_type;
        let same_row_patch = candidate.effort && target.model == latest.binding.config.model;
        let same_route_patch = candidate.effort
            && latest.binding.config.base_url == target.base_url
            && latest.binding.config.api_backend == target.api_backend
            && latest.binding.credentials.auth_type == candidate.binding.credentials.auth_type
            && latest.binding.credentials.api_key == candidate.binding.credentials.api_key
            && latest
                .binding
                .credentials
                .route
                .as_ref()
                .is_none_or(|route| Some(route) == candidate.binding.credentials.route.as_ref());
        if latest.head.branch != source.head.branch
            || latest.head.switch_gen != self.switches.active.get()
            || !same_row
            || (candidate.edit_only && self.edit_switch_restricted())
            || (latest.head.install_generation != source.head.install_generation
                && !same_row_patch
                && !same_route_patch)
            || ((candidate.rebuilt.is_some() || candidate.rendered.is_some())
                && !Arc::ptr_eq(&candidate.inventory, &self.tool_bridge_handle().inventory()))
        {
            return Err(unavailable());
        }
        if same_row_patch {
            let mut merged = latest.binding.clone();
            merged.config.reasoning_effort = target.reasoning_effort;
            merged.config.ultra_wire_effort = target.ultra_wire_effort;
            self.refresh_switch_capabilities(&mut merged.config);
            candidate.binding = merged;
        } else if same_route_patch {
            if latest.binding.config.temperature != source.binding.config.temperature {
                candidate.binding.config.temperature = latest.binding.config.temperature;
            }
            if latest.binding.config.extra_headers != source.binding.config.extra_headers {
                candidate.binding.config.extra_headers =
                    latest.binding.config.extra_headers.clone();
            }
        } else if target.model == source.binding.config.model
            && target.base_url == source.binding.config.base_url
            && target.api_backend == source.binding.config.api_backend
            && candidate.binding.credentials == source.binding.credentials
        {
            candidate
                .binding
                .credentials
                .clone_from(&latest.binding.credentials);
        }
        if let Some(prompt) = candidate.prompt.as_mut()
            && let Some(existing) = latest.system_prompt.as_deref()
            && let Some(start) = existing.find(xai_chat_state::MEMORY_CONTEXT_OPEN_TAG)
            && let Some(memory) = existing.get(start..)
        {
            if let Some(start) = prompt.find(xai_chat_state::MEMORY_CONTEXT_OPEN_TAG) {
                prompt.truncate(start);
            }
            *prompt = format!("{}\n\n{memory}", prompt.trim_end_matches('\n'));
        }
        if !self.switches.current(generation)
            || self
                .switches
                .reply
                .borrow()
                .as_ref()
                .is_some_and(|reply| reply.is_closed())
        {
            return Err(superseded());
        }
        let id = acp::ModelId::new(candidate.binding.config.model.clone());
        let effort = candidate.binding.config.reasoning_effort;
        let published = self
            .chat_state_handle
            .publish_turn_binding(
                latest,
                generation,
                candidate.binding,
                candidate.prompt.as_deref().map(Arc::<str>::from),
            )
            .await;
        match published {
            Some(xai_chat_state::SwitchInstall::Installed) => {}
            None if self
                .chat_state_handle
                .capture_turn_snapshot()
                .await
                .is_some_and(|s| s.head.switch_gen == generation) => {}
            _ => return Err(unavailable()),
        }

        // No yield between successful CAS and the shell-side swap.
        self.switches.active.set(generation);
        *self
            .rebuild_spec
            .session_model_id
            .write()
            .expect("session model lock poisoned") = id.clone();
        if let Some((switch, selection)) = &candidate.model {
            let sampler = &switch.sampling_config;
            self.compaction.context_window_selection.store(
                selection.map_or(0, std::num::NonZeroU64::get),
                std::sync::atomic::Ordering::Relaxed,
            );
            self.compaction
                .threshold_percent
                .set(switch.auto_compact_threshold_percent);
            self.supports_backend_search
                .set(sampler.supports_backend_search);
            self.compactions_remaining
                .set(sampler.compactions_remaining);
            self.compaction_at_tokens.set(sampler.compaction_at_tokens);
            self.signals_handle().record_model_usage(&sampler.model);
        }
        if candidate.override_model {
            self.signals_handle().set_primary_model(id.0.as_ref());
        }
        let previous = candidate.rebuilt.map(|(agent, presentation)| {
            self.rebuild_spec
                .publish_task_model_selection(&presentation);
            let previous = self.agent.borrow().definition().mcp_servers.clone();
            *self.active_agent_type.lock() = Some(agent.definition().name.clone());
            *self.agent.borrow_mut() = agent;
            previous
        });
        if let Some(rendered) = candidate.rendered {
            self.agent.borrow_mut().set_rendered_prompt(rendered);
        }
        self.invalidate_model_auth_memo();
        if let Some(prompt) = candidate.prompt {
            let mut context = self.agent.borrow().prompt_context().clone();
            context.normalize_for_persistence();
            save_prompt_context(&self.session_info, &context);
            save_system_prompt(&self.session_info, &prompt);
        }
        if candidate.model.is_some() || candidate.effort {
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::CurrentModel {
                    model_id: id.clone(),
                    agent: crate::session::persistence::PersistedAgent::Named(
                        self.agent.borrow().definition().name.clone(),
                    ),
                    reasoning_effort: Some(effort),
                    context_window: candidate.model.map(|(_, selection)| selection),
                });
        }
        self.abort_and_clear_prefire().await;
        #[cfg(test)]
        observe_model_pair_seam(self).await;
        if let Some(previous_mcp_servers) = previous {
            self.finish_bridge_publication(previous_mcp_servers).await;
        }
        self.emit_status_snapshot_detached();
        Ok(id)
    }

    // Direct commands and tests enter through the same reservation and CAS.
    pub(super) async fn switch_direct(&self, intent: SwitchIntent) -> SwitchResult {
        let generation = self.switches.reserve(None)?;
        let result = self.prepare_switch(intent).await;
        self.complete_switch(SwitchCompletion { generation, result })
            .await
    }

    #[cfg(test)]
    pub(super) async fn handle_set_session_model(
        &self,
        switch: crate::session::SessionModelSwitch,
    ) -> SwitchResult {
        self.switch_direct(resolved_model(switch)).await
    }

    #[cfg(test)]
    pub(super) async fn handle_set_reasoning_effort(
        &self,
        effort: xai_grok_sampling_types::ReasoningEffort,
    ) -> SwitchResult {
        self.switch_direct(SwitchIntent::Effort(effort, None)).await
    }

    #[cfg(test)]
    pub(super) async fn handle_rebuild_agent_for_definition(
        &self,
        definition: xai_grok_agent::AgentDefinition,
        system_prompt_label: String,
    ) -> Result<(), acp::Error> {
        self.switch_direct(SwitchIntent::Rebuild(
            Box::new(definition),
            system_prompt_label,
        ))
        .await
        .map(|_| ())
    }
    async fn prepare_rebuilt_bridge(&self, new_agent: &xai_grok_agent::Agent) {
        let projection_slot = self.last_bound_projection_slot().await;
        new_agent
            .tool_bridge()
            .update_resource(projection_slot)
            .await;
        {
            let bridge = new_agent.tool_bridge().clone();
            let snapshot = self.tool_metadata_snapshot.clone();
            let tool_index = crate::session::tool_index::Bm25ToolSearchIndex::new(snapshot);
            bridge
                .update_resource(xai_grok_tools::types::tool_index::ToolIndex(
                    std::sync::Arc::new(tool_index),
                ))
                .await;
            if let Some(client) = self.rebuild_spec.managed_gateway_tool_client.clone() {
                bridge.update_resource(client).await;
            }
            let plan_path = self.plan_mode.lock().plan_file_path().to_path_buf();
            bridge
                .update_resource(xai_grok_tools::types::resources::PlanFilePath(plan_path))
                .await;
            if let Some(display_cwd) = self.display_cwd.get() {
                bridge
                    .set_display_cwd(std::path::PathBuf::from(display_cwd))
                    .await;
            }
            bridge
                .update_resource(
                    xai_grok_tools::implementations::grok_build::workflow::WorkflowLaunchHandle(
                        self.workflow_launch_tx.clone(),
                    ),
                )
                .await;
            if !self.goal_runs_on_workflow_engine() {
                bridge
                    .update_resource(
                        xai_grok_tools::implementations::grok_build::update_goal::GoalUpdateHandle(
                            self.goal_update_tx.clone(),
                        ),
                    )
                    .await;
            }
            if let Some(reservations) = self.tool_context.task_completion_reservations.clone() {
                bridge.update_resource(reservations).await;
            }
            if let Some(gate) = self.tool_context.task_wake_suppressed.clone() {
                bridge.update_resource(gate).await;
            }
        }
    }

    async fn finish_bridge_publication(
        &self,
        previous_mcp_servers: Vec<xai_grok_agent::config::McpServerRef>,
    ) {
        self.emit_resolved_tool_overrides();
        self.queue_exit_reminder_on_approved_exit.store(
            self.is_cursor_harness(),
            std::sync::atomic::Ordering::Relaxed,
        );
        if let Err(e) = self.workspace_ops.bind_local_session(
            &self.session_id_string(),
            self.tool_context.cwd.as_path().to_path_buf(),
            self.tool_context.hunk_tracker_handle.clone(),
            self.agent.borrow().tool_bridge().toolset(),
            None,
        ) {
            tracing::warn!(error = %e, "failed to rebind local session toolset after agent rebuild");
        }
        self.inject_deny_read_globs().await;
        let overlay_definition = self.agent.borrow().definition().clone();
        let both_seats_empty =
            previous_mcp_servers.is_empty() && overlay_definition.mcp_servers.is_empty();
        let plugin_registry = self.plugin_registry.borrow().clone();
        let session_cwd = self.tool_context.cwd.as_path();
        let desired = if both_seats_empty {
            None
        } else {
            let client_seed = self.initial_client_mcp_servers.borrow().clone();
            let live = self.mcp_state.lock().await.configs.clone();
            Some(
                crate::session::agent_mcp::rematerialize_live_for_agent_seat(
                    &live,
                    &previous_mcp_servers,
                    crate::session::agent_mcp::RematerializeParams {
                        initial_client_mcp_servers: client_seed,
                        cwd: session_cwd,
                        parent_cwd: self.startup_hints.parent_cwd.as_deref(),
                        plugin_registry: plugin_registry.as_deref(),
                        compat: &self.rebuild_spec.compat,
                        definition: &overlay_definition,
                    },
                ),
            )
        };
        let (claim, config_diff, dispatch_event_tx) = {
            let mut mcp_state = self.mcp_state.lock().await;
            let config_diff = desired.and_then(|servers| mcp_state.update_configs_diff(servers));
            let dispatch_event_tx = mcp_state.client_event_tx();
            let claim = self.restart_mcp_init(&mut mcp_state);
            (claim, config_diff, dispatch_event_tx)
        };
        if let Some(diff) = config_diff {
            self.apply_mcp_config_diff(&diff, dispatch_event_tx);
        }
        self.re_register_mcp_tools_on_rebuilt_bridge().await;
        self.run_mcp_init_with_claim(claim).await;
        self.deferred_prefix.cancel();
        self.mcp_reminder_dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.send_available_commands_update(AdvertiseTrigger::HarnessRebuild)
            .await;
    }

    pub(super) async fn handle_replace_system_prompt(&self, system_prompt: String) {
        if !self.startup_hints.preserve_inherited_system
            && let Err(error) = self
                .switch_direct(SwitchIntent::Prompt(system_prompt))
                .await
        {
            tracing::warn!(?error, "prompt replacement was not published");
        }
    }

    /// Abort and join an in-flight prefire pass-1 and drop its NOTE1 cache.
    pub(super) async fn abort_and_clear_prefire(&self) {
        if let Some(handle) = self.compaction.prefire.take_handle() {
            handle.abort();
            let _ = handle.await;
            self.compaction.prefire.finish();
        }
        self.compaction.prefire.clear();
    }
}

/// The route tuple a switch hands the projector (apex-waj.35, bead `apex-waj.35`; SPEC-W2 §3.1):
/// the target row's API backend, that row's boundary regime, and its search admission — all three
/// keyed off the SAME target row. That is what keeps the backend/boundary pair honest; it does not
/// make a disagreement unconstructible. `boundary` is `model_boundary_class(row.model)` (slug
/// vocabulary) and `backend` is the row's `api_backend` (row vocabulary), so `Messages` x
/// non-`Vertex` still type-checks and is pinned LEGAL by SPEC-W2 PA-6
/// (`projection.rs::messages_target_on_a_non_vertex_boundary_still_materialises`). The guard that
/// would catch a genuinely inconsistent tuple — PA-2's release-visible fail-closed, whose test is
/// `an_inconsistent_route_tuple_demotes_and_records` (SPEC-W2 §4.1 T-2) — is owed by the projector
/// arms on apex-waj.2, not by this seam.
///
/// `row` MUST be the target row's own config, and its `api_backend` MUST be what the function reads:
/// never [`xai_grok_sampling_types::catalog_wire::infer_api_backend`] of `row.model`. That helper
/// answers `ChatCompletions` for an Anthropic slug while every claude row here is served on
/// `/messages`, so a slug-derived backend keys a D2 cell as D3 and silently demotes every vertex
/// switch. The derivation lives INSIDE this function for that reason: the hazard test hands it a row
/// whose `api_backend` disagrees with `infer_api_backend(row.model)`, so substituting the slug answer
/// here (SPEC-W2 mutant MUT-R1) reddens that test rather than passing through a call site that
/// supplies an already-correct argument. `switch_route_takes_its_backend_from_the_row_not_the_slug`
/// pins it.
///
/// `declared_tools` is the session's tool-bridge surface, bounded by ruling D1 to a declared-tool
/// type, and it is a SWITCH-time snapshot — valid only for the projector, which does not read the
/// admission. The request path does not consume it: `xai-chat-state`'s `build_conversation_request`
/// reads just the persisted row flag and recomputes `has_searchable_tools` over
/// `ConversationRequest::tools` (see `has_searchable_tools`). That is why the snapshot is taken only
/// on a row whose `supports_search_tool` is set.
#[cfg(test)]
pub(super) fn target_route_from_row(
    row: &xai_grok_sampler::SamplerConfig,
    row_supports_search_tool: bool,
    declared_tools: &[xai_grok_tools::types::definition::ToolDefinition],
) -> TargetRoute {
    TargetRoute::new(
        row.api_backend.clone(),
        xai_grok_sampling_types::conversation::projection::model_boundary_class(&row.model),
        xai_grok_sampling_types::SearchAdmission::for_row(row_supports_search_tool, declared_tools),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::config::{ModelEntry, ModelInfo};
    // The row/catalog and turn-request scaffolding is shared with `acp_session_impl/side_call.rs`
    // (`acp_session_tests/support.rs`), so the two modules cannot drift apart.
    use super::super::support::{
        actor_on_row, entry_with_search_flag, manager_with_entries, test_model_switch, turn_request,
    };
    use xai_grok_sampling_types::{ReasoningEffort, ReasoningEffortOption};

    #[tokio::test(flavor = "current_thread")]
    async fn file_edit_profile_grok_codex_grok_round_trip() {
        tokio::task::LocalSet::new()
            .run_until(file_edit_round_trip(false))
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn file_edit_profile_codex_grok_codex_round_trip() {
        tokio::task::LocalSet::new()
            .run_until(file_edit_round_trip(true))
            .await;
    }

    async fn file_edit_round_trip(start_codex: bool) {
        use xai_grok_sampling_types::{
            ApiBackend, FileEditToolProfile, HistoryProjector, PrefixPurpose, ReplayWire, ToolCall,
        };
        let (actor, _updates) = super::super::support::build_actor().await;
        let definition = if start_codex {
            xai_grok_agent::AgentDefinition::codex()
        } else {
            xai_grok_agent::AgentDefinition::default_grok_build()
        };
        let identity = definition.name.clone();
        actor
            .handle_rebuild_agent_for_definition(definition, "Original".into())
            .await
            .unwrap();
        let surface = |codex| {
            if codex {
                "apply_patch"
            } else {
                "search_replace"
            }
        };
        let row = |codex| {
            if codex {
                row_config("patch-row", ApiBackend::Responses)
            } else {
                row_config("stock-row", ApiBackend::Messages)
            }
        };
        for (id, family) in [
            ("patch-row", xai_grok_sampling_types::ModelFamily::Codex),
            ("stock-row", xai_grok_sampling_types::ModelFamily::Anthropic),
        ] {
            let mut entry = entry_with_search_flag(id, false);
            entry.info.model_family = Some(family);
            actor.models_manager.insert_test_entry(id, entry);
        }
        actor
            .handle_set_session_model(test_model_switch(row(start_codex)))
            .await
            .unwrap();
        actor.signals_handle().increment_turn();
        assert!(actor.signals_handle().snapshot().await.unwrap().turn_count > 0);
        let arguments = |codex| {
            if codex {
                serde_json::json!({"patch":"*** Begin Patch\n*** Add File: a\n+text\n*** End Patch"})
            } else {
                serde_json::json!({"file_path":"a","old_string":"text","new_string":"done"})
            }
        };
        let edit_call = |codex| {
            ConversationItem::assistant_tool_calls(vec![ToolCall {
                id: "reused".into(),
                namespace: None,
                name: surface(codex).into(),
                arguments: arguments(codex).to_string().into(),
            }])
        };
        let original = actor.turn_inventory();
        let names = |inventory: &xai_grok_tools::contract::ToolInventory| {
            inventory
                .tool_definitions()
                .map(|t| t.function.name.clone())
                .collect::<Vec<_>>()
        };
        let mut history = vec![
            ConversationItem::system("original"),
            ConversationItem::user("first"),
            edit_call(!start_codex),
            ConversationItem::tool_result("reused", "foreign result"),
            ConversationItem::user("second"),
            edit_call(start_codex),
            ConversationItem::tool_result("reused", "local result"),
            ConversationItem::user("third"),
            edit_call(start_codex),
        ];
        actor
            .chat_state_handle
            .replace_conversation(history.clone());
        let pin = actor.pin_turn().await.unwrap();
        let intent = |codex| {
            let sampler = row(codex);
            let target = if codex { "codex" } else { "grok-build" };
            let profile = FileEditToolProfile::for_model(target, sampler.effective_patch_mode());
            let mut switch = test_model_switch(sampler);
            switch.file_edit_profile = Some(profile);
            switch.apply_prompt_override = true;
            resolved_model(switch)
        };
        actor.switch_direct(intent(!start_codex)).await.unwrap();
        assert_eq!(actor.current_model_id().await, row(start_codex).model);
        assert!(Arc::ptr_eq(&original, &actor.turn_inventory()));
        assert!(
            original
                .validate_call(surface(start_codex), &arguments(start_codex))
                .is_ok()
        );
        assert!(original.tool_identity(surface(!start_codex)).is_none());
        // The original turn still owns the pending edit and closes it once.
        let interrupted = ConversationItem::tool_result_error("reused", "interrupted");
        actor
            .chat_state_handle
            .push_tool_result(interrupted.clone());
        history.push(interrupted);
        let canonical = serde_json::to_vec(&history).unwrap();
        pin.finish().await;
        actor
            .chat_state_handle
            .push_tool_result(ConversationItem::tool_result(
                "reused",
                "late response to interrupted edit",
            ));
        for codex in [!start_codex, start_codex] {
            if codex == start_codex {
                actor.switch_direct(intent(codex)).await.unwrap();
            }
            assert_eq!(actor.current_model_id().await, row(codex).model);
            assert_eq!(actor.agent.borrow().definition().name, identity);
            let inventory = actor.turn_inventory();
            assert!(
                inventory
                    .validate_call(surface(codex), &arguments(codex))
                    .is_ok()
            );
            assert!(inventory.tool_identity(surface(!codex)).is_none());
            if codex {
                assert!(inventory.tool_identity("write").is_none());
            }
            if codex == start_codex {
                assert_eq!(names(&inventory), names(&original));
            }
            let stored = actor.chat_state_handle.get_conversation().await;
            assert_eq!(serde_json::to_vec(&stored).unwrap(), canonical);
            assert_eq!(
                actor
                    .compaction
                    .count
                    .load(std::sync::atomic::Ordering::Relaxed),
                0
            );
            let defs = inventory.tool_definitions().cloned().collect::<Vec<_>>();
            let tools = actor.turn_base_tool_specs(&defs);
            let request = super::super::support::turn_request_over(&actor, tools).await;
            let config = actor.chat_state_handle.get_sampling_config().await.unwrap();
            let request = HistoryProjector::compile_prefix(&config, request, PrefixPurpose::Main);
            let request = HistoryProjector::compile_prefix(&config, request, PrefixPurpose::Main);
            let Some(ConversationItem::System(head)) = request.items.first() else {
                panic!("missing system head")
            };
            assert_eq!(
                head.content
                    .matches("File editing tools have changed.")
                    .count(),
                usize::from(codex != start_codex)
            );
            let wire = if codex {
                ReplayWire::Responses
            } else {
                ReplayWire::Messages
            };
            let projected = HistoryProjector::wire_history(&request.items, wire, !codex);
            let calls: Vec<_> = projected
                .items
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::Assistant(a) => a.tool_calls.first(),
                    _ => None,
                })
                .collect();
            let results: Vec<_> = projected
                .items
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::ToolResult(t) => Some(t),
                    _ => None,
                })
                .collect();
            assert_eq!(
                calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
                [
                    surface(!start_codex),
                    surface(start_codex),
                    surface(start_codex)
                ]
            );
            assert_eq!(
                calls
                    .iter()
                    .map(|c| &c.id)
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                3
            );
            assert_eq!(results.len(), 3);
            for (call, result) in calls.into_iter().zip(results) {
                assert_eq!(call.id.as_ref(), result.tool_call_id);
            }
        }
    }

    fn row_intent(name: &str, label: &str, limit: u8) -> SwitchIntent {
        let mut sampler = row_config(name, xai_grok_sampling_types::ApiBackend::Responses);
        sampler.base_url = format!("https://{name}.example/v1");
        sampler.reasoning_effort = Some(ReasoningEffort::High);
        let mut switch = test_model_switch(sampler);
        switch.apply_prompt_override = true;
        switch.system_prompt_label = label.to_owned();
        switch.auto_compact_threshold_percent = limit;
        resolved_model(switch)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn file_edit_profile_model_switch_handler_round_trips_both_roles() {
        use crate::agent::handlers::model_switch::{
            ConfigNotice, SwitchContextWindow, SwitchEffort, apply,
        };
        use crate::agent::mvp_agent::{build_minimal_agent_for_tests, make_live_session_handle};
        use xai_grok_sampling_types::{ApiBackend, ModelFamily};
        tokio::task::LocalSet::new()
            .run_until(async {
                for start_codex in [false, true] {
                    let agent = build_minimal_agent_for_tests();
                    let (actor, _updates) = super::super::support::build_actor().await;
                    let row = |codex| if codex { "patch-row" } else { "stock-row" };
                    for (id, role, family, backend) in [
                        (
                            "patch-row",
                            "codex",
                            ModelFamily::Codex,
                            ApiBackend::Responses,
                        ),
                        (
                            "stock-row",
                            "grok-build",
                            ModelFamily::Anthropic,
                            ApiBackend::Messages,
                        ),
                    ] {
                        let mut entry = entry_with_search_flag(id, false);
                        entry.info.model_family = Some(family);
                        entry.info.agent_type = role.to_owned();
                        entry.info.api_backend = backend;
                        entry.api_key = Some("switch-test-key".to_owned());
                        actor.models_manager.insert_test_entry(id, entry.clone());
                        agent.models_manager.insert_test_entry(id, entry);
                    }
                    let definition = if start_codex {
                        xai_grok_agent::AgentDefinition::codex()
                    } else {
                        xai_grok_agent::AgentDefinition::default_grok_build()
                    };
                    let role = definition.name.clone();
                    actor
                        .handle_rebuild_agent_for_definition(definition, "Original".into())
                        .await
                        .unwrap();
                    let original = row(start_codex);
                    actor
                        .handle_set_session_model(test_model_switch(row_config(
                            original,
                            if start_codex {
                                ApiBackend::Responses
                            } else {
                                ApiBackend::Messages
                            },
                        )))
                        .await
                        .unwrap();
                    actor.signals_handle().increment_turn();
                    let sid = acp::SessionId::new("profile-round-trip");
                    let (mut handle, _tx, mut commands) = make_live_session_handle(&sid, None);
                    handle.model_id = acp::ModelId::new(original);
                    handle.agent_name = role.clone();
                    handle.chat_state_handle = actor.chat_state_handle.clone();
                    handle.signals_handle = actor.signals_handle().clone();
                    agent.insert_resident(&sid, handle);
                    for codex in [!start_codex, start_codex] {
                        let response = apply(
                            &agent,
                            acp::SetSessionModelRequest::new(
                                sid.clone(),
                                acp::ModelId::new(row(codex)),
                            ),
                            SwitchEffort::Preserve,
                            SwitchContextWindow::Preserve,
                            ConfigNotice::Skip,
                        );
                        let publish = async {
                            let Some(crate::session::SessionCommand::SetSessionModel {
                                active_agent,
                                switch,
                                responds_to,
                            }) = commands.recv().await
                            else {
                                panic!("expected model switch")
                            };
                            let (completed, mut rx) = mpsc::unbounded_channel();
                            actor.begin_switch(
                                SwitchIntent::Model(switch),
                                Some(responds_to),
                                &completed,
                            );
                            let _ = active_agent.send(actor.active_agent_type.lock().clone());
                            actor.complete_switch(rx.recv().await.unwrap()).await
                        };
                        let (response, published) = tokio::join!(response, publish);
                        response.unwrap();
                        assert_eq!(published.unwrap().0.as_ref(), row(codex));
                        let resident = agent.resident_handle(&sid).unwrap();
                        assert_eq!(resident.model_id.0.as_ref(), row(codex));
                        assert_eq!(resident.agent_name, role);
                        assert_eq!(
                            resident.last_applied_switch_gen,
                            actor.switches.active.get()
                        );
                        assert_eq!(
                            live_edit_slot(&actor.turn_inventory()),
                            Some(if codex {
                                "apply_patch"
                            } else {
                                "search_replace"
                            })
                        );
                    }
                }
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn review_2b_file_edit_profile_shadow_keeps_its_tools_on_same_family_switch() {
        use xai_grok_agent::AgentDefinition;
        use xai_grok_sampling_types::{ApiBackend, FileEditToolProfile};
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, _updates) = super::super::support::build_actor().await;
                let mut shadow = AgentDefinition::builtin_defaults("grok-build", "shadow");
                shadow.session_tools_allowlist = Some(vec!["read_file".into()]);
                actor
                    .handle_rebuild_agent_for_definition(shadow, "Original".into())
                    .await
                    .unwrap();
                let inventory = actor.turn_inventory();
                assert!(live_edit_slot(&inventory).is_none());
                actor.plan_mode.lock().arm_active();
                let mut same = test_model_switch(row_config("stock-next", ApiBackend::Messages));
                same.file_edit_profile = Some(FileEditToolProfile::StockEdit);
                same.apply_prompt_override = true;
                actor.handle_set_session_model(same).await.unwrap();
                assert_eq!(actor.current_model_id().await, "stock-next");
                let mut cross = test_model_switch(row_config("patch-next", ApiBackend::Responses));
                cross.file_edit_profile = Some(FileEditToolProfile::ApplyPatchJson);
                cross.apply_prompt_override = true;
                assert!(actor.handle_set_session_model(cross).await.is_err());
                assert_eq!(actor.current_model_id().await, "stock-next");
                assert!(Arc::ptr_eq(&inventory, &actor.turn_inventory()));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn review_2b_file_edit_profile_return_checks_the_swapped_slot_in_plan_mode() {
        use xai_grok_sampling_types::{ApiBackend, FileEditToolProfile};
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, _updates) = super::super::support::build_actor().await;
                actor
                    .handle_rebuild_agent_for_definition(
                        xai_grok_agent::AgentDefinition::default_grok_build(),
                        "Original".into(),
                    )
                    .await
                    .unwrap();
                let patch = |name| {
                    let mut target = test_model_switch(row_config(name, ApiBackend::Responses));
                    target.apply_prompt_override = true;
                    target.file_edit_profile = Some(FileEditToolProfile::ApplyPatchJson);
                    target
                };
                actor
                    .handle_set_session_model(patch("patch-first"))
                    .await
                    .unwrap();
                let inventory = actor.turn_inventory();
                assert_eq!(live_edit_slot(&inventory), Some("apply_patch"));
                actor.plan_mode.lock().arm_active();
                actor
                    .handle_set_session_model(patch("patch-next"))
                    .await
                    .unwrap();
                let mut stock = test_model_switch(row_config("stock-return", ApiBackend::Messages));
                stock.apply_prompt_override = true;
                stock.file_edit_profile = Some(FileEditToolProfile::StockEdit);
                assert!(actor.handle_set_session_model(stock).await.is_err());
                assert_eq!(actor.current_model_id().await, "patch-next");
                assert!(Arc::ptr_eq(&inventory, &actor.turn_inventory()));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn file_edit_profile_plan_mode_entered_during_pending_edit_blocks_publication() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, _updates) = super::super::support::build_actor().await;
                actor
                    .handle_rebuild_agent_for_definition(
                        xai_grok_agent::AgentDefinition::default_grok_build(),
                        "Original".into(),
                    )
                    .await
                    .unwrap();
                let inventory = actor.turn_inventory();
                let pin = actor.pin_turn().await.unwrap();
                let head = pin.context.snapshot.head;
                let mut target = test_model_switch(row_config(
                    "patch-row",
                    xai_grok_sampling_types::ApiBackend::Responses,
                ));
                target.apply_prompt_override = true;
                target.file_edit_profile =
                    Some(xai_grok_sampling_types::FileEditToolProfile::ApplyPatchJson);
                actor.handle_set_session_model(target).await.unwrap();
                assert!(actor.switches.pending());
                actor.plan_mode.lock().arm_active();
                pin.finish().await;
                let current = actor
                    .chat_state_handle
                    .capture_turn_snapshot()
                    .await
                    .unwrap();
                assert_eq!(current.head, head);
                assert!(Arc::ptr_eq(&inventory, &actor.turn_inventory()));
                assert!(!actor.switches.pending());
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn file_edit_profile_failed_target_keeps_the_entire_original_binding() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, _updates) = super::super::support::build_actor().await;
                let mut definition = xai_grok_agent::AgentDefinition::default_grok_build();
                definition.session_tools_denylist = Some(vec!["apply_patch".into()]);
                actor
                    .handle_rebuild_agent_for_definition(definition, "Original".into())
                    .await
                    .unwrap();
                actor.signals_handle().increment_turn();
                let original = actor
                    .chat_state_handle
                    .capture_turn_snapshot()
                    .await
                    .unwrap();
                let inventory = actor.turn_inventory();
                assert_eq!(live_edit_slot(&inventory), Some("search_replace"));
                let mut target = test_model_switch(row_config(
                    "forbidden-row",
                    xai_grok_sampling_types::ApiBackend::Responses,
                ));
                target.file_edit_profile =
                    Some(xai_grok_sampling_types::FileEditToolProfile::ApplyPatchJson);
                target.apply_prompt_override = true;
                assert!(actor.handle_set_session_model(target).await.is_err());
                let current = actor
                    .chat_state_handle
                    .capture_turn_snapshot()
                    .await
                    .unwrap();
                assert_eq!(current.head, original.head);
                assert_eq!(current.binding.config.model, original.binding.config.model);
                assert_eq!(current.system_prompt, original.system_prompt);
                assert!(Arc::ptr_eq(&inventory, &actor.turn_inventory()));
                assert!(!actor.switches.pending());
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn review_2a_resume_applies_window_before_pinning_the_transport() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (manager, _tmp) = manager_with_entries();
                let mut entry = entry_with_search_flag("resume-row", false);
                let window = std::num::NonZeroU64::new(500_000).unwrap();
                entry.info.context_windows.push(window);
                manager.insert_test_entry("resume-row", entry);
                let actor = actor_on_row("resume-row", manager).await;
                actor
                    .compaction
                    .context_window_selection
                    .store(window.get(), std::sync::atomic::Ordering::Relaxed);
                let pin = actor.pin_turn().await.unwrap();
                assert_eq!(pin.context.snapshot.binding.config.context_window, window);
                assert!(actor.capture_turn_history().await.is_some());
                pin.finish().await;
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn review_2a_rewound_cancel_publishes_the_staged_switch() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, _updates) = super::super::support::build_actor().await;
                let pin = actor.pin_turn().await.unwrap();
                let opening = &pin.context.snapshot.head;
                actor
                    .switch_direct(row_intent("row-b", "Beta", 70))
                    .await
                    .unwrap();
                assert_ne!(actor.current_model_id().await, "row-b");
                let outcome = actor
                    .finish_rewound_cancel(
                        super::super::support::user_item("rewind", "owner"),
                        Some(0),
                        0,
                        true,
                    )
                    .await;
                assert!(outcome.settled && outcome.turn_stopped);
                let live = actor
                    .chat_state_handle
                    .capture_turn_snapshot()
                    .await
                    .unwrap();
                assert_eq!(live.binding.config.model, "row-b");
                assert_eq!(live.head.install_generation, opening.install_generation + 1);
                assert!(live.head.history_revision > opening.history_revision);
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn review_2a_prompt_uses_actor_row_on_return_switch() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, _updates) = super::super::support::build_actor().await;
                for (row, label) in [("row-a", "Alpha"), ("row-b", "Beta"), ("row-a", "Alpha")] {
                    actor
                        .switch_direct(row_intent(row, label, 70))
                        .await
                        .unwrap();
                    let live = actor
                        .chat_state_handle
                        .capture_turn_snapshot()
                        .await
                        .unwrap();
                    assert_eq!(live.binding.config.model, row);
                    assert!(live.system_prompt.unwrap().contains(label));
                }
                assert!(
                    actor
                        .switch_direct(SwitchIntent::Effort(
                            ReasoningEffort::High,
                            Some(acp::ModelId::new("row-b")),
                        ))
                        .await
                        .is_err()
                );
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn switch_gen_reverse_completion_pins_retry_prompt_inventory_and_model() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (gateway, _gateway_rx) = mpsc::unbounded_channel();
                let (persistence, mut records) = mpsc::unbounded_channel();
                let actor = Arc::new(
                    super::super::support::create_test_actor(0, 256_000, 85, gateway, persistence)
                        .await,
                );
                actor.chat_state_handle.replace_conversation(vec![
                    ConversationItem::system(
                        "original\n\n<memory-context>\nfrozen\n</memory-context>",
                    ),
                    ConversationItem::user("question"),
                ]);
                actor.switches.highest.set(6);
                actor
                    .switch_direct(row_intent("row-a", "Alpha", 80))
                    .await
                    .unwrap();
                while records.try_recv().is_ok() {}
                let epoch = actor.turn_report.epoch();
                let turn = actor.capture_turn_context(epoch).await.unwrap();
                let original = &turn.snapshot;
                assert_eq!(original.head.switch_gen, 7);
                let (tx, mut rx) = mpsc::unbounded_channel();
                let (b_tx, b_rx) = oneshot::channel();
                let (c_tx, mut c_rx) = oneshot::channel();
                actor.begin_switch(row_intent("row-b", "Beta", 70), Some(b_tx), &tx);
                actor.begin_switch(row_intent("row-c", "Gamma", 60), Some(c_tx), &tx);
                assert!(b_rx.await.unwrap().is_err());
                let mut results = [rx.recv().await.unwrap(), rx.recv().await.unwrap()];
                results.sort_by_key(|completion| completion.generation);
                let [b, c] = results;
                assert_eq!((b.generation, c.generation), (8, 9));
                actor.complete_switch(c).await.unwrap();
                assert!(actor.complete_switch(b).await.is_err());
                assert!(matches!(
                    c_rx.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                assert_eq!(actor.current_model_id().await, "row-a");
                assert_eq!(actor.compaction.threshold_percent.get(), 80);
                assert!(Arc::ptr_eq(&turn.inventory, &actor.turn_inventory()));
                assert_eq!(
                    actor
                        .rebuild_spec
                        .session_model_id
                        .read()
                        .unwrap()
                        .0
                        .as_ref(),
                    "row-a"
                );
                assert_eq!(
                    actor.agent.borrow().prompt_context().system_prompt_label,
                    "Alpha"
                );
                assert_eq!(
                    actor
                        .chat_state_handle
                        .patch_api_key(
                            original.binding.clone(),
                            Some("same-authority-refresh".into()),
                        )
                        .await,
                    Some(true),
                );
                let (side, side_items) = actor.capture_turn_history().await.unwrap();
                assert_eq!(side.head, original.head);
                assert_eq!(side.binding.config.model, "row-a");
                assert_eq!(
                    side.binding.credentials.api_key.as_deref(),
                    Some("same-authority-refresh")
                );
                assert!(
                    matches!(side_items.first(), Some(ConversationItem::System(system))
                if system.content.contains("Alpha") && system.content.contains("frozen"))
                );
                let candidates = || xai_chat_state::NativeToolCandidates::builtins_only(Vec::new());
                let mut expected = None;
                for attempt in ["first", "retry"] {
                    let (request, binding, head) = actor
                        .chat_state_handle
                        .build_pinned_conversation(
                            original,
                            expected,
                            candidates(),
                            None,
                            false,
                            None,
                            "lineage".into(),
                            attempt.into(),
                        )
                        .await
                        .unwrap();
                    assert_eq!(binding.config.model, "row-a");
                    assert_eq!(
                        binding.credentials.api_key.as_deref(),
                        Some("same-authority-refresh")
                    );
                    assert_eq!(request.reasoning_effort, Some(ReasoningEffort::High));
                    assert!(
                        matches!(request.items.first(), Some(ConversationItem::System(system))
                    if system.content.contains("Alpha") && system.content.contains("frozen"))
                    );
                    expected = Some(head);
                }
                actor
                    .chat_state_handle
                    .push_model_output(ConversationItem::assistant("accepted"));
                assert!(
                    actor
                        .chat_state_handle
                        .build_pinned_conversation(
                            original,
                            expected,
                            candidates(),
                            None,
                            false,
                            None,
                            "lineage".into(),
                            "stale".into(),
                        )
                        .await
                        .is_none()
                );
                let canonical =
                    serde_json::to_vec(&actor.chat_state_handle.get_conversation().await).unwrap();
                while let Ok(record) = records.try_recv() {
                    assert!(!matches!(record, PersistenceMsg::CurrentModel { .. }));
                }
                actor.switches.turn.take();
                actor.publish_ready_switch().await.unwrap().unwrap();
                let published = c_rx.await.unwrap().unwrap();
                assert_eq!(published.model_id.0.as_ref(), "row-c");
                assert_eq!(published.generation, 9);
                assert_eq!(published.agent_name, actor.agent.borrow().definition().name);
                let installed = actor
                    .chat_state_handle
                    .capture_turn_snapshot()
                    .await
                    .unwrap();
                assert_eq!(installed.head.switch_gen, 9);
                assert_eq!(
                    installed.head.install_generation,
                    original.head.install_generation + 1
                );
                assert_eq!(installed.binding.config.model, "row-c");
                assert_ne!(
                    installed.binding.credentials.api_key.as_deref(),
                    Some("same-authority-refresh")
                );
                assert_eq!(
                    actor.agent.borrow().prompt_context().system_prompt_label,
                    "Gamma"
                );
                assert_eq!(actor.compaction.threshold_percent.get(), 60);
                assert_eq!(
                    actor
                        .rebuild_spec
                        .session_model_id
                        .read()
                        .unwrap()
                        .0
                        .as_ref(),
                    "row-c"
                );
                assert!(installed.system_prompt.unwrap().contains("frozen"));
                assert_eq!(
                    canonical,
                    serde_json::to_vec(&actor.chat_state_handle.get_conversation().await).unwrap()
                );
                let mut persisted = Vec::new();
                while let Ok(record) = records.try_recv() {
                    if let PersistenceMsg::CurrentModel { model_id, .. } = record {
                        persisted.push(model_id.0.to_string());
                    }
                }
                assert_eq!(persisted, ["row-c"]);
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn switch_gen_delayed_settings_rebuild_and_prompt_share_one_boundary() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, _updates) = super::super::support::build_actor().await;
                use crate::agent::remote_config::task_model_policy::TaskModelSelection;
                actor
                    .rebuild_spec
                    .task_model_selection
                    .set(TaskModelSelection::Inherited);
                let old_bridge = actor.agent.borrow().tool_bridge().clone();
                let old_slot = actor.rebuild_spec.session_model_id.read().unwrap().clone();
                let pin = actor.pin_turn().await.unwrap();
                let (send, mut prepared) = mpsc::unbounded_channel();
                let (settings, pending) = oneshot::channel();
                let (reply, result) = oneshot::channel();
                actor.begin_switch(SwitchIntent::Model(pending), Some(reply), &send);
                assert_eq!(actor.switches.highest.get(), 1);
                actor
                    .handle_rebuild_agent_for_definition(
                        xai_grok_agent::AgentDefinition::default_grok_build(),
                        "Candidate".to_owned(),
                    )
                    .await
                    .unwrap();
                assert!(result.await.unwrap().is_err());
                assert!(
                    actor
                        .switches
                        .ready
                        .borrow()
                        .as_ref()
                        .is_some_and(|candidate| candidate.rebuilt.is_some())
                );
                assert!(Arc::ptr_eq(&old_bridge, actor.agent.borrow().tool_bridge()));
                assert_eq!(
                    old_slot,
                    *actor.rebuild_spec.session_model_id.read().unwrap()
                );
                assert_eq!(
                    actor.rebuild_spec.task_model_selection.get(),
                    TaskModelSelection::Inherited
                );

                actor
                    .handle_replace_system_prompt("published prompt".into())
                    .await;
                assert_eq!(actor.switches.highest.get(), 3);
                assert!(Arc::ptr_eq(&old_bridge, actor.agent.borrow().tool_bridge()));
                assert_eq!(
                    actor
                        .chat_state_handle
                        .capture_turn_snapshot()
                        .await
                        .unwrap()
                        .head,
                    pin.context.snapshot.head
                );
                let sampler =
                    row_config("late-row", xai_grok_sampling_types::ApiBackend::Responses);
                assert!(settings.send((test_model_switch(sampler), None)).is_ok());
                assert!(
                    actor
                        .complete_switch(prepared.recv().await.unwrap())
                        .await
                        .is_err()
                );
                pin.finish().await;
                let installed = actor
                    .chat_state_handle
                    .capture_turn_snapshot()
                    .await
                    .unwrap();
                assert_eq!(installed.head.switch_gen, 3);
                assert_eq!(installed.system_prompt.as_deref(), Some("published prompt"));
                assert_eq!(
                    actor.rebuild_spec.task_model_selection.get(),
                    TaskModelSelection::Inherited
                );
                assert!(Arc::ptr_eq(&old_bridge, actor.agent.borrow().tool_bridge()));

                let pin = actor.pin_turn().await.unwrap();
                actor
                    .handle_rebuild_agent_for_definition(
                        xai_grok_agent::AgentDefinition::default_grok_build(),
                        "Winner".into(),
                    )
                    .await
                    .unwrap();
                assert!(Arc::ptr_eq(&old_bridge, actor.agent.borrow().tool_bridge()));
                pin.finish().await;
                assert!(!Arc::ptr_eq(
                    &old_bridge,
                    actor.agent.borrow().tool_bridge()
                ));
                assert_eq!(
                    actor.rebuild_spec.task_model_selection.get(),
                    TaskModelSelection::Selectable
                );
                assert_eq!(
                    actor.agent.borrow().prompt_context().system_prompt_label,
                    "Winner"
                );
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn switch_gen_failure_cancellation_and_late_completion_never_revive_an_older_intent() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (actor, _) = super::super::support::build_actor().await;
                let original = actor
                    .chat_state_handle
                    .capture_turn_snapshot()
                    .await
                    .unwrap();
                for late in [true, false] {
                    let b_gen = actor.switches.reserve(None).unwrap();
                    let b = SwitchCompletion {
                        generation: b_gen,
                        result: actor.prepare_switch(row_intent("row-b", "Beta", 70)).await,
                    };
                    let c_gen = actor.switches.reserve(None).unwrap();
                    let c = SwitchCompletion {
                        generation: c_gen,
                        result: Err(unavailable()),
                    };
                    if late {
                        assert!(actor.complete_switch(c).await.is_err());
                        assert!(actor.complete_switch(b).await.is_err());
                    } else {
                        assert!(actor.complete_switch(b).await.is_err());
                        assert!(actor.publish_ready_switch().await.is_none());
                        assert!(actor.switches.pending());
                        assert!(actor.complete_switch(c).await.is_err());
                    }
                    assert!(!actor.switches.pending());
                }
                let (tx, rx) = oneshot::channel();
                let generation = actor.switches.reserve(Some(tx)).unwrap();
                drop(rx);
                let result = actor.prepare_switch(row_intent("row-c", "Gamma", 60)).await;
                assert!(
                    actor
                        .complete_switch(SwitchCompletion { generation, result })
                        .await
                        .is_err()
                );
                assert_eq!(
                    actor
                        .chat_state_handle
                        .capture_turn_snapshot()
                        .await
                        .unwrap()
                        .head,
                    original.head
                );
            })
            .await;
    }

    fn entry_with_menu(id: &str, supports: bool, menu: &[(ReasoningEffort, bool)]) -> ModelEntry {
        let mut info = ModelInfo::fallback(id);
        info.supports_reasoning_effort = supports;
        info.reasoning_efforts = menu
            .iter()
            .map(|(effort, default)| ReasoningEffortOption {
                id: effort.as_str().to_owned(),
                value: *effort,
                label: effort.as_str().to_owned(),
                description: None,
                default: *default,
            })
            .collect();
        ModelEntry {
            info,
            mtls_cert_dir: None,
            api_key: None,
            env_key: None,
            auth_provider: None,
            api_base_url: None,
        }
    }

    /// S7 (SDD §4, M1 fix — the /effort seed): the /effort write path
    /// (`handle_set_reasoning_effort`) seeds `ultra_wire_effort` against the
    /// POST-routing model alongside the raw effort write; the
    /// unsupported-model Err early return leaves both fields untouched.
    /// Harness: the session-actor test support (`create_test_actor_ex`,
    /// `#[path] mod support` in acp_session.rs); the actor's
    /// `models_manager` is swapped for a manager carrying the menu under
    /// test.
    #[tokio::test(flavor = "current_thread")]
    async fn effort_path_seeds_the_field() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                // (i) supported model advertising ultra: /effort ultra writes
                // reasoning_effort = Some(Ultra) AND
                // ultra_wire_effort = Some(Xhigh)
                {
                    let (gateway_tx, _gateway_rx) =
                        tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
                    let (persistence_tx, _persistence_rx) =
                        tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                    let (mut actor, _event_rx) =
                        super::super::support::create_test_actor_ex(
                            0,
                            256_000,
                            85,
                            gateway_tx,
                            persistence_tx,
                        )
                        .await;
                    let (manager, _tmp) = manager_with_entries();
                    manager.insert_test_entry(
                        "qwen-ultra",
                        entry_with_menu(
                            "qwen-ultra",
                            true,
                            &[
                                (ReasoningEffort::Ultra, false),
                                (ReasoningEffort::Xhigh, true),
                                (ReasoningEffort::Medium, false),
                                (ReasoningEffort::Low, false),
                            ],
                        ),
                    );
                    actor.models_manager = manager;
                    let mut cfg = actor
                        .chat_state_handle
                        .get_sampling_config()
                        .await
                        .expect("the test actor carries a sampling config");
                    cfg.model = "qwen-ultra".to_string();
                    actor.chat_state_handle.update_sampling_config(cfg);
                    let actor = std::sync::Arc::new(actor);
                    let model_id = actor
                        .handle_set_reasoning_effort(ReasoningEffort::Ultra)
                        .await
                        .expect("an ultra-advertising menu accepts /effort ultra");
                    assert_eq!(model_id.0.as_ref(), "qwen-ultra");
                    let cfg = actor
                        .chat_state_handle
                        .get_sampling_config()
                        .await
                        .expect("the config persists after the /effort write");
                    assert_eq!(
                        cfg.reasoning_effort,
                        Some(ReasoningEffort::Ultra),
                        "the raw /effort write lands"
                    );
                    assert_eq!(
                        cfg.ultra_wire_effort,
                        Some(ReasoningEffort::Xhigh),
                        "the /effort writer must seed ultra_wire_effort against the POST-routing model"
                    );
                }
                // (ii) unsupported model: the Err early return leaves BOTH
                // fields untouched
                {
                    let (gateway_tx, _gateway_rx) =
                        tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
                    let (persistence_tx, _persistence_rx) =
                        tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
                    let (mut actor, _event_rx) =
                        super::super::support::create_test_actor_ex(
                            0,
                            256_000,
                            85,
                            gateway_tx,
                            persistence_tx,
                        )
                        .await;
                    let (manager, _tmp) = manager_with_entries();
                    manager.insert_test_entry(
                        "no-effort-model",
                        entry_with_menu(
                            "no-effort-model",
                            false,
                            &[(ReasoningEffort::Low, true)],
                        ),
                    );
                    actor.models_manager = manager;
                    let mut cfg = actor
                        .chat_state_handle
                        .get_sampling_config()
                        .await
                        .expect("the test actor carries a sampling config");
                    cfg.model = "no-effort-model".to_string();
                    cfg.reasoning_effort = Some(ReasoningEffort::Medium);
                    cfg.ultra_wire_effort = Some(ReasoningEffort::High);
                    actor.chat_state_handle.update_sampling_config(cfg);
                    let actor = std::sync::Arc::new(actor);
                    let result = actor.handle_set_reasoning_effort(ReasoningEffort::Ultra).await;
                    assert!(
                        result.is_err(),
                        "the unsupported-model support check must reject the /effort write"
                    );
                    let cfg = actor
                        .chat_state_handle
                        .get_sampling_config()
                        .await
                        .expect("the config persists after the rejected /effort write");
                    assert_eq!(
                        cfg.reasoning_effort,
                        Some(ReasoningEffort::Medium),
                        "the rejected /effort write leaves reasoning_effort untouched"
                    );
                    assert_eq!(
                        cfg.ultra_wire_effort,
                        Some(ReasoningEffort::High),
                        "the rejected /effort write leaves ultra_wire_effort untouched"
                    );
                }
            })
            .await;
    }

    /// One declared tool, as the switch site hands it to [`target_route_from_row`] — the session's
    /// tool-bridge surface is a `Vec<ToolDefinition>` and the producer only ever asks whether
    /// it is empty, so this is the real element type, not a stand-in.
    fn one_declared_tool() -> Vec<xai_grok_tools::types::definition::ToolDefinition> {
        vec![xai_grok_tools::types::definition::ToolDefinition::function(
            "read_file",
            None::<String>,
            serde_json::json!({ "type": "object" }),
        )]
    }

    /// The target row as the switch site actually holds it: a `SamplerConfig`, which is what
    /// `handle_set_session_model` receives and what `target_route_from_row` reads both of its
    /// row-derived axes from. Only `model` and `api_backend` matter to the tuple, so the rest is
    /// the default config.
    fn row_config(
        model_id: &str,
        api_backend: xai_grok_sampling_types::ApiBackend,
    ) -> xai_grok_sampler::SamplerConfig {
        xai_grok_sampler::SamplerConfig {
            model: model_id.to_owned(),
            api_backend,
            ..Default::default()
        }
    }

    /// The hazard test the brief demands (SPEC-W2 §3.1 / T-1's shell half): `ApiBackend`
    /// comes from the ROW, never from the slug. `infer_api_backend` answers
    /// `ChatCompletions` for an Anthropic slug (`catalog_wire.rs:79-81` — "Claude stays on
    /// Chat Completions until the native `/v1/messages` port lands"), while every claude row
    /// in this deploy is served on `/v1/messages`. A tuple assembled from the slug therefore
    /// keys a `/messages` cell with the ChatCompletions backend, and the discovery ladder
    /// answers D3 Demote where it should answer D2 Materialise.
    ///
    /// What makes this a KILLER rather than a restatement is that the row is handed over as a
    /// `SamplerConfig` and `target_route_from_row` does the deriving: the fixture sets
    /// `api_backend: Messages` on a slug whose `infer_api_backend` answer is `ChatCompletions`, so
    /// MUT-R1 — substituting `infer_api_backend(cfg.model)` for `cfg.api_backend` inside that
    /// function — lands on the first assertion. It is not pinned anywhere downstream: the
    /// projector consumes only `route.boundary()` and `TargetRoute::backend()` has no production
    /// reader until the apex-waj.2 arms land, so a test that passed the backend in as an argument
    /// would leave that substitution invisible tree-wide.
    #[test]
    fn switch_route_takes_its_backend_from_the_row_not_the_slug() {
        use xai_grok_sampling_types::ApiBackend;
        let claude_row = "claude-opus-5";
        let route = target_route_from_row(
            &row_config(claude_row, ApiBackend::Messages),
            /* row_supports_search_tool */ true,
            &one_declared_tool(),
        );
        assert_eq!(
            route.backend(),
            ApiBackend::Messages,
            "a claude switch must not demote its ApiBackend"
        );
        assert_eq!(
            xai_grok_sampling_types::catalog_wire::infer_api_backend(claude_row),
            ApiBackend::ChatCompletions,
            "the slug answer really is the wrong one — if this flips, the test above \
             has stopped distinguishing the two sources"
        );
        assert_eq!(
            route.boundary(),
            xai_grok_sampling_types::conversation::projection::Boundary::Vertex,
            "the same row is a Vertex boundary: both axes of the tuple come from one row"
        );
    }

    /// The admission half of the tuple, from the row flag and the declared surface — the
    /// two signals ruling D1 folds. Dropping either from the tuple the shell builds (brief
    /// mutant 1) cannot pass this: an admission that is always closed makes every admitted
    /// row look like the XT-11 row that declines the declaration.
    ///
    /// Every cell reads BOTH FIELDS BACK rather than only `admitted()`. `admitted()` folds them
    /// with a symmetric `&&`, so it answers the same for a pair and its mirror image; the two
    /// asymmetric cells (`row_declines`, `nothing_to_find`) are what pin which signal the shell's
    /// construction path put into which field.
    #[test]
    fn switch_route_carries_the_rows_admission() {
        use xai_grok_sampling_types::{ApiBackend, SearchAdmission};
        let row = || row_config("claude-opus-5", ApiBackend::Messages);
        let declared = one_declared_tool();
        let admitted =
            target_route_from_row(&row(), /* row_supports_search_tool */ true, &declared);
        assert!(
            admitted.admission().admitted(),
            "flag + non-empty declared surface ⇒ the route is admitted"
        );
        assert_eq!(
            admitted.admission(),
            SearchAdmission {
                supports_search_tool: true,
                has_searchable_tools: true,
            },
            "both signals name the row fact they carry"
        );

        let row_declines =
            target_route_from_row(&row(), /* row_supports_search_tool */ false, &declared);
        assert!(
            !row_declines.admission().admitted(),
            "the row's supports_search_tool=false must close the gate on its own"
        );
        assert_eq!(
            row_declines.admission(),
            SearchAdmission {
                supports_search_tool: false,
                has_searchable_tools: true,
            },
            "the row's flag must land in `supports_search_tool`, the surface in the other field — \
             a swapped pair closes this row for the wrong reason and opens an empty one"
        );

        let nothing_declared: Vec<xai_grok_tools::types::definition::ToolDefinition> = vec![];
        let nothing_to_find = target_route_from_row(
            &row(),
            /* row_supports_search_tool */ true,
            &nothing_declared,
        );
        assert!(
            !nothing_to_find.admission().admitted(),
            "an empty declared surface must close the gate on its own"
        );
        assert_eq!(
            nothing_to_find.admission(),
            SearchAdmission {
                supports_search_tool: true,
                has_searchable_tools: false,
            },
            "the other asymmetric cell: the row's flag is unchanged by an empty surface"
        );
    }

    /// The switch handler, driven for real: the config `handle_set_session_model` installs carries
    /// the flag it read off the target row (`model_switch.rs:71-73`, written into the config at
    /// :101), so that one message moves the row and its admission together — no second publication
    /// and no ordering rule to get wrong.
    ///
    /// Stage 1 re-asserts the id the actor already holds (the resume / named-row boot shape, which
    /// the projection gate skips); stage 2 switches to a row the operator left off; stage 3 makes
    /// the same switch to another flagged row WITH a turn in flight, the case a publication racing
    /// the turn would get wrong — admission needs no such gate because the flag arrives inside the
    /// config rather than alongside it, so nothing can be published out of order with the row.
    #[tokio::test(flavor = "current_thread")]
    async fn handle_set_session_model_moves_the_row_and_its_admission_together() {
        const ADMITTING: &str = "flagged-row-a";
        const ALSO_FLAGGED: &str = "flagged-row-b";
        const DECLINING: &str = "unflagged-row";
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (manager, _tmp) = manager_with_entries();
                manager.insert_test_entry(
                    ADMITTING,
                    entry_with_search_flag(ADMITTING, /* supports_search_tool */ true),
                );
                manager.insert_test_entry(
                    ALSO_FLAGGED,
                    entry_with_search_flag(ALSO_FLAGGED, /* supports_search_tool */ true),
                );
                manager.insert_test_entry(
                    DECLINING,
                    entry_with_search_flag(DECLINING, /* supports_search_tool */ false),
                );
                let actor = actor_on_row(ADMITTING, manager).await;

                // Stage 1: the boot shape — same id, no turn, no projection.
                actor
                    .handle_set_session_model(test_model_switch(row_config(
                        ADMITTING,
                        xai_grok_sampling_types::ApiBackend::Responses,
                    )))
                    .await
                    .expect("re-asserting the session's row must succeed");
                let request = turn_request(&actor).await;
                assert_eq!(
                    request.search_admission,
                    Some(xai_grok_sampling_types::SearchAdmission {
                        supports_search_tool: true,
                        has_searchable_tools: true,
                    }),
                    "the config the shell installs carries the flag it read off the catalog row, \
                     and that alone admits the next request"
                );

                // Stage 2: the operator flag is off on this row, so the config carries `false`.
                actor
                    .handle_set_session_model(test_model_switch(row_config(
                        DECLINING,
                        xai_grok_sampling_types::ApiBackend::Responses,
                    )))
                    .await
                    .expect("switching to the declining row must succeed");
                let request = turn_request(&actor).await;
                assert_eq!(
                    request.search_admission.map(|a| a.supports_search_tool),
                    Some(false),
                    "a row the operator left off must publish its own `false`, not stay on the \
                     previous row's flag: {:?}",
                    request.search_admission
                );
                assert!(
                    !request.search_admission.is_some_and(|a| a.admitted()),
                    "and the next request must ride the un-admitted route"
                );

                // The old declaration stays active through the turn boundary.
                {
                    let mut state = actor.state.lock().await;
                    state.running_task = Some(super::super::support::running_task_stub("running"));
                }
                actor
                    .handle_set_session_model(test_model_switch(row_config(
                        ALSO_FLAGGED,
                        xai_grok_sampling_types::ApiBackend::Responses,
                    )))
                    .await
                    .expect("switch stages during a turn");
                let before = turn_request(&actor).await;
                assert!(!before.search_admission.unwrap().supports_search_tool);
                actor
                    .state
                    .lock()
                    .await
                    .running_task
                    .take()
                    .unwrap()
                    .abort();
                actor.publish_ready_switch().await.unwrap().unwrap();
                let request = turn_request(&actor).await;
                assert_eq!(
                    request.search_admission,
                    Some(xai_grok_sampling_types::SearchAdmission {
                        supports_search_tool: true,
                        has_searchable_tools: true,
                    }),
                    "a mid-turn switch must not leave the session on a stale or missing flag: \
                     the row it moved to is flagged: {:?}",
                    request.search_admission
                );
            })
            .await;
    }

    /// The second writer that moves `sampling_config.model`: `/effort` on a row that spells the
    /// effort into the id. Because the config carries the row's flag, a writer that rewrites
    /// `model` must re-read the flag with it — and the routed id resolves back through
    /// `resolve_catalog_key` to the same catalog entry, so the answer is the same one the
    /// session booted with. Delete the re-read in `handle_set_reasoning_effort` and the config
    /// keeps the value the session booted with; this fixture's two ids resolve to that same
    /// entry, so NO assertion here catches that deletion (coverage owed). Elsewhere — a row
    /// whose flag differs between those two ids, or after a preceding invalidation — one
    /// /effort change would take the declaration off an admitting row for the rest of the
    /// session.
    #[tokio::test(flavor = "current_thread")]
    async fn an_effort_reroute_keeps_the_rows_flag() {
        const ROW: &str = "flagged-row";
        const ROUTED: &str = "flagged-row-max";
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (manager, _tmp) = manager_with_entries();
                let mut entry = entry_with_menu(
                    ROW,
                    /* supports */ true,
                    &[
                        (ReasoningEffort::Ultra, false),
                        (ReasoningEffort::Low, true),
                    ],
                );
                entry.info.supports_search_tool = true;
                entry.info.variants = vec![crate::agent::config::ModelVariant {
                    effort: ReasoningEffort::Ultra,
                    model_id: ROUTED.to_owned(),
                }];
                manager.insert_test_entry(ROW, entry);
                let actor = actor_on_row(ROW, manager).await;
                assert!(
                    turn_request(&actor)
                        .await
                        .search_admission
                        .is_some_and(|a| a.admitted()),
                    "stage 1: the row admits before the effort change, off its own config"
                );

                let routed = actor
                    .handle_set_reasoning_effort(ReasoningEffort::Ultra)
                    .await
                    .expect("the menu offers ultra");
                assert_eq!(
                    routed.0.as_ref(),
                    ROUTED,
                    "anti-vacuity: this row must actually re-route to a different id, or the test \
                     pins nothing"
                );
                let request = turn_request(&actor).await;
                assert_eq!(
                    request.search_admission,
                    Some(xai_grok_sampling_types::SearchAdmission {
                        supports_search_tool: true,
                        has_searchable_tools: true,
                    }),
                    "a re-route within the same catalog row must keep the declaration: the flag \
                     describes the row, and the routed id resolves back to it"
                );
            })
            .await;
    }
    #[tokio::test(flavor = "current_thread")]
    async fn model_switch_publishes_complete_pair() {
        tokio::task::LocalSet::new().run_until(async {
            let (manager, _tmp) = manager_with_entries();
            manager.insert_test_entry("pair-row-a", entry_with_search_flag("pair-row-a", false));
            manager.insert_test_entry("pair-row-b", entry_with_search_flag("pair-row-b", false));
            let actor = actor_on_row("pair-row-a", manager).await;
            let mut a = row_config("pair-row-a", xai_grok_sampling_types::ApiBackend::Responses);
            a.base_url = "https://a.example/v1".into(); a.api_key = Some("switch-a-key".into());
            actor.handle_set_session_model(test_model_switch(a)).await.unwrap();
            let mut b = row_config("pair-row-b", xai_grok_sampling_types::ApiBackend::Messages);
            b.base_url = "https://b.example/v1".into(); b.api_key = Some("switch-b-key".into());
            let (tx, rx) = tokio::sync::oneshot::channel();
            MODEL_PAIR_PROBE.with(|probe| *probe.borrow_mut() = Some(tx));
            actor.handle_set_session_model(test_model_switch(b.clone())).await.unwrap();
            let captured = rx.await.unwrap();
            assert_eq!((captured.config.model, captured.config.base_url, captured.config.api_backend, captured.credentials.api_key), (b.model.clone(), b.base_url.clone(), b.api_backend.clone(), b.api_key.clone()), "switch must publish complete target config and credentials before the legacy seam");
            let final_pair = actor.chat_state_handle.capture_transport_binding().await.unwrap();
            assert_eq!(final_pair.config.model, b.model);
            assert_eq!(final_pair.credentials.api_key, b.api_key);
        }).await;
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn effort_route_change_publishes_resolved_pair() {
        if isolated_item1a_config_test(
            "session::acp_session::model_switch::tests::effort_route_change_publishes_resolved_pair",
        ) {
            return;
        }
        tokio::task::LocalSet::new().run_until(async {
            use xai_grok_test_support::EnvGuard;
            let dir=tempfile::tempdir().unwrap();let _home=EnvGuard::set("GROK_HOME",dir.path().to_str().unwrap());let _key=EnvGuard::unset("XAI_API_KEY");let _apex=EnvGuard::unset("APEX_LLM_API_KEY");
            std::fs::write(dir.path().join("config.toml"),"[model.effort-a]\nbase_url = \"https://effort-a.example/v1\"\napi_key = \"effort-a-key\"\napi_backend = \"responses\"\n[model.effort-b]\nbase_url = \"https://effort-b.example/v1\"\napi_key = \"effort-b-key\"\napi_backend = \"messages\"\n").unwrap();
            let (manager,_tmp)=manager_with_entries();
            let mut entry=entry_with_menu("effort-a",true,&[(ReasoningEffort::Ultra,false),(ReasoningEffort::Low,true)]);
            entry.info.variants=vec![crate::agent::config::ModelVariant { effort:ReasoningEffort::Ultra,model_id:"effort-b".into() }];manager.insert_test_entry("effort-a",entry);manager.insert_test_entry("effort-b",entry_with_menu("effort-b",true,&[(ReasoningEffort::Ultra,true)]));
            let actor=actor_on_row("effort-a",manager).await;let mut a=actor.chat_state_handle.capture_transport_binding().await.unwrap();a.config.base_url="https://effort-a.example/v1".into();a.credentials.api_key=Some("effort-a-key".into());actor.chat_state_handle.install_transport_binding(a).await.unwrap();
            actor.handle_set_reasoning_effort(ReasoningEffort::Ultra).await.unwrap();
            let result=actor.chat_state_handle.capture_transport_binding().await.unwrap();
            assert_eq!((result.config.model,result.config.base_url,result.config.api_backend,result.credentials.api_key),("effort-b".to_string(),"https://effort-b.example/v1".to_string(),xai_grok_sampling_types::ApiBackend::Messages,Some("effort-b-key".to_string())),"routed effort must publish resolved target row URL/backend/key together");
        }).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn same_route_effort_patch_preserves_pair() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (manager, _tmp) = manager_with_entries();
                manager.insert_test_entry(
                    "effort-same",
                    entry_with_menu("effort-same", true, &[(ReasoningEffort::High, true)]),
                );
                let actor = actor_on_row("effort-same", manager).await;
                let a = actor
                    .chat_state_handle
                    .capture_transport_binding()
                    .await
                    .unwrap();
                let mut updated = a.clone();
                updated.config.temperature = Some(0.73);
                updated.credentials.api_key = Some("same-route-key".into());
                actor
                    .chat_state_handle
                    .install_transport_binding(updated.clone())
                    .await
                    .unwrap();
                let mut concurrent = updated.clone();
                concurrent.config.temperature = Some(0.91);
                concurrent
                    .config
                    .extra_headers
                    .insert("same-route-new".into(), "keep".into());
                EFFORT_PAIR_PROBE.with(|probe| *probe.borrow_mut() = Some(concurrent.clone()));
                actor
                    .handle_set_reasoning_effort(ReasoningEffort::High)
                    .await
                    .unwrap();
                let after = actor
                    .chat_state_handle
                    .capture_transport_binding()
                    .await
                    .unwrap();
                assert_eq!(after.config.reasoning_effort, Some(ReasoningEffort::High));
                assert_eq!(
                    after.config.temperature,
                    Some(0.91),
                    "same-route effort patch must preserve newer unrelated config fields"
                );
                assert_eq!(after.config.extra_headers, concurrent.config.extra_headers);
                assert_eq!(after.credentials, concurrent.credentials);
            })
            .await;
    }
    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn routed_effort_refuses_newer_source_row() {
        if isolated_item1a_config_test(
            "session::acp_session::model_switch::tests::routed_effort_refuses_newer_source_row",
        ) {
            return;
        }
        tokio::task::LocalSet::new().run_until(async {
            use xai_grok_test_support::EnvGuard;
            let dir=tempfile::tempdir().unwrap();let _home=EnvGuard::set("GROK_HOME",dir.path().to_str().unwrap());let _key=EnvGuard::unset("XAI_API_KEY");let _apex=EnvGuard::unset("APEX_LLM_API_KEY");
            std::fs::write(dir.path().join("config.toml"),"[model.effort-a]\nbase_url = \"https://effort-a.example/v1\"\napi_key = \"effort-a-key\"\napi_backend = \"responses\"\n[model.effort-b]\nbase_url = \"https://effort-b.example/v1\"\napi_key = \"effort-b-key\"\napi_backend = \"messages\"\n").unwrap();
            let (manager,_tmp)=manager_with_entries();
            let mut entry=entry_with_menu("effort-a",true,&[(ReasoningEffort::Ultra,false),(ReasoningEffort::Low,true)]);
            entry.info.variants=vec![crate::agent::config::ModelVariant { effort:ReasoningEffort::Ultra,model_id:"effort-b".into() }];manager.insert_test_entry("effort-a",entry);manager.insert_test_entry("effort-b",entry_with_menu("effort-b",true,&[(ReasoningEffort::Ultra,true)]));
            let actor=actor_on_row("effort-a",manager).await;let mut a=actor.chat_state_handle.capture_transport_binding().await.unwrap();a.config.base_url="https://effort-a.example/v1".into();a.credentials.api_key=Some("effort-a-key".into());actor.chat_state_handle.install_transport_binding(a).await.unwrap();
            let mut newer=actor.chat_state_handle.capture_transport_binding().await.unwrap();
            newer.config.model="newer-row".into();newer.config.base_url="https://newer.example/v1".into();newer.config.api_backend=xai_grok_sampling_types::ApiBackend::ChatCompletions;newer.credentials.api_key=Some("newer-key".into());
            EFFORT_PAIR_PROBE.with(|probe| *probe.borrow_mut()=Some(newer.clone()));
            assert!(actor.handle_set_reasoning_effort(ReasoningEffort::Ultra).await.is_err());
            let result=actor.chat_state_handle.capture_transport_binding().await.unwrap();
            assert_eq!(result.config.model,newer.config.model,"routed effort refusal must not overwrite a newer source row");
            assert_eq!(result.config.base_url,newer.config.base_url);assert_eq!(result.config.api_backend,newer.config.api_backend);assert_eq!(result.credentials,newer.credentials);
        }).await;
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn equal_resolved_effort_route_preserves_unrelated_fields() {
        if isolated_item1a_config_test(
            "session::acp_session::model_switch::tests::equal_resolved_effort_route_preserves_unrelated_fields",
        ) {
            return;
        }
        tokio::task::LocalSet::new().run_until(async {
            use xai_grok_test_support::EnvGuard;
            let dir=tempfile::tempdir().unwrap();let _home=EnvGuard::set("GROK_HOME",dir.path().to_str().unwrap());let _key=EnvGuard::unset("XAI_API_KEY");let _apex=EnvGuard::unset("APEX_LLM_API_KEY");
            std::fs::write(dir.path().join("config.toml"),"[model.effort-a]\nbase_url = \"https://effort-a.example/v1\"\napi_key = \"effort-a-key\"\napi_backend = \"responses\"\n[model.effort-b]\nbase_url = \"https://effort-a.example/v1\"\napi_key = \"effort-a-key\"\napi_backend = \"responses\"\n").unwrap();
            let (manager,_tmp)=manager_with_entries();
            let mut entry=entry_with_menu("effort-a",true,&[(ReasoningEffort::Ultra,false),(ReasoningEffort::Low,true)]);
            entry.info.variants=vec![crate::agent::config::ModelVariant { effort:ReasoningEffort::Ultra,model_id:"effort-b".into() }];manager.insert_test_entry("effort-a",entry);manager.insert_test_entry("effort-b",entry_with_menu("effort-b",true,&[(ReasoningEffort::Ultra,true)]));
            let actor=actor_on_row("effort-a",manager).await;let mut a=actor.chat_state_handle.capture_transport_binding().await.unwrap();a.config.base_url="https://effort-a.example/v1".into();a.credentials.api_key=Some("effort-a-key".into());actor.chat_state_handle.install_transport_binding(a).await.unwrap();
            let mut newer=actor.chat_state_handle.capture_transport_binding().await.unwrap();
            newer.config.api_backend=xai_grok_sampling_types::ApiBackend::Responses;
            newer.credentials.auth_type=xai_chat_state::AuthType::ApiKey;
            actor.chat_state_handle.install_transport_binding(newer.clone()).await.unwrap();
            newer.config.temperature=Some(0.92);newer.config.extra_headers.insert("equal-route-update".into(),"preserve".into());
            EFFORT_PAIR_PROBE.with(|probe| *probe.borrow_mut()=Some(newer.clone()));
            actor.handle_set_reasoning_effort(ReasoningEffort::Ultra).await.unwrap();
            let result=actor.chat_state_handle.capture_transport_binding().await.unwrap();
            assert_eq!(result.config.model,"effort-b");
            assert_eq!(result.config.temperature,newer.config.temperature,"equal resolved route must preserve concurrent unrelated fields");
            assert_eq!(result.config.extra_headers,newer.config.extra_headers);
            assert_eq!(result.credentials.api_key,newer.credentials.api_key);
            assert_eq!(result.credentials.auth_type,newer.credentials.auth_type);

        }).await;
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial]
    async fn invalid_effective_effort_config_refuses_newer_row() {
        if isolated_item1a_config_test(
            "session::acp_session::model_switch::tests::invalid_effective_effort_config_refuses_newer_row",
        ) {
            return;
        }
        tokio::task::LocalSet::new().run_until(async {
            use xai_grok_test_support::EnvGuard;
            let dir=tempfile::tempdir().unwrap();let _home=EnvGuard::set("GROK_HOME",dir.path().to_str().unwrap());let _key=EnvGuard::unset("XAI_API_KEY");let _apex=EnvGuard::unset("APEX_LLM_API_KEY");
            std::fs::write(dir.path().join("config.toml"),"[model.effort-a]\nbase_url = \"https://effort-a.example/v1\"\napi_key = \"effort-a-key\"\napi_backend = \"responses\"\n[model.effort-b]\nbase_url = \"https://effort-b.example/v1\"\napi_key = \"effort-b-key\"\napi_backend = \"messages\"\n").unwrap();
            let (manager,_tmp)=manager_with_entries();
            let mut entry=entry_with_menu("effort-a",true,&[(ReasoningEffort::Ultra,false),(ReasoningEffort::Low,true)]);
            entry.info.variants=vec![crate::agent::config::ModelVariant { effort:ReasoningEffort::Ultra,model_id:"effort-b".into() }];manager.insert_test_entry("effort-a",entry);manager.insert_test_entry("effort-b",entry_with_menu("effort-b",true,&[(ReasoningEffort::Ultra,true)]));
            let actor=actor_on_row("effort-a",manager).await;let mut a=actor.chat_state_handle.capture_transport_binding().await.unwrap();a.config.base_url="https://effort-a.example/v1".into();a.credentials.api_key=Some("effort-a-key".into());actor.chat_state_handle.install_transport_binding(a).await.unwrap();
            std::fs::write(dir.path().join("config.toml"),"[broken").unwrap();
            let mut newer=actor.chat_state_handle.capture_transport_binding().await.unwrap();newer.config.model="error-newer".into();newer.credentials.api_key=Some("error-newer-key".into());
            EFFORT_PAIR_PROBE.with(|probe| *probe.borrow_mut()=Some(newer.clone()));
            assert!(actor.handle_set_reasoning_effort(ReasoningEffort::Ultra).await.is_err(),"invalid effective config must not be treated as an absent routed row");
            let result=actor.chat_state_handle.capture_transport_binding().await.unwrap();
            assert_eq!(serde_json::to_value(&result.config).unwrap(),serde_json::to_value(&newer.config).unwrap());assert_eq!(result.credentials,newer.credentials);

        }).await;
    }
    // Effective config reads a process-cached home; re-exec isolates it from sibling tests.
    fn isolated_item1a_config_test(name: &str) -> bool {
        const CHILD: &str = "GROK_TEST_ITEM1A_CONFIG_CHILD";
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return false;
        }
        let home = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .env(CHILD, name)
            .env("GROK_HOME", home.path())
            .env_remove("GROK_CONFIG")
            .env_remove("GROK_CONFIG_PATH")
            .env_remove("GROK_CAMPAIGNS_OVERRIDE")
            .env_remove("GROK_CAMPAIGNS")
            .env_remove("XAI_API_KEY")
            .env_remove("APEX_LLM_API_KEY")
            .args(["--exact", name, "--nocapture"])
            .stdin(std::process::Stdio::null());
        xai_tty_utils::detach_std_command(&mut command);
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "isolated item-1a test failed: {stdout} {stderr}"
        );
        assert!(
            stdout.contains(&format!("test {name} ... ok")),
            "isolated item-1a exact test was not selected: {stdout} {stderr}"
        );
        true
    }
}
