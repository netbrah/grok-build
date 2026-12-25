//! Applies a model switch to a session, the ungated path.
//! `set_session_model` enforces the `allowed_models` gate before delegating here.
//! Internal callers (`new_session`, `load_session`) call `apply` directly.
use crate::agent::config;
use crate::agent::mvp_agent::{
    MvpAgent, agent_name_after_model_switch, editable_harness_pair, harnesses_are_compatible,
    resolve_required_agent_type,
};
use crate::sampling::EffortTarget;
pub(crate) use crate::session::SwitchContextWindow;
use crate::session::{PublishedModelSwitch, SessionCommand, SessionHandle, SessionModelSwitch};
use agent_client_protocol::{self as acp};
use std::num::NonZeroU64;
use tokio::sync::oneshot;
use xai_grok_sampling_types::ReasoningEffort;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigNotice {
    Send,
    Skip,
}
/// How a model switch resolves the session's reasoning effort.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwitchEffort {
    /// Keep the session's current effort, revalidated for the new model (a plain user switch).
    Preserve,
    /// Use this effort; `None` falls back to the new model's default (session setup and restore).
    Set(Option<ReasoningEffort>),
}
/// Apply a model switch to a session (no gate; `set_session_model` gates first).
pub(crate) async fn apply(
    agent: &MvpAgent,
    args: acp::SetSessionModelRequest,
    effort: SwitchEffort,
    context_window: SwitchContextWindow,
    config_notice: ConfigNotice,
) -> Result<acp::SetSessionModelResponse, acp::Error> {
    tracing::info!("Received set session model request {args:?}");
    tracing::debug!("session_session_model::mvp_agent: {:?}", &args);
    let acp::SetSessionModelRequest {
        session_id,
        model_id,
        ..
    } = args;
    let handle = agent
        .session_handle_waiting_for_load(&session_id)
        .await
        .ok_or_else(|| acp::Error::invalid_params().data("unknown session id"))?;
    let _config_guard = agent.config_mutation_lock(&session_id).lock_owned().await;
    let handle = agent.resident_handle(&session_id).unwrap_or(handle);
    // Reserve in command order, before any asynchronous resolution. The actor
    // remains available for a newer request, turn completion, or cancellation.
    let (active_agent, agent_rx) = oneshot::channel();
    let (prepared, switch) = oneshot::channel();
    let (tx, rx) = oneshot::channel();
    handle
        .cmd_tx
        .send(SessionCommand::SetSessionModel {
            switch,
            active_agent,
            responds_to: tx,
        })
        .map_err(|_| acp::Error::internal_error().data("session unavailable"))?;
    drop(_config_guard);
    let model = agent.resolve_model_id(&model_id)?;
    let use_concise = model.info().use_concise;
    let session_default = handle
        .session_default_agent_profile
        .as_deref()
        .unwrap_or(&handle.agent_name);
    let required_agent_type =
        resolve_required_agent_type(Some(model.info().agent_type.as_str()), session_default);
    let active_agent_type = agent_rx.await.ok().flatten();
    let source = handle.chat_state_handle.get_sampling_config().await;
    let previous_model_id = source
        .as_ref()
        .map(|cfg| cfg.model.as_str())
        .unwrap_or(handle.model_id.0.as_ref());
    let active = active_agent_type.as_deref().unwrap_or(&handle.agent_name);
    let select_edit_profile = editable_harness_pair(active, &required_agent_type);
    let mut pending_rebuild_definition: Option<xai_grok_agent::AgentDefinition> = None;
    {
        let required = &required_agent_type;
        let turn_count = handle
            .signals_handle
            .snapshot()
            .await
            .map(|s| s.turn_count)
            .unwrap_or(0);
        let is_mismatch = !harnesses_are_compatible(active, required);
        tracing::info!(
            session_id = %session_id.0,
            model_id = %model_id.0,
            ?required_agent_type,
            ?active_agent_type,
            turn_count,
            is_mismatch,
            "set_session_model: agent type compatibility check"
        );
        // An initial rebuild must not promote a read-only or custom role
        // into an editable profile before its first turn.
        if is_mismatch && (turn_count > 0 || required == "codex" || active == "codex") {
            tracing::warn!(
                session_id = %session_id.0,
                model_id = %model_id.0,
                active_agent = ?active_agent_type,
                required_agent = %required,
                turn_count,
                "set_session_model: agent type mismatch rejected"
            );
            xai_grok_telemetry::session_ctx::log_event(xai_grok_telemetry::events::ModelSwitched {
                session_id: session_id.0.to_string(),
                previous_model_id: previous_model_id.to_string(),
                new_model_id: model_id.0.to_string(),
                success: false,
                error_code: Some(config::MODEL_SWITCH_INCOMPATIBLE_AGENT.to_string()),
                required_agent_type: Some(required.clone()),
                current_agent_type: active_agent_type.clone(),
            });
            let err_payload = config::ModelSwitchIncompatibleAgentError {
                code: config::MODEL_SWITCH_INCOMPATIBLE_AGENT.to_string(),
                active_agent_type: active_agent_type.unwrap_or_else(|| "unknown".to_owned()),
                required_agent_type: required.clone(),
                model_id: model_id.0.to_string(),
                suggestion: "start_new_session".to_string(),
            };
            return Err(err_payload.into_acp_error());
        }
        if is_mismatch && turn_count == 0 {
            let cwd = handle.tool_context.cwd.as_path();
            let resolved = xai_grok_agent::discovery::by_name_in_cwd_with_plugins(
                required,
                cwd,
                agent.plugin_registry_handle.snapshot().as_deref(),
            );
            match resolved {
                Some(def) => {
                    tracing::info!(
                        session_id = %session_id.0,
                        model_id = %model_id.0,
                        required_agent_type = %required,
                        agent_def_name = %def.name,
                        "set_session_model: zero-turn harness switch — queued agent rebuild"
                    );
                    pending_rebuild_definition = Some(def);
                }
                None => {
                    return Err(acp::Error::invalid_params()
                        .data("model switch requires an unavailable agent definition"));
                }
            }
        }
    }
    let effective_effort = match effort {
        SwitchEffort::Set(explicit) => explicit,
        SwitchEffort::Preserve => source.as_ref().and_then(|cfg| cfg.reasoning_effort),
    };
    let mut model_sampling =
        agent.prepare_sampling_config_for_model(&model, handle.origin_client.clone())?;
    agent.models_manager.apply_supported_effort(
        &mut model_sampling,
        effective_effort,
        &session_id,
        EffortTarget::ModelSwitch,
    );
    model_sampling.session_betas = handle.replay_scopes.clone();
    let file_edit_profile = select_edit_profile.then(|| {
        xai_grok_sampling_types::FileEditToolProfile::for_model(
            &required_agent_type,
            model_sampling.effective_patch_mode(),
        )
    });
    let applied_effort = model_sampling.reasoning_effort;
    let supported_context_windows = std::iter::once(model.info().context_window)
        .chain(model.info().context_windows.iter().copied())
        .collect();
    let (new_threshold, system_prompt_label) = {
        let cfg = agent.cfg.borrow();
        (
            crate::util::config::resolve_auto_compact_threshold_percent(
                &cfg,
                model_sampling.model.as_str(),
                Some(model.info()),
            ),
            crate::util::config::resolve_system_prompt_label(
                &cfg,
                model_id.0.as_ref(),
                Some(model.info()),
            ),
        )
    };
    let gate_closed = !handle
        .gateway_enabled
        .load(std::sync::atomic::Ordering::Relaxed);
    let apply_prompt_override = !gate_closed;
    if gate_closed {
        tracing::info!(
            session_id = %session_id.0,
            model_id = %model_id.0,
            "set_session_model: gateway gate closed, prompt override suppressed"
        );
        pending_rebuild_definition = None;
    }
    let did_rebuild = pending_rebuild_definition.is_some();
    let switch = SessionModelSwitch {
        sampling_config: model_sampling,
        use_concise,
        file_edit_profile,
        apply_prompt_override,
        skip_prompt_rewrite: did_rebuild,
        auto_compact_threshold_percent: new_threshold,
        system_prompt_label,
        context_window_selection: context_window,
        supported_context_windows,
    };
    prepared
        .send((switch, pending_rebuild_definition))
        .map_err(|_| acp::Error::invalid_params().data("model switch superseded or cancelled"))?;
    // The actor acknowledges only the winning publication at the turn boundary.
    let PublishedModelSwitch {
        model_id,
        generation,
        agent_name,
    } = rx
        .await
        .map_err(|_| acp::Error::internal_error().data("failed to set session model"))??;
    agent
        .with_resident_mut(&session_id, |resident| -> Result<(), acp::Error> {
            accept_publication(resident, &handle, generation)?;
            let handle = resident;
            handle.model_id = model_id.clone();
            handle.reasoning_effort = applied_effort;
            handle.agent_name =
                agent_name_after_model_switch(did_rebuild, &required_agent_type, &agent_name);
            Ok(())
        })
        .ok_or_else(|| acp::Error::invalid_params().data("session unloaded"))??;
    notify_model_changed(
        agent,
        &session_id,
        model_id.0.as_ref(),
        applied_effort.map(|eff| eff.to_string()),
        crate::session::handle::load_context_window_selection(&handle.context_window_selection)
            .map(NonZeroU64::get),
    );
    xai_grok_telemetry::session_ctx::log_event(xai_grok_telemetry::events::ModelSwitched {
        session_id: session_id.0.to_string(),
        previous_model_id: previous_model_id.to_string(),
        new_model_id: model_id.0.to_string(),
        success: true,
        error_code: None,
        required_agent_type: Some(required_agent_type.clone()),
        current_agent_type: None,
    });
    if agent.cfg.borrow().mode != config::AgentMode::Leader {
        agent.models_manager.set_current_model_id(model_id.clone());
        agent
            .models_manager
            .set_current_reasoning_effort(applied_effort);
    }
    agent.sync_process_static_api_key(Some(model_id.0.as_ref()));
    if config_notice == ConfigNotice::Send {
        notify_config_options(agent, &session_id, &handle, generation).await;
    }
    Ok(acp::SetSessionModelResponse::new().meta(
        serde_json::json!({
            "model": model_id,
        })
        .as_object()
        .cloned(),
    ))
}
/// Apply a reasoning-effort change to a session's current model, without a model switch (see [`SessionCommand::SetReasoningEffort`]).
/// `value_id` is the selector the client picked; it is resolved under the config lock so the level is validated against the model the effort will actually run on, and the command goes to that model's live actor even if a switch or reload landed while this request was blocked.
pub(crate) async fn apply_reasoning_effort(
    agent: &MvpAgent,
    session_id: acp::SessionId,
    value_id: &str,
    config_notice: ConfigNotice,
) -> Result<acp::SetSessionModelResponse, acp::Error> {
    let handle = agent
        .session_handle_waiting_for_load(&session_id)
        .await
        .ok_or_else(|| acp::Error::invalid_params().data("unknown session id"))?;
    let _config_guard = agent.config_mutation_lock(&session_id).lock_owned().await;
    let handle = agent.resident_handle(&session_id).unwrap_or(handle);
    let model_id = handle
        .chat_state_handle
        .get_sampling_config()
        .await
        .map(|cfg| acp::ModelId::new(cfg.model))
        .ok_or_else(|| acp::Error::internal_error().data("session unavailable"))?;
    let effort = agent
        .resolve_reasoning_effort_value(&session_id, &model_id, value_id)
        .ok_or_else(|| acp::Error::invalid_params().data("unknown reasoning_effort value"))?;
    let (tx, rx) = oneshot::channel();
    let _ = handle.cmd_tx.send(SessionCommand::SetReasoningEffort {
        effort,
        expected_model: model_id,
        responds_to: tx,
    });
    drop(_config_guard);
    let PublishedModelSwitch {
        model_id,
        generation,
        agent_name,
    } = rx
        .await
        .map_err(|_| acp::Error::internal_error().data("failed to set reasoning effort"))??;
    agent
        .with_resident_mut(&session_id, |resident| -> Result<(), acp::Error> {
            accept_publication(resident, &handle, generation)?;
            let handle = resident;
            handle.model_id = model_id.clone();
            handle.reasoning_effort = Some(effort);
            handle.agent_name = agent_name;
            Ok(())
        })
        .ok_or_else(|| acp::Error::invalid_params().data("session unloaded"))??;
    notify_model_changed(
        agent,
        &session_id,
        model_id.0.as_ref(),
        Some(effort.to_string()),
        crate::session::handle::load_context_window_selection(&handle.context_window_selection)
            .map(NonZeroU64::get),
    );
    if agent.cfg.borrow().mode != config::AgentMode::Leader {
        agent
            .models_manager
            .set_current_reasoning_effort(Some(effort));
        agent.models_manager.set_current_model_id(model_id.clone());
    }
    agent.sync_process_static_api_key(Some(model_id.0.as_ref()));
    if config_notice == ConfigNotice::Send {
        notify_config_options(agent, &session_id, &handle, generation).await;
    }
    Ok(acp::SetSessionModelResponse::new().meta(
        serde_json::json!({ "model" : model_id.0.as_ref() })
            .as_object()
            .cloned(),
    ))
}
fn accept_publication(
    resident: &mut SessionHandle,
    source: &SessionHandle,
    generation: u64,
) -> Result<(), acp::Error> {
    if !resident.cmd_tx.same_channel(&source.cmd_tx) {
        return Err(acp::Error::invalid_params().data("session reloaded"));
    }
    if generation <= resident.last_applied_switch_gen {
        return Err(acp::Error::invalid_params().data("model switch superseded"));
    }
    resident.last_applied_switch_gen = generation;
    Ok(())
}

