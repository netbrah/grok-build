//! Tests for login, logout, account switching, and auth-code dispatchers.

use super::*;
use crate::test_util::CaptureEvents;

#[test]
fn cta_mcps_loaded_needs_auth_opens_modal_and_seeds() {
    use crate::app::agent_view::CtaPhase;
    use crate::views::extensions_modal::{ExtensionsTab, TabDataState};
    use crate::views::mcps_modal::{McpSectionId, McpServerDisplayStatus, section_key};
    let mut app = test_app_with_agent();
    app.team_id = Some("team-uuid".into());
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().plugin_cta.phase = CtaPhase::AwaitingMcps {
        name: "figma".into(),
    };
    let servers = vec![
        cta_mcp_server("grok_com_managed", None, McpServerDisplayStatus::Ready),
        cta_mcp_server("local-srv", None, McpServerDisplayStatus::Ready),
        cta_mcp_server("other-srv", Some("slack"), McpServerDisplayStatus::Ready),
        cta_mcp_server(
            "figma-srv",
            Some("figma"),
            McpServerDisplayStatus::NeedsAuth,
        ),
    ];
    let effects = dispatch(
        Action::TaskComplete(TaskResult::PluginCtaMcpsLoaded {
            agent_id: id,
            plugin_name: "figma".into(),
            result: Ok(servers),
        }),
        &mut app,
    );
    // The CTA is finished; the modal owns the flow from here
    assert_eq!(test_agent(&app, id).plugin_cta.phase, CtaPhase::Hidden);
    // Modal opened to the MCP Servers tab.
    let modal = test_agent(&app, id)
        .extensions_modal
        .as_ref()
        .expect("extensions modal should be open");
    assert_eq!(modal.active_tab, ExtensionsTab::McpServers);
    // Session team id seeded so the Managed subtitle deep link matches Ctrl+O.
    assert_eq!(modal.session_team_id.as_deref(), Some("team-uuid"));
    // MCP tab seeded directly from the read we already have (no flash).
    match &modal.mcps_data {
        TabDataState::Loaded(servers) => assert_eq!(servers.len(), 4),
        other => panic!("expected mcps_data Loaded, got {other:?}"),
    }
    // Managed, Local, and other plugins collapsed; only the target plugin expanded
    let collapsed = &modal.mcps_collapsed_sections;
    assert!(collapsed.contains(&section_key(&McpSectionId::Managed)));
    assert!(collapsed.contains(&section_key(&McpSectionId::Local)));
    assert!(collapsed.contains(&section_key(&McpSectionId::Plugin("slack".into()))));
    assert!(!collapsed.contains(&section_key(&McpSectionId::Plugin("figma".into()))));
    assert!(modal.mcps_section_collapse_initialized);
    // Emits the same full set of tab fetches as a manual open so no tab is stuck Loading, plus the candidate refresh
    assert_eq!(
        effects
            .iter()
            .filter(|e| matches!(e, Effect::FetchHooksList { .. }))
            .count(),
        1
    );
    assert_eq!(
        effects
            .iter()
            .filter(|e| matches!(e, Effect::FetchPluginsList { .. }))
            .count(),
        1
    );
    assert_eq!(
        effects
            .iter()
            .filter(|e| matches!(e, Effect::FetchMarketplaceList { .. }))
            .count(),
        1
    );
    assert_eq!(
        effects
            .iter()
            .filter(|e| matches!(e, Effect::FetchMcpsList { .. }))
            .count(),
        1
    );
    assert_eq!(
        effects
            .iter()
            .filter(|e| matches!(e, Effect::FetchSkillsList { .. }))
            .count(),
        1
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::FetchPluginCtaCatalog { .. }))
    );
}

#[test]
fn cta_mcps_loaded_no_needs_auth_terminal_sets_installed() {
    use crate::app::agent_view::CtaPhase;
    use crate::views::mcps_modal::McpServerDisplayStatus;
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let cta = &mut app.agents.get_mut(&id).unwrap().plugin_cta;
        cta.phase = CtaPhase::AwaitingMcps {
            name: "figma".into(),
        };
        cta.expects_mcp = true;
    }
    // The plugin server is present and Ready (terminal, no auth), so the CTA settles now
    let servers = vec![cta_mcp_server(
        "figma-srv",
        Some("figma"),
        McpServerDisplayStatus::Ready,
    )];
    let effects = dispatch(
        Action::TaskComplete(TaskResult::PluginCtaMcpsLoaded {
            agent_id: id,
            plugin_name: "figma".into(),
            result: Ok(servers),
        }),
        &mut app,
    );
    assert_eq!(
        test_agent(&app, id).plugin_cta.phase,
        CtaPhase::Installed {
            name: "figma".into()
        }
    );
    assert!(test_agent(&app, id).extensions_modal.is_none());
    // No modal repopulation; settling emits the auto-dismiss timer and the candidate refresh, and never re-fetches the MCP list
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::FetchMcpsList { .. }))
    );
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::RetryPluginCtaMcps { .. }))
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::DismissCtaInstalled { .. }))
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::FetchPluginCtaCatalog { .. }))
    );
}

#[test]
fn cta_mcps_loaded_later_needs_auth_opens_handoff() {
    use crate::app::agent_view::CtaPhase;
    use crate::views::mcps_modal::McpServerDisplayStatus;
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let cta = &mut app.agents.get_mut(&id).unwrap().plugin_cta;
        cta.phase = CtaPhase::AwaitingMcps {
            name: "figma".into(),
        };
        cta.expects_mcp = true;
        // Several polls already elapsed before the server reached NeedsAuth.
        cta.mcp_attempt = 5;
    }
    let effects = dispatch(
        Action::TaskComplete(TaskResult::PluginCtaMcpsLoaded {
            agent_id: id,
            plugin_name: "figma".into(),
            result: Ok(vec![cta_mcp_server(
                "figma-srv",
                Some("figma"),
                McpServerDisplayStatus::NeedsAuth,
            )]),
        }),
        &mut app,
    );
    // NeedsAuth is terminal: the modal opens immediately even mid-poll
    assert_eq!(test_agent(&app, id).plugin_cta.phase, CtaPhase::Hidden);
    assert!(test_agent(&app, id).extensions_modal.is_some());
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::RetryPluginCtaMcps { .. }))
    );
}

/// A bash command typed while a turn is running goes straight to the server: an Effect and an optimistic echo, no local queue entry.
#[test]
fn bash_while_running_is_server_authoritative() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;

    let effects = dispatch(Action::SendBashCommand("ls -la".into()), &mut app);
    let Some(effect) = effects.first() else {
        panic!("expected an effect, got {effects:?}");
    };
    let pid = match effect {
        Effect::SendBashCommand {
            command, prompt_id, ..
        } => {
            assert_eq!(command, "ls -la");
            prompt_id.clone()
        }
        other => panic!("expected immediate SendBashCommand, got {other:?}"),
    };
    assert_eq!(test_agent(&app, id).session.queue_len(), 0);
    // Optimistic echo present with kind="bash".
    let q = app
        .shared_prompt_queue("test-session")
        .expect("echo present");
    assert_eq!(q.len(), 1);
    let Some(front) = q.first() else {
        panic!("expected queue echo: {q:?}");
    };
    assert_eq!(front.id, pid);
    assert_eq!(front.kind, "bash");
    assert_eq!(front.text, "ls -la");
}