fn notify_model_changed(
    agent: &MvpAgent,
    session_id: &acp::SessionId,
    model_id: &str,
    reasoning_effort: Option<String>,
    context_window_selection: Option<u64>,
) {
    let notification = crate::extensions::notification::SessionNotification {
        session_id: session_id.clone(),
        update: crate::extensions::notification::SessionUpdate::model_changed(
            model_id,
            reasoning_effort,
            context_window_selection,
        ),
        meta: None,
    };
    if let Ok(params) = serde_json::value::to_raw_value(&notification) {
        agent
            .gateway
            .forward_fire_and_forget(acp::ExtNotification::new(
                "x.ai/session_notification",
                params.into(),
            ));
    }
}
async fn notify_config_options(
    agent: &MvpAgent,
    session_id: &acp::SessionId,
    source: &SessionHandle,
    generation: u64,
) {
    let options = agent.acp_config_options_for_session(session_id).await;
    if !agent.resident_handle(session_id).is_some_and(|resident| {
        resident.cmd_tx.same_channel(&source.cmd_tx)
            && resident.last_applied_switch_gen == generation
    }) {
        return;
    }
    agent
        .gateway
        .forward_fire_and_forget(acp::SessionNotification::new(
            session_id.clone(),
            acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(options)),
        ));
}