#[test]
fn auth_complete_triggers_bundle_status_fetch() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Pending,
    };

    let effects = dispatch(
        Action::TaskComplete(TaskResult::AuthComplete {
            request_seq: 1,
            meta: None,
        }),
        &mut app,
    );

    assert!(matches!(app.auth_state, AuthState::Done));
    // The pager only refreshes the on-disk catalog snapshot; the bundle download runs inside the shell after auth
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::FetchBundleStatus))
    );
}

#[test]
fn auth_complete_with_deferred_load_also_fetches_status() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Pending,
    };
    app.deferred_startup.session =
        Some(crate::app::session_startup::DeferredSessionStartup::Load {
            session_id: "test-session".into(),
            session_cwd: None,
            chat_kind: false,
        });

    let effects = dispatch(
        Action::TaskComplete(TaskResult::AuthComplete {
            request_seq: 1,
            meta: None,
        }),
        &mut app,
    );

    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::FetchBundleStatus))
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::LoadSession { .. }))
    );
    assert!(app.deferred_startup.session.is_none());
}

/// `/login` from the welcome screen (startup, logged out) must not stash a return view; the normal login-then-load flow is preserved.
#[test]
fn login_from_welcome_does_not_stash_return_view() {
    let mut app = test_app();
    assert_eq!(app.active_view, ActiveView::Welcome);

    dispatch(Action::Login, &mut app);

    assert_eq!(app.active_view, ActiveView::Welcome);
    assert_eq!(app.auth_return_view, None);
}

/// A build without account logins refuses a login, a logout or an account switch, in the session.
#[test]
fn without_account_logins_login_and_logout_are_refused_in_the_session() {
    let refusal =
        xai_grok_config::Distribution::withholding(&[xai_grok_config::Capability::AccountLogin])
            .refusal(xai_grok_config::Capability::AccountLogin)
            .expect("a build without account logins refuses one");
    for action in [Action::Login, Action::Logout, Action::SwitchAccount] {
        let mut app = test_app_with_agent();
        app.distribution = xai_grok_config::Distribution::withholding(&[
            xai_grok_config::Capability::AccountLogin,
        ]);
        let view = app.active_view;

        let effects = dispatch(action, &mut app);

        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(view, app.active_view, "no login screen");
        assert_eq!(refusal, last_system_text(&app, AgentId(0)));
    }
}

#[test]
fn without_account_logins_the_welcome_login_is_refused() {
    let mut app = test_app();
    app.distribution =
        xai_grok_config::Distribution::withholding(&[xai_grok_config::Capability::AccountLogin]);
    app.auth_state = AuthState::Pending { error: None };

    assert!(dispatch(Action::Login, &mut app).is_empty());
    assert!(matches!(app.auth_state, AuthState::Pending { .. }));
    let refusal =
        xai_grok_config::Distribution::withholding(&[xai_grok_config::Capability::AccountLogin])
            .refusal(xai_grok_config::Capability::AccountLogin);
    assert_eq!(
        refusal,
        app.welcome_toast
            .as_ref()
            .map(|(message, _)| message.as_str())
    );
}

/// Compact-auth recovery: the prompt is held across an auto-compact 401, stashed on PromptResponse, and resubmitted on a mid-session AuthComplete.
#[test]
fn e2e_compact_auth_failure_holds_prompt_and_resubmits_after_login() {
    use crate::app::acp_handler::apply_session_event_for_test;
    use crate::app::agent::{AgentState, InFlightPrompt};
    use crate::scrollback::EntryId;
    use crate::scrollback::block::RenderBlock;
    use xai_grok_shell::extensions::notification::{RetryState, SessionUpdate as XaiSessionUpdate};

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.turn_started_at = Some(std::time::Instant::now());
        agent.session.session_id = Some(acp::SessionId::new("sess-compact-auth-e2e"));
        agent.session.current_prompt_id = Some("prompt-1".into());
        agent.session.in_flight_prompt = Some(InFlightPrompt {
            text: "please continue after login".into(),
            images: Vec::new(),
            scrollback_entry: EntryId::new(1),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });

        apply_session_event_for_test(
            &XaiSessionUpdate::AutoCompactStarted {
                tokens_used: 180_000,
                context_window: 200_000,
                percentage: 90,
                reason: "threshold".into(),
            },
            &mut agent.session,
            &mut agent.scrollback,
        );
        assert!(
            agent.session.in_flight_prompt.is_none(),
            "cancel rewind must still be blocked mid-compact"
        );
        assert_eq!(
            agent
                .session
                .compact_held_prompt
                .as_ref()
                .map(|p| p.text.as_str()),
            Some("please continue after login"),
            "must hold the prompt text for reauth auto-resubmit"
        );

        apply_session_event_for_test(
            &XaiSessionUpdate::AutoCompactFailed {
                error: "authentication problem — re-authenticate using /login and retry.".into(),
            },
            &mut agent.session,
            &mut agent.scrollback,
        );
        assert!(agent.session.compact_held_prompt.is_some());

        apply_session_event_for_test(
            &XaiSessionUpdate::RetryState(RetryState::Failed {
                error_type: "auth".into(),
                message: "Unauthorized (401): compaction failed".into(),
            }),
            &mut agent.session,
            &mut agent.scrollback,
        );
        let has_reauth = (0..agent.scrollback.len()).any(|i| {
            matches!(
                agent.scrollback.entry(i).map(|e| &e.block),
                Some(RenderBlock::SessionEvent(ev))
                    if matches!(ev.event, SessionEvent::ReAuthRequired)
            )
        });
        assert!(has_reauth, "RetryState auth must show ReAuthRequired");
    }

    dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Err("Unauthorized (401)".to_string()),
            http_status: Some(401),
            prompt_id: Some("prompt-1".into()),
        }),
        &mut app,
    );
    assert_eq!(
        test_agent(&app, id)
            .reauth_stashed_prompt
            .as_ref()
            .map(|p| p.text.as_str()),
        Some("please continue after login"),
        "PromptResponse must stash the compact-held prompt for AuthComplete"
    );

    dispatch(Action::Login, &mut app);
    let seq = authenticating_seq(&app);
    let effects = dispatch(
        Action::TaskComplete(TaskResult::AuthComplete {
            request_seq: seq,
            meta: None,
        }),
        &mut app,
    );
    assert!(
        test_agent(&app, id).reauth_stashed_prompt.is_none(),
        "stash consumed on AuthComplete"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::SendPrompt { .. } | Effect::SendPromptBlocks { .. }
        )),
        "AuthComplete must resubmit the prompt so compact runs again with valid auth, got: {effects:?}"
    );
}

/// Without `compact_held_prompt`, clearing `in_flight_prompt` when compact starts leaves nothing for reauth to stash.
#[test]
fn pre_fix_compact_start_without_hold_cannot_stash_for_reauth() {
    use crate::app::agent::AgentState;
    use crate::scrollback::block::RenderBlock;

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.turn_started_at = Some(std::time::Instant::now());
        agent.session.session_id = Some(acp::SessionId::new("sess-pre-fix"));
        agent.session.current_prompt_id = Some("p1".into());
        agent.session.in_flight_prompt = None;
        agent.session.compact_held_prompt = None;
        agent
            .scrollback
            .push_block(RenderBlock::session_event(SessionEvent::ReAuthRequired));
    }
    dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Err("Unauthorized (401)".to_string()),
            http_status: Some(401),
            prompt_id: Some("p1".into()),
        }),
        &mut app,
    );
    assert!(
        test_agent(&app, id).reauth_stashed_prompt.is_none(),
        "without compact_held / in_flight, reauth cannot stash — the pre-fix bug"
    );
}

/// A second auth-failed turn with no rewindable prompt (`in_flight_prompt == None`) must not clobber the stash from an earlier 401.
#[test]
fn second_auth_failure_does_not_clobber_reauth_stash() {
    use crate::scrollback::block::RenderBlock;
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.reauth_stashed_prompt = Some(crate::app::agent::InFlightPrompt {
            text: "first prompt".into(),
            images: Vec::new(),
            scrollback_entry: crate::scrollback::EntryId::new(0),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
        agent
            .scrollback
            .push_block(RenderBlock::session_event(SessionEvent::ReAuthRequired));
        agent.session.state = AgentState::TurnRunning;
        agent.turn_started_at = Some(std::time::Instant::now());
        agent.session.in_flight_prompt = None;
    }

    dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Err("Unauthorized (401)".to_string()),
            http_status: Some(401),
            prompt_id: None,
        }),
        &mut app,
    );

    assert_eq!(
        test_agent(&app, id)
            .reauth_stashed_prompt
            .as_ref()
            .map(|prompt| prompt.text.as_str()),
        Some("first prompt"),
        "a None in_flight_prompt must not wipe an earlier stash"
    );
}

/// Cancelling a mid-session re-auth drops the stashed prompt so it is not silently resubmitted on a later, unrelated login.
#[test]
fn cancel_login_drops_reauth_stashed_prompt() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().reauth_stashed_prompt =
        Some(crate::app::agent::InFlightPrompt {
            text: "stale".into(),
            images: Vec::new(),
            scrollback_entry: crate::scrollback::EntryId::new(0),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });

    dispatch(Action::Login, &mut app);
    dispatch(Action::CancelLogin, &mut app);

    assert!(
        test_agent(&app, id).reauth_stashed_prompt.is_none(),
        "cancelling re-auth must drop the stashed prompt"
    );
}

/// Cancelling a mid-session re-auth strips the stale `ReAuthRequired` prompt from scrollback.
/// A later `PromptResponse` can then no longer re-detect it and re-stash the prompt for silent resubmission.
#[test]
fn cancel_login_strips_reauth_prompt_from_scrollback() {
    use crate::scrollback::block::RenderBlock;
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.reauth_stashed_prompt = Some(crate::app::agent::InFlightPrompt {
            text: "stale".into(),
            images: Vec::new(),
            scrollback_entry: crate::scrollback::EntryId::new(0),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
        agent
            .scrollback
            .push_block(RenderBlock::session_event(SessionEvent::ReAuthRequired));
    }

    dispatch(Action::Login, &mut app);
    dispatch(Action::CancelLogin, &mut app);

    let sb = &test_agent(&app, id).scrollback;
    let has_reauth = (0..sb.len()).any(|i| {
        matches!(
            sb.entry(i).map(|e| &e.block),
            Some(RenderBlock::SessionEvent(ev)) if matches!(ev.event, SessionEvent::ReAuthRequired)
        )
    });
    assert!(
        !has_reauth,
        "cancelling re-auth must strip the stale re-auth prompt from scrollback"
    );
}

/// Empty `auth_methods` (the preferred_method pin is unavailable) must not invent `grok.com` or start an OIDC flow the agent did not advertise.
#[test]
fn login_with_empty_auth_methods_fails_closed() {
    let mut app = test_app_with_agent();
    app.auth_methods.clear();
    app.login_method_id = None;

    let effects = dispatch(Action::Login, &mut app);

    assert!(
        effects.is_empty(),
        "must not start Authenticate without an advertised method"
    );
    assert_eq!(
        app.active_view,
        ActiveView::Agent(AgentId(0)),
        "must stay on the session view"
    );
    assert!(
        matches!(
            &app.auth_state,
            AuthState::Pending { error: Some(msg) }
                if msg.contains("preferred_method=api_key")
        ),
        "must surface pin-unavailable error, got {:?}",
        app.auth_state
    );
    assert!(app.login_method_id.is_none());
}

/// Puts the app in `Authenticating` with a live task's abort handle installed, as the event loop would.
/// Returns the task's JoinHandle and the seq.
/// Callers assert the task actually gets aborted (`unwrap_err().is_cancelled()`), not merely that the handle slot was cleared.
fn install_live_auth_task(
    app: &mut AppView,
    rt: &tokio::runtime::Runtime,
) -> (tokio::task::JoinHandle<()>, u64) {
    dispatch(Action::Login, app);
    let task = rt.spawn(std::future::pending::<()>());
    match &mut app.auth_state {
        AuthState::Authenticating {
            handle,
            request_seq,
            ..
        } => {
            *handle = Some(task.abort_handle());
            (task, *request_seq)
        }
        other => panic!("expected Authenticating after Login, got {other:?}"),
    }
}

fn test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
}

/// A second `/login` while already authenticating must abort the prior auth task and bump the seq.
/// Single-flight: never two device-code requests running at once.
#[test]
fn login_while_authenticating_aborts_prior_task() {
    let rt = test_runtime();
    let mut app = test_app_with_agent();
    let (prior_task, first_seq) = install_live_auth_task(&mut app, &rt);

    let effects = dispatch(Action::Login, &mut app);

    rt.block_on(async {
        assert!(
            prior_task.await.unwrap_err().is_cancelled(),
            "prior auth task must be aborted"
        );
    });
    match &app.auth_state {
        AuthState::Authenticating { request_seq, .. } => {
            assert!(
                *request_seq > first_seq,
                "re-login must bump request_seq for single-flight"
            );
        }
        other => panic!("expected Authenticating after re-Login, got {other:?}"),
    }
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::Authenticate { .. })),
        "re-login must emit a new Authenticate"
    );
}

/// A stale `AuthComplete` (its abort lost the race because the task had already finished) must not complete the new attempt.
/// The request-seq guard is the only protection here.
#[test]
fn stale_auth_complete_after_relogin_is_ignored() {
    let mut app = test_app_with_agent();
    dispatch(Action::Login, &mut app);
    let first_seq = match &app.auth_state {
        AuthState::Authenticating { request_seq, .. } => *request_seq,
        other => panic!("expected Authenticating after Login, got {other:?}"),
    };
    dispatch(Action::Login, &mut app); // re-login bumps to seq2

    dispatch(
        Action::TaskComplete(TaskResult::AuthComplete {
            request_seq: first_seq,
            meta: None,
        }),
        &mut app,
    );

    match &app.auth_state {
        AuthState::Authenticating { request_seq, .. } => {
            assert!(
                *request_seq > first_seq,
                "stale AuthComplete must leave the new attempt authenticating"
            );
        }
        other => panic!("stale AuthComplete must be ignored, got {other:?}"),
    }
}

/// Switch-account while authenticating goes through the same single-flight abort as `/login` (sibling entry point).
#[test]
fn switch_account_while_authenticating_aborts_prior_task() {
    let rt = test_runtime();
    let mut app = test_app_with_agent();
    let (prior_task, first_seq) = install_live_auth_task(&mut app, &rt);

    dispatch(Action::SwitchAccount, &mut app);

    rt.block_on(async {
        assert!(
            prior_task.await.unwrap_err().is_cancelled(),
            "prior auth task must be aborted on switch-account"
        );
    });
    match &app.auth_state {
        AuthState::Authenticating { request_seq, .. } => {
            assert!(*request_seq > first_seq, "switch must bump request_seq");
        }
        other => panic!("expected Authenticating after SwitchAccount, got {other:?}"),
    }
}

/// Cancelling a mid-session login aborts the in-flight auth task (not just restores the view) so a retry cannot race a still-polling prior attempt.
#[test]
fn cancel_login_aborts_prior_task() {
    let rt = test_runtime();
    let mut app = test_app_with_agent();
    // Login from a session view stashes `auth_return_view`, making CancelLogin live.
    let (prior_task, _) = install_live_auth_task(&mut app, &rt);

    dispatch(Action::CancelLogin, &mut app);

    rt.block_on(async {
        assert!(
            prior_task.await.unwrap_err().is_cancelled(),
            "cancel must abort the in-flight auth task"
        );
    });
}

/// Cancelling a mid-session login returns to the session rather than quitting the app, and clears the stashed view and auth state.
#[test]
fn cancel_login_restores_view() {
    let mut app = test_app_with_agent();
    dispatch(Action::Login, &mut app);
    assert_eq!(app.active_view, ActiveView::Welcome);
    let prior_seq = match &app.auth_state {
        AuthState::Authenticating { request_seq, .. } => *request_seq,
        other => panic!("expected Authenticating after Login, got {other:?}"),
    };

    let effects = dispatch(Action::CancelLogin, &mut app);

    assert!(
        matches!(
            effects.as_slice(),
            [Effect::CancelAuth { request_seq }] if *request_seq == prior_seq
        ),
        "cancel must tell the shell to stop the in-flight auth poll for this attempt"
    );
    assert_eq!(app.active_view, ActiveView::Agent(AgentId(0)));
    assert_eq!(app.auth_return_view, None);
    assert!(matches!(app.auth_state, AuthState::Done));
}

/// `CancelLogin` outside a mid-session login is a no-op (must not move off the welcome screen or panic).
#[test]
fn cancel_login_noop_without_stashed_view() {
    let mut app = test_app();
    let effects = dispatch(Action::CancelLogin, &mut app);
    assert!(effects.is_empty());
    assert_eq!(app.active_view, ActiveView::Welcome);
    assert_eq!(app.auth_return_view, None);
}

#[test]
fn auth_complete_extracts_show_resolved_model_from_meta() {
    let mut app = test_app();
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Pending,
    };
    assert!(app.show_resolved_model);

    dispatch(
        Action::TaskComplete(TaskResult::AuthComplete {
            request_seq: 1,
            meta: Some(serde_json::json!({ "show_resolved_model": false })),
        }),
        &mut app,
    );

    assert!(!app.show_resolved_model);
}

#[test]
fn auth_complete_preserves_show_resolved_model_when_absent() {
    let mut app = test_app();
    app.show_resolved_model = false;
    app.auth_state = AuthState::Authenticating {
        request_seq: 1,
        handle: None,
        auth_url: None,
        mode: AuthMode::Pending,
    };

    dispatch(
        Action::TaskComplete(TaskResult::AuthComplete {
            request_seq: 1,
            meta: Some(serde_json::to_value(xai_grok_login::AuthMeta::default()).unwrap()),
        }),
        &mut app,
    );

    assert!(!app.show_resolved_model);
}

/// The auth_trigger attempt the fixtures' sign-in box belongs to.
const TEST_ATTEMPT: u64 = 7;

fn mcp_auth_app(hidden: bool) -> AppView {
    use crate::views::extensions_modal::{ExtensionsModalState, ExtensionsTab};
    let mut app = test_app_with_agent();
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.session_id = Some(acp::SessionId::new("sess-mcp-auth"));
    let mut modal = ExtensionsModalState::new(ExtensionsTab::McpServers);
    modal.open_mcp_auth(
        &xai_grok_shell::extensions::mcp::McpAuthUrlNotification {
            session_id: "sess-mcp-auth".into(),
            server_name: "docs".into(),
            authorize_url: "https://mcp.example.com/authorize?state=s1".into(),
            callback_port: 41234,
            deadline_unix_ms: crate::views::mcp_auth_paste::now_unix_ms() + 600_000,
            attempt_id: None,
        },
        crate::views::mcp_auth_paste::now_unix_ms(),
    );
    modal.mcp_auth.as_mut().unwrap().hidden = hidden;
    agent.mcp_auth_attempts.set("docs", TEST_ATTEMPT);
    agent.extensions_modal = Some(modal);
    app
}

fn mcp_auth_form(app: &AppView) -> Option<&crate::views::mcp_auth_paste::McpAuthPasteState> {
    test_agent(app, AgentId(0)).extensions_modal.as_ref().unwrap().mcp_auth.as_ref()
}

#[test]
fn mcp_auth_submit_action_becomes_an_effect_for_the_session() {
    let mut app = mcp_auth_app(false);
    app.active_view = ActiveView::Agent(AgentId(0));
    let effects = dispatch(
        Action::McpAuthSubmit {
            server_name: "docs".into(),
            redirect_url: crate::views::mcp_auth_paste::PastedRedirectUrl(
                "http://127.0.0.1:41234/callback?code=c&state=s1".into(),
            ),
        },
        &mut app,
    );
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::McpAuthSubmit { agent_id: AgentId(0), session_id, server_name, .. }]
                if session_id.0.as_ref() == "sess-mcp-auth" && server_name == "docs"
        ),
        "{effects:?}"
    );
}

#[test]
fn mcp_auth_bad_paste_keeps_the_form_then_success_names_the_key() {
    use crate::views::mcp_auth_paste::{LoginNotice, McpAuthPastePhase, McpAuthSubmitErrorKind};
    let mut app = mcp_auth_app(false);
    let effects = dispatch(
        Action::TaskComplete(TaskResult::McpAuthSubmitDone {
            agent_id: AgentId(0),
            server_name: "docs".into(),
            attempt: Some(TEST_ATTEMPT),
            result: Err((McpAuthSubmitErrorKind::InvalidRedirect, "the redirect URL is incomplete".into())),
        }),
        &mut app,
    );
    assert!(effects.is_empty());
    let form = mcp_auth_form(&app).expect("form stays open");
    assert_eq!(form.phase, McpAuthPastePhase::Waiting);
    assert_eq!(form.notice, Some(LoginNotice::NotAnAddress));

    dispatch(
        Action::TaskComplete(TaskResult::McpAuthSubmitDone {
            agent_id: AgentId(0),
            server_name: "docs".into(),
            attempt: Some(TEST_ATTEMPT),
            result: Ok(()),
        }),
        &mut app,
    );
    assert_eq!(mcp_auth_form(&app).unwrap().phase, McpAuthPastePhase::Checking);

    let effects = dispatch(
        Action::TaskComplete(TaskResult::McpAuthTriggerDone {
            agent_id: AgentId(0),
            server_name: "docs".into(),
            attempt: TEST_ATTEMPT,
            result: Ok(crate::app::actions::McpAuthTriggerOutcome::Authenticated {
                key: Some("docs:https://mcp.example.com/mcp".into()),
            }),
        }),
        &mut app,
    );
    assert!(effects.iter().any(|e| matches!(e, Effect::FetchMcpsList { .. })));
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    assert!(modal.pending_action.is_none());
    assert!(modal.modal_message.is_none());
    assert_eq!(
        modal.mcp_auth.as_ref().unwrap().phase,
        McpAuthPastePhase::Connected { key: Some("docs:https://mcp.example.com/mcp".into()) }
    );
}

#[test]
fn mcp_auth_trigger_expired_says_press_i_again() {
    use crate::views::mcp_auth_paste::McpAuthPastePhase;
    use crate::views::extensions_modal::ModalMessage;
    let expired = || {
        Action::TaskComplete(TaskResult::McpAuthTriggerDone {
            agent_id: AgentId(0),
            server_name: "docs".into(),
            attempt: TEST_ATTEMPT,
            result: Ok(crate::app::actions::McpAuthTriggerOutcome::Expired),
        })
    };
    let mut app = mcp_auth_app(false);
    dispatch(expired(), &mut app);
    assert_eq!(
        mcp_auth_form(&app).unwrap().phase,
        McpAuthPastePhase::Problem(crate::views::mcp_auth_paste::LoginNotice::TookTooLong)
    );
    assert!(test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap().modal_message.is_none());

    let mut app = mcp_auth_app(true);
    dispatch(expired(), &mut app);
    assert!(mcp_auth_form(&app).is_none(), "a hidden form is dropped");
    match &test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap().modal_message {
        Some(ModalMessage::Error(msg)) => assert!(msg.contains("Press i"), "{msg}"),
        other => panic!("expected the expiry error, got {other:?}"),
    }
}

#[test]
fn mcp_auth_queued_restart_fires_when_the_old_attempt_reports() {
    use crate::views::mcp_auth_paste::McpAuthPastePhase;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = mcp_auth_app(false);
    {
        let form = app.agents.get_mut(&AgentId(0)).unwrap().extensions_modal.as_mut().unwrap().mcp_auth.as_mut().unwrap();
        form.tick(form.deadline_unix_ms);
        assert_eq!(
            form.handle_key(&KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
            crate::views::mcp_auth_paste::McpAuthPasteOutcome::CancelForRestart { server_name: "docs".into() },
            "the old attempt is still out: stop it first"
        );
    }
    let effects = dispatch(
        Action::TaskComplete(TaskResult::McpAuthTriggerDone {
            agent_id: AgentId(0),
            server_name: "docs".into(),
            attempt: TEST_ATTEMPT,
            result: Ok(crate::app::actions::McpAuthTriggerOutcome::Expired),
        }),
        &mut app,
    );
    assert!(
        matches!(effects.as_slice(), [Effect::McpAuthTrigger { server_name, .. }] if server_name == "docs"),
        "{effects:?}"
    );
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    assert_eq!(modal.mcp_auth.as_ref().unwrap().phase, McpAuthPastePhase::Restarting);
    assert!(modal.modal_message.is_none(), "the stale result never shows");
    assert!(modal.pending_action.as_deref().is_some_and(|p| p.starts_with("authenticating")));
}

fn hidden_check_finishes(result: Result<crate::app::actions::McpAuthTriggerOutcome, String>) -> AppView {
    let mut app = mcp_auth_app(true);
    app.agents.get_mut(&AgentId(0)).unwrap().extensions_modal.as_mut().unwrap().mcp_auth.as_mut().unwrap().phase =
        crate::views::mcp_auth_paste::McpAuthPastePhase::Checking;
    dispatch(
        Action::TaskComplete(TaskResult::McpAuthTriggerDone { agent_id: AgentId(0), server_name: "docs".into(), attempt: TEST_ATTEMPT, result }),
        &mut app,
    );
    app
}

#[test]
fn mcp_auth_hidden_check_reports_connected_on_the_status_line() {
    let app = hidden_check_finishes(Ok(crate::app::actions::McpAuthTriggerOutcome::Authenticated {
        key: Some("docs:https://mcp.example.com/mcp".into()),
    }));
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    assert!(modal.mcp_auth.is_none());
    assert!(modal.modal_message.is_none());
    assert_eq!(modal.result_notice.as_ref().map(|n| n.message.as_str()), Some("Connected ✓ docs"));
    assert_eq!(modal.result_notice.as_ref().and_then(|n| n.entry_index), None);
}

#[test]
fn mcp_auth_hidden_check_reports_a_friendly_error() {
    use crate::views::extensions_modal::ModalMessage;
    let app = hidden_check_finishes(Err("token endpoint returned 400 invalid_grant".into()));
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    match &modal.modal_message {
        Some(ModalMessage::Error(msg)) => {
            assert_eq!(msg, "✗ docs: That sign-in didn't work. Press i to try again.");
        }
        other => panic!("expected a friendly error, got {other:?}"),
    }
}

#[test]
fn mcp_auth_result_with_mcps_closed_shows_a_toast() {
    let mut app = mcp_auth_app(true);
    app.agents.get_mut(&AgentId(0)).unwrap().extensions_modal = None;
    dispatch(
        Action::TaskComplete(TaskResult::McpAuthTriggerDone {
            agent_id: AgentId(0),
            server_name: "docs".into(),
            attempt: TEST_ATTEMPT,
            result: Ok(crate::app::actions::McpAuthTriggerOutcome::Authenticated { key: None }),
        }),
        &mut app,
    );
    let toast = test_agent(&app, AgentId(0)).toast.as_ref().map(|(m, _)| m.clone()).unwrap_or_default();
    assert!(toast.contains("Connected") && toast.contains("docs"), "{toast:?}");
}

#[test]
fn mcp_auth_hidden_then_expired_reaches_the_user() {
    use crate::views::extensions_modal::ModalMessage;
    let app = hidden_check_finishes(Ok(crate::app::actions::McpAuthTriggerOutcome::Expired));
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    assert_eq!(
        modal.modal_message,
        Some(ModalMessage::Error("✗ docs: That took too long. Press i to try again.".into()))
    );
}

#[test]
fn mcp_auth_hidden_then_failed_reaches_the_user() {
    use crate::views::extensions_modal::ModalMessage;
    let app = hidden_check_finishes(Err("token endpoint returned 400 invalid_grant".into()));
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    assert_eq!(
        modal.modal_message,
        Some(ModalMessage::Error("✗ docs: That sign-in didn't work. Press i to try again.".into()))
    );
}

#[test]
fn mcp_auth_an_old_attempts_success_never_lands_on_the_new_box() {
    use crate::views::mcp_auth_paste::{LoginNotice, McpAuthPastePhase};
    let mut app = mcp_auth_app(false);
    app.active_view = ActiveView::Agent(AgentId(0));
    let attempt_of = |effects: Vec<Effect>| match effects.as_slice() {
        [Effect::McpAuthTrigger { attempt, .. }] => *attempt,
        other => panic!("expected one trigger, got {other:?}"),
    };
    let old = attempt_of(dispatch(Action::McpAuthTrigger { server_name: "docs".into() }, &mut app));
    // Esc closes the box and cancels the old attempt; i starts a new one, which pushes its own link.
    app.agents.get_mut(&AgentId(0)).unwrap().extensions_modal.as_mut().unwrap().mcp_auth = None;
    let new = attempt_of(dispatch(Action::McpAuthTrigger { server_name: "docs".into() }, &mut app));
    assert_ne!(old, new);
    app.agents.get_mut(&AgentId(0)).unwrap().extensions_modal.as_mut().unwrap().open_mcp_auth(
        &xai_grok_shell::extensions::mcp::McpAuthUrlNotification {
            session_id: "sess-mcp-auth".into(),
            server_name: "docs".into(),
            authorize_url: "https://mcp.example.com/authorize?state=s2".into(),
            callback_port: 41235,
            deadline_unix_ms: crate::views::mcp_auth_paste::now_unix_ms() + 600_000,
            attempt_id: None,
        },
        crate::views::mcp_auth_paste::now_unix_ms(),
    );
    // The old attempt's exchange was already running and saved a token: labelled, never the new box's result.
    dispatch(
        Action::TaskComplete(TaskResult::McpAuthTriggerDone {
            agent_id: AgentId(0),
            server_name: "docs".into(),
            attempt: old,
            result: Ok(crate::app::actions::McpAuthTriggerOutcome::Authenticated {
                key: Some("docs:https://mcp.example.com/mcp".into()),
            }),
        }),
        &mut app,
    );
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    assert_eq!(modal.mcp_auth.as_ref().unwrap().phase, McpAuthPastePhase::Waiting);
    assert!(modal.pending_action.as_deref().is_some_and(|p| p.starts_with("authenticating")));
    assert_eq!(
        modal.result_notice.as_ref().map(|n| n.message.as_str()),
        Some("Connected ✓ docs (an earlier sign-in finished)")
    );
    // The new attempt's own word decides the box.
    dispatch(
        Action::TaskComplete(TaskResult::McpAuthTriggerDone {
            agent_id: AgentId(0),
            server_name: "docs".into(),
            attempt: new,
            result: Ok(crate::app::actions::McpAuthTriggerOutcome::Expired),
        }),
        &mut app,
    );
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    assert_eq!(modal.mcp_auth.as_ref().unwrap().phase, McpAuthPastePhase::Problem(LoginNotice::TookTooLong));
}

#[test]
fn mcp_auth_an_old_attempts_failure_is_dropped() {
    use crate::views::mcp_auth_paste::McpAuthPastePhase;
    let mut app = mcp_auth_app(false);
    dispatch(
        Action::TaskComplete(TaskResult::McpAuthTriggerDone {
            agent_id: AgentId(0),
            server_name: "docs".into(),
            attempt: TEST_ATTEMPT - 1,
            result: Err("token endpoint said no".into()),
        }),
        &mut app,
    );
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    assert_eq!(modal.mcp_auth.as_ref().unwrap().phase, McpAuthPastePhase::Waiting);
    assert!(modal.modal_message.is_none());
    assert!(modal.pending_action.is_some());
}

#[test]
fn mcp_auth_an_old_attempts_failure_logs_one_redacted_line() {
    for (result, closing) in [
        (
            Err("token endpoint https://mcp.example.com/token refused code=SECRETCODE state=SECRETSTATE".to_string()),
            "failed",
        ),
        (Ok(crate::app::actions::McpAuthTriggerOutcome::Expired), "expired"),
        (Ok(crate::app::actions::McpAuthTriggerOutcome::Cancelled), "cancelled"),
    ] {
        let mut app = mcp_auth_app(false);
        let capture = CaptureEvents::default();
        let _guard = crate::test_util::install_tracing_default(capture.clone());
        dispatch(
            Action::TaskComplete(TaskResult::McpAuthTriggerDone {
                agent_id: AgentId(0),
                server_name: "docs".into(),
                attempt: TEST_ATTEMPT - 1,
                result,
            }),
            &mut app,
        );
        let events = capture.0.lock().unwrap().clone();
        let lines: Vec<_> = events.iter().filter(|e| e.contains_key("closing")).collect();
        assert_eq!(lines.len(), 1, "{closing}: exactly one line: {events:?}");
        let line = lines[0];
        assert_eq!(line.get("server").map(String::as_str), Some("docs"), "{line:?}");
        assert_eq!(line.get("attempt"), Some(&(TEST_ATTEMPT - 1).to_string()), "{line:?}");
        assert_eq!(line.get("closing").map(String::as_str), Some(closing), "{line:?}");
        let all = format!("{events:?}");
        for secret in ["SECRETCODE", "SECRETSTATE", "https://", "mcp.example.com"] {
            assert!(!all.contains(secret), "{closing}: {secret} reached the logs: {all}");
        }
        // Still nothing in the UI.
        let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
        assert!(modal.modal_message.is_none() && modal.result_notice.is_none());
    }
}

/// Presses sign-in for docs and returns the attempt id the trigger carries.
fn press_sign_in(app: &mut AppView) -> u64 {
    match dispatch(Action::McpAuthTrigger { server_name: "docs".into() }, app).as_slice() {
        [Effect::McpAuthTrigger { attempt, .. }] => *attempt,
        other => panic!("expected one trigger, got {other:?}"),
    }
}

fn open_box(app: &mut AppView, state: &str) {
    app.agents.get_mut(&AgentId(0)).unwrap().extensions_modal.as_mut().unwrap().open_mcp_auth(
        &xai_grok_shell::extensions::mcp::McpAuthUrlNotification {
            session_id: "sess-mcp-auth".into(),
            server_name: "docs".into(),
            authorize_url: format!("https://mcp.example.com/authorize?state={state}"),
            callback_port: 41234,
            deadline_unix_ms: crate::views::mcp_auth_paste::now_unix_ms() + 600_000,
            attempt_id: None,
        },
        crate::views::mcp_auth_paste::now_unix_ms(),
    );
}

fn deliver(app: &mut AppView, attempt: u64, result: Result<crate::app::actions::McpAuthTriggerOutcome, String>) {
    dispatch(
        Action::TaskComplete(TaskResult::McpAuthTriggerDone {
            agent_id: AgentId(0),
            server_name: "docs".into(),
            attempt,
            result,
        }),
        app,
    );
}

fn superseded_lines(capture: &CaptureEvents) -> Vec<std::collections::BTreeMap<String, String>> {
    capture.0.lock().unwrap().iter().filter(|e| e.contains_key("closing")).cloned().collect()
}

/// A stopped sign-in times out after a new one started: one log line for the old, then the new one's word shows.
#[test]
fn mcp_auth_a_stopped_attempts_expiry_is_logged_once_then_the_new_attempts_word_shows() {
    use crate::app::actions::McpAuthTriggerOutcome as O;
    use crate::views::mcp_auth_paste::{LoginNotice, McpAuthPastePhase};
    let mut app = mcp_auth_app(false);
    app.active_view = ActiveView::Agent(AgentId(0));
    let a = press_sign_in(&mut app);
    open_box(&mut app, "a");
    // Esc stops A's box; the row is pressed again before A's word comes.
    app.agents.get_mut(&AgentId(0)).unwrap().extensions_modal.as_mut().unwrap().mcp_auth = None;
    let b = press_sign_in(&mut app);
    open_box(&mut app, "b");
    let capture = CaptureEvents::default();
    let _guard = crate::test_util::install_tracing_default(capture.clone());
    deliver(&mut app, a, Ok(O::Expired));
    let lines = superseded_lines(&capture);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].get("attempt"), Some(&a.to_string()));
    assert_eq!(lines[0].get("closing").map(String::as_str), Some("expired"));
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    assert_eq!(modal.mcp_auth.as_ref().unwrap().phase, McpAuthPastePhase::Waiting);
    assert!(modal.pending_action.is_some() && modal.modal_message.is_none());
    deliver(&mut app, b, Ok(O::Expired));
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    assert_eq!(modal.mcp_auth.as_ref().unwrap().phase, McpAuthPastePhase::Problem(LoginNotice::TookTooLong));
}

/// A hidden check on A, /mcps closed and reopened, B started: A's failure is logged once, B's word shows.
#[test]
fn mcp_auth_a_hidden_attempts_failure_after_a_reopen_is_logged_once_then_the_new_attempts_word_shows() {
    use crate::app::actions::McpAuthTriggerOutcome as O;
    use crate::views::mcp_auth_paste::{LoginNotice, McpAuthPastePhase};
    let mut app = mcp_auth_app(true);
    app.active_view = ActiveView::Agent(AgentId(0));
    let a = press_sign_in(&mut app);
    {
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.extensions_modal = None;
        agent.extensions_modal = Some(crate::views::extensions_modal::ExtensionsModalState::new(
            crate::views::extensions_modal::ExtensionsTab::McpServers,
        ));
    }
    let b = press_sign_in(&mut app);
    open_box(&mut app, "b");
    let capture = CaptureEvents::default();
    let _guard = crate::test_util::install_tracing_default(capture.clone());
    deliver(&mut app, a, Err("exchange failed".into()));
    let lines = superseded_lines(&capture);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].get("closing").map(String::as_str), Some("failed"));
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    assert_eq!(modal.mcp_auth.as_ref().unwrap().phase, McpAuthPastePhase::Waiting);
    assert!(modal.modal_message.is_none() && modal.result_notice.is_none());
    deliver(&mut app, b, Ok(O::Expired));
    let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
    assert_eq!(modal.mcp_auth.as_ref().unwrap().phase, McpAuthPastePhase::Problem(LoginNotice::TookTooLong));
}

/// A hidden check on A, /mcps closed, reopened for B and closed again: A's failure arrives with no /mcps open.
/// It is B's sign-in now, so A's word is logged once and never toasts; B's own word still does.
#[test]
fn mcp_auth_a_superseded_failure_with_mcps_closed_is_logged_once_and_never_toasts() {
    use crate::app::actions::McpAuthTriggerOutcome as O;
    for (result, closing) in [
        (Err("exchange failed".to_string()), "failed"),
        (Ok(O::Expired), "expired"),
        (Ok(O::Cancelled), "cancelled"),
        (Ok(O::SetupRequired(crate::views::mcps_modal::McpSetupConfig { fields: vec![] })), "setup_required"),
    ] {
        let mut app = mcp_auth_app(true);
        app.active_view = ActiveView::Agent(AgentId(0));
        let a = press_sign_in(&mut app);
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.extensions_modal = None;
            agent.extensions_modal = Some(crate::views::extensions_modal::ExtensionsModalState::new(
                crate::views::extensions_modal::ExtensionsTab::McpServers,
            ));
        }
        let b = press_sign_in(&mut app);
        open_box(&mut app, "b");
        app.agents.get_mut(&AgentId(0)).unwrap().extensions_modal = None;
        let capture = CaptureEvents::default();
        let _guard = crate::test_util::install_tracing_default(capture.clone());
        deliver(&mut app, a, result);
        let lines = superseded_lines(&capture);
        assert_eq!(lines.len(), 1, "{closing}: exactly one line: {lines:?}");
        assert_eq!(lines[0].get("closing").map(String::as_str), Some(closing), "{lines:?}");
        assert_eq!(lines[0].get("attempt"), Some(&a.to_string()), "{lines:?}");
        assert!(test_agent(&app, AgentId(0)).toast.is_none(), "{closing}: the old attempt's failure toasted");
        // B's own word still reaches the user.
        deliver(&mut app, b, Ok(O::Expired));
        let toast = test_agent(&app, AgentId(0)).toast.as_ref().map(|(m, _)| m.clone()).unwrap_or_default();
        let want = crate::views::mcp_auth_paste::result_line("docs", &Ok(O::Expired)).unwrap().1;
        assert_eq!(toast, want, "{closing}");
    }
}

/// A's paste is in flight, B starts, then A's reply arrives: B's box is the same as before it, whatever A's
/// reply says. B's own reply still lands.
#[test]
fn mcp_auth_a_pastes_reply_after_b_started_never_touches_bs_box() {
    use crate::views::mcp_auth_paste::{LoginNotice, McpAuthPastePhase, McpAuthSubmitErrorKind};
    let replies: [Result<(), (McpAuthSubmitErrorKind, String)>; 4] = [
        Err((McpAuthSubmitErrorKind::AlreadyCompleted, "that sign-in already finished".into())),
        Err((McpAuthSubmitErrorKind::InvalidRedirect, "the redirect URL is incomplete".into())),
        Err((McpAuthSubmitErrorKind::Other, "sign-in submit failed".into())),
        Ok(()),
    ];
    for reply in replies {
        let mut app = mcp_auth_app(false);
        app.active_view = ActiveView::Agent(AgentId(0));
        let a = press_sign_in(&mut app);
        open_box(&mut app, "a");
        let effects = dispatch(
            Action::McpAuthSubmit {
                server_name: "docs".into(),
                redirect_url: crate::views::mcp_auth_paste::PastedRedirectUrl(
                    "http://127.0.0.1:41234/callback?code=c&state=a".into(),
                ),
            },
            &mut app,
        );
        let sent_for = match effects.as_slice() {
            [Effect::McpAuthSubmit { attempt, .. }] => *attempt,
            other => panic!("expected one submit, got {other:?}"),
        };
        assert_eq!(sent_for, Some(a), "the paste is tagged with the live attempt");
        // Esc stops A's box; the row is pressed again before A's reply comes.
        app.agents.get_mut(&AgentId(0)).unwrap().extensions_modal.as_mut().unwrap().mcp_auth = None;
        let b = press_sign_in(&mut app);
        open_box(&mut app, "b");
        let now = crate::views::mcp_auth_paste::now_unix_ms();
        let before = mcp_auth_form(&app).unwrap().lines(80, now);
        let before_detail = mcp_auth_form(&app).unwrap().detail.clone();
        dispatch(
            Action::TaskComplete(TaskResult::McpAuthSubmitDone {
                agent_id: AgentId(0),
                server_name: "docs".into(),
                attempt: sent_for,
                result: reply.clone(),
            }),
            &mut app,
        );
        let form = mcp_auth_form(&app).unwrap();
        assert_eq!(form.phase, McpAuthPastePhase::Waiting, "{reply:?}");
        assert_eq!(form.notice, None, "{reply:?}");
        assert_eq!(form.detail, before_detail, "{reply:?}");
        assert_eq!(form.lines(80, now), before, "{reply:?}: B's box is unchanged");
        // B's own reply lands.
        dispatch(
            Action::TaskComplete(TaskResult::McpAuthSubmitDone {
                agent_id: AgentId(0),
                server_name: "docs".into(),
                attempt: Some(b),
                result: Err((McpAuthSubmitErrorKind::InvalidRedirect, "incomplete".into())),
            }),
            &mut app,
        );
        assert_eq!(mcp_auth_form(&app).unwrap().notice, Some(LoginNotice::NotAnAddress));
    }
}

/// The row-level lines (what /mcps and the toast say once the box is out of sight) read like the box: the same
/// sentence, led by the server, with the row's key (i) in place of the box's (r). A failure leads with the box's
/// ✗, so it does not depend on color: the row has no glyph of its own (the error overlay only paints the text red
/// and the toast has no icon).
#[test]
fn mcp_auth_the_row_lines_use_the_boxes_wording() {
    use crate::app::actions::McpAuthTriggerOutcome as O;
    use crate::views::mcp_auth_paste::{result_line, LoginNotice};
    let as_row = |notice: LoginNotice| {
        let box_line = notice.text();
        let sentence = box_line.strip_prefix("✗ ").expect("a problem leads with the cross");
        format!("✗ docs: {}", sentence.replace("Press r", "Press i"))
    };
    assert_eq!(result_line("docs", &Ok(O::Expired)), Some((false, as_row(LoginNotice::TookTooLong))));
    assert_eq!(result_line("docs", &Ok(O::Cancelled)), Some((false, as_row(LoginNotice::Cancelled))));
    assert_eq!(
        result_line("docs", &Err("any upstream text".to_string())),
        Some((false, as_row(LoginNotice::CouldNotFinish)))
    );
    assert_eq!(
        crate::views::mcp_auth_paste::EXPIRED_MESSAGE,
        as_row(LoginNotice::TookTooLong).strip_prefix("✗ docs: ").unwrap()
    );
}

/// The dropped reply leaves one line for the record: the server and the attempt, nothing the user pasted.
#[test]
fn mcp_auth_a_dropped_paste_reply_logs_one_redacted_line() {
    use crate::views::mcp_auth_paste::McpAuthSubmitErrorKind;
    let mut app = mcp_auth_app(false);
    let a = press_sign_in(&mut app);
    let _b = press_sign_in(&mut app);
    let capture = CaptureEvents::default();
    let _guard = crate::test_util::install_tracing_default(capture.clone());
    dispatch(
        Action::TaskComplete(TaskResult::McpAuthSubmitDone {
            agent_id: AgentId(0),
            server_name: "docs".into(),
            attempt: Some(a),
            result: Err((
                McpAuthSubmitErrorKind::InvalidRedirect,
                "bad redirect https://mcp.example.com/cb?code=SECRETCODE&state=SECRETSTATE".into(),
            )),
        }),
        &mut app,
    );
    let events = capture.0.lock().unwrap().clone();
    let lines: Vec<_> = events.iter().filter(|e| e.contains_key("attempt")).collect();
    assert_eq!(lines.len(), 1, "{events:?}");
    assert_eq!(lines[0].get("server").map(String::as_str), Some("docs"));
    assert_eq!(lines[0].get("attempt"), Some(&a.to_string()));
    let all = format!("{events:?}");
    for secret in ["SECRETCODE", "SECRETSTATE", "https://", "mcp.example.com"] {
        assert!(!all.contains(secret), "{secret} reached the logs: {all}");
    }
}

/// With no sign-in box to show it, an upstream failure reaches the error overlay as one row. It carries the
/// box's cross like the other failure rows; the "To authenticate" line is an instruction and keeps its wording.
#[test]
fn mcp_auth_the_upstream_failure_rows_lead_with_the_cross() {
    use crate::views::extensions_modal::ModalMessage;
    for (upstream, want) in [
        ("token endpoint said no", "✗ docs auth failed: token endpoint said no"),
        ("docs refused the token", "✗ Auth failed: docs refused the token"),
        ("To authenticate, set up the client first", "docs: To authenticate, set up the client first"),
    ] {
        let mut app = mcp_auth_app(false);
        app.agents.get_mut(&AgentId(0)).unwrap().extensions_modal.as_mut().unwrap().mcp_auth = None;
        deliver(&mut app, TEST_ATTEMPT, Err(upstream.to_string()));
        let modal = test_agent(&app, AgentId(0)).extensions_modal.as_ref().unwrap();
        assert_eq!(modal.modal_message, Some(ModalMessage::Error(want.to_string())), "{upstream}");
    }
}
