#![cfg_attr(rustfmt, rustfmt::skip)]
use super::*;
use crate::session::SessionThread;
use super::spawn::{
    inject_subagent_completed_prompt, join_worker_task, present_child_completion,
    should_auto_wake_subagent, will_wake_for, AutoWakeInputs, InjectParams,
};
use super::prompt_turn_receipt::{
    PromptTurnReceiptDisposition, PromptTurnSettlementInput,
    reduce_prompt_turn_settlement,
};
use super::attempt_runner::{
    OneTurnAttemptInput, canonical_total_tokens, record_subagent_usage,
    run_one_turn_attempt, usage_is_incomplete,
};
use super::handle_request::{
    CHILD_ACTOR_ACK_TIMEOUT, PARENT_ACK_TIMEOUT, TaskModelAdmissionError,
    admit_explicit_tool_model, agent_memory_scope_for_mode, child_actor_query,
    explicit_tool_model, mark_child_usage_not_applied_with_fallback,
    reparent_surviving_child_tasks, resolve_child_model, take_child_streaming_partial,
    take_child_turn_messages,
};
use crate::agent::remote_config::task_model_policy::TaskModelSelection;
use crate::test_support::lsp_runtime::{ctx_with_toggle, test_gateway_with_receiver};
use xai_grok_subagent_resolution::resolve_effective_overrides;
use xai_grok_tools::implementations::grok_build::task::coordinator::{
    ChildCompletion, CompletionDisposition,
};
use xai_grok_tools::implementations::grok_build::task::terminal_snapshot;
use xai_grok_tools::reminders::task_completion::INLINE_SUBAGENT_OUTPUT_BYTES;
fn test_snapshot(
    request: &SubagentRequest,
    result: &SubagentResult,
) -> SubagentSnapshot {
    terminal_snapshot(request, result, None, None, 0)
}
#[test]
fn agent_memory_prompt_is_bounded_at_lines_and_utf8_boundaries() {
    use xai_grok_agent::config::MemoryScope;
    let temp = tempfile::tempdir().unwrap();
    let scope = MemoryScope::Project;
    let dir = scope.resolve_dir("worker", temp.path()).path;
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("MEMORY.md");
    let read = || super::handle_request::agent_memory_prompt(scope, "worker", temp.path());
    let prefix = "x".repeat(25 * 1024 - 1);
    std::fs::write(&path, format!("{prefix}éextra")).unwrap();
    assert!(read().unwrap().ends_with(&format!("{prefix}\n</agent-memory>")));
    std::fs::write(&path, "entry\n".repeat(201)).unwrap();
    assert_eq!(read().unwrap().matches("entry\n").count(), 200);
}
#[cfg(unix)]
#[test]
fn agent_memory_rejects_redirected_files_and_directories() {
    use std::os::unix::fs::symlink;
    use xai_grok_agent::config::MemoryScope;
    let temp = tempfile::tempdir().unwrap();
    let scope = MemoryScope::Local;
    let other = scope.resolve_dir("other", temp.path()).path;
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("MEMORY.md"), "other agent").unwrap();
    let dir = scope.resolve_dir("worker", temp.path()).path;
    std::fs::create_dir_all(&dir).unwrap();
    symlink(other.join("MEMORY.md"), dir.join("MEMORY.md")).unwrap();
    symlink(&other, scope.resolve_dir("alias", temp.path()).path).unwrap();
    for name in ["worker", "alias", "worker/../other"] {
        assert!(super::handle_request::agent_memory_prompt(scope, name, temp.path()).is_none());
    }
}
#[test]
fn v2_disables_legacy_agent_memory_scope() {
    let scope = Some(xai_grok_agent::config::MemoryScope::Project);
    assert_eq!(
            agent_memory_scope_for_mode(scope, crate::config::MemoryMode::V2),
            None
        );
    assert_eq!(
            agent_memory_scope_for_mode(scope, crate::config::MemoryMode::Legacy),
            scope
        );
}
#[test]
fn canonical_total_tokens_does_not_double_count_reasoning() {
    let totals = xai_chat_state::UsageTotals {
        input_tokens: 100,
        output_tokens: 40,
        reasoning_tokens: 25,
        ..Default::default()
    };
    assert_eq!(canonical_total_tokens(&totals), 140);
}
#[test]
fn cancellation_makes_an_otherwise_complete_usage_snapshot_incomplete() {
    assert!(usage_is_incomplete(false, true));
    assert!(!usage_is_incomplete(false, false));
    assert!(usage_is_incomplete(true, false));
}
#[tokio::test]
async fn usage_ack_precedes_terminal_presentation() {
    let mut ctx = ctx_with_toggle(HashMap::new());
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    ctx.parent_cmd_tx = Some(parent_cmd_tx);
    let by_model = vec![(
            "test-model".to_string(),
            xai_chat_state::UsageTotals {
                input_tokens: 10,
                output_tokens: 4,
                ..Default::default()
            },
        )];
    let mut fold = Box::pin(
        record_subagent_usage(
            ctx.parent_cmd_tx.as_ref(),
            Some(by_model),
            Some("parent-prompt".to_string()),
            false,
        ),
    );
    let command = tokio::select! {
            command = parent_cmd_rx.recv() => command.expect("usage command"),
            result = &mut fold => panic!("usage fold returned before parent command: {result}"),
        };
    let SessionCommand::RecordSubagentUsage { respond_to, .. } = command else {
        panic!("expected RecordSubagentUsage");
    };
    assert!(
            tokio::time::timeout(std::time::Duration::ZERO, &mut fold)
                .await
                .is_err(),
            "child return must wait for usage acknowledgement"
        );
    assert!(parent_cmd_rx.try_recv().is_err());
    respond_to.send(()).expect("usage ack");
    assert!(fold.await);
    let (gateway, _gateway_rx) = test_gateway_with_receiver();
    let mut request = auto_wake_test_request("usage-order");
    request.run_in_background = false;
    let completion_data = ShellCompletionData::from_context(
        &ctx,
        xai_message_delivery_core::AttemptId::mint(1),
        None,
    );
    completion_data.mark_spawned_notification_emitted();
    let result = SubagentResult {
        success: true,
        subagent_id: "usage-order".to_string(),
        child_session_id: "usage-order".to_string(),
        ..Default::default()
    };
    let completion = ChildCompletion {
        snapshot: test_snapshot(&request, &result),
        request,
        result,
        completion_data,
        disposition: CompletionDisposition {
            foreground_delivered: true,
            backgrounded: false,
            waiter_delivered: false,
            explicitly_killed: false,
            should_surface: false,
        },
    };
    let will_wake = will_wake_for(&completion);
    present_child_completion(completion, &gateway, will_wake);
    assert!(matches!(
            parent_cmd_rx.try_recv(),
            Ok(SessionCommand::XaiSessionNotification {
                notification: SessionNotification {
                    update: SessionUpdate::SubagentFinished { .. },
                    ..
                }
            })
        ));
}
/// Regression: reads of the child session's own actors (chat state, signals) must not park teardown when the child thread is synchronously blocked — the actors share its current-thread runtime — and must degrade to the cheap fallback in bounded time.
#[tokio::test(start_paused = true)]
async fn child_actor_query_is_bounded_when_the_actor_never_answers() {
    let tokens = tokio::time::timeout(
            20 * CHILD_ACTOR_ACK_TIMEOUT,
            child_actor_query("test_query", std::future::pending::<u64>(), 7),
        )
        .await
        .expect("child-actor queries must complete in bounded time");
    assert_eq!(tokens, 7, "a starved query must degrade to the fallback");
}
/// Regression: a wedged child actor that never answers `TakeTurnMessages`
/// must not park teardown ahead of the bounded upload set, and the
/// timed-out take must surface as the recorded miss, not an empty turn.
#[tokio::test(start_paused = true)]
async fn turn_message_take_is_bounded_and_records_the_wedge() {
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let taken = tokio::time::timeout(
            std::time::Duration::from_secs(3600),
            take_child_turn_messages(&cmd_tx, deadline),
        )
        .await
        .expect("the take must be bounded under a wedged child actor");
    assert!(matches!(
            taken,
            crate::upload::turn::TurnMessages::Missing(
                crate::upload::turn::MissingTurnMessages::TakeTimedOut
            )
        ));
}
/// The dead-actor takes — command channel closed, or responder dropped
/// without an answer — are recorded misses, not genuinely empty turns.
#[tokio::test(start_paused = true)]
async fn turn_message_take_records_the_miss_when_the_actor_is_gone() {
    use crate::upload::turn::{MissingTurnMessages, TurnMessages};
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let (closed_tx, closed_rx) = mpsc::unbounded_channel();
    drop(closed_rx);
    let taken = take_child_turn_messages(&closed_tx, deadline).await;
    assert!(
            matches!(
                taken,
                TurnMessages::Missing(MissingTurnMessages::ChannelDropped)
            ),
            "a closed command channel must not pass for an empty turn"
        );
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let actor = tokio::spawn(async move {
        match cmd_rx.recv().await {
            Some(SessionCommand::TakeTurnMessages { respond_to }) => drop(respond_to),
            _ => panic!("expected TakeTurnMessages"),
        }
    });
    let taken = take_child_turn_messages(&cmd_tx, deadline).await;
    actor.await.expect("actor task");
    assert!(
            matches!(
                taken,
                TurnMessages::Missing(MissingTurnMessages::ChannelDropped)
            ),
            "a dropped responder must not pass for an empty turn"
        );
}
/// A real `SessionHandle` whose child-session actors never answer: the command channel is held open but unserviced and the signals actor is never run — the shape a tool synchronously blocking the child session thread leaves behind. The receiver and actor must stay alive so sends succeed but never get answered.
fn wedged_child_handle() -> (
    SessionHandle,
    mpsc::UnboundedReceiver<SessionCommand>,
    crate::session::signals::SessionSignalsActor,
) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
    let (hunk_event_tx, _hunk_event_rx) = mpsc::unbounded_channel();
    let hunk_tracker_handle = xai_hunk_tracker::HunkTrackerActor::spawn(
        "test".to_string(),
        PathBuf::from("/tmp"),
        hunk_event_tx,
        xai_hunk_tracker::TrackingMode::AllDirty,
        CancellationToken::new(),
    );
    let (signals_handle, signals_actor) = crate::session::signals::SessionSignalsActor::new();
    let handle = SessionHandle {
        context_window_selection: Default::default(),
        cmd_tx,
        persistence_tx,
        registry_write_order: Default::default(),
        current_prompt_id: std::sync::Arc::new(std::sync::Mutex::new(None)),
        active_work: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        pending_interactions: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
        info: SessionInfo {
            id: acp::SessionId::new("test"),
            cwd: "/tmp".to_string(),
        },
        max_turns: None,
        resolved_tool_overrides: std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        replay_scopes: Default::default(),
        spawn_snapshot: crate::session::SpawnSnapshot {
            applied_tool_overrides: None,
            memory_mode: None,
            child_memory: None,
        },
        hunk_tracker_handle,
        chat_state_handle: xai_chat_state::ChatStateHandle::noop(),
        signals_handle,
        gateway_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        emit_local_background_tasks: std::sync::Arc::new(
            std::sync::atomic::AtomicBool::new(true),
        ),
        client_caps: crate::session::notifications::SessionClientCaps::new(false, true),
        mcp_servers: Default::default(),
        initial_client_mcp_servers: Default::default(),
        display_cwd: None,
        feedback_manager: std::sync::Arc::new(
            crate::session::feedback_manager::FeedbackManager::local_only("test"),
        ),
        upload_queue: std::sync::Arc::new(std::sync::OnceLock::new()),
        upload_failures_since_success: std::sync::Arc::new(
            std::sync::atomic::AtomicU64::new(0),
        ),
        tool_context: crate::tools::ToolContext::new_local_context(
            xai_grok_paths::AbsPathBuf::new(PathBuf::from("/tmp")).unwrap(),
            std::sync::Arc::new(
                xai_grok_workspace::file_system::LocalFs::new(PathBuf::from("/tmp")),
            ),
            std::sync::Arc::new(crate::terminal::LocalTerminalRunner),
        ),
        model_id: acp::ModelId::new("test-model"),
        reasoning_effort: None,
        yolo_mode: false,
        origin_client: None,
        code_nav_enabled: false,
        ask_user_question_enabled: true,
        non_interactive: false,
        plan_mode: std::sync::Arc::new(
            parking_lot::Mutex::new(
                crate::session::plan_mode::PlanModeTracker::new(PathBuf::from("/tmp")),
            ),
        ),
        force_compact: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        permission_handle: xai_grok_workspace::permission::PermissionHandle::allow_all(),
        attribution_callback: None,
        agent_name: "grok-build".to_string(),
        managed_mcp_proxy_base_url: String::new(),
        session_default_agent_profile: None,
        last_applied_switch_gen: 0,
        allowed_subagent_types: None,
        hook_registry: None,
        workspace_ops: xai_grok_workspace::WorkspaceOps::for_test(),
        terminal_backend: None,
        tools_notification_handle: None,
        scheduler_handle: None,
    };
    (handle, cmd_rx, signals_actor)
}
/// Regression: a cancel that cannot read the child's signals (wedged actor) must fail closed — "no answer" is not "no work done" — so the usage fold marks the parent's bill incomplete instead of folding a clean ledger over the cancelled turn's in-flight sampling.
#[tokio::test(start_paused = true)]
async fn cancelled_attempt_fails_closed_when_the_signals_read_never_answers() {
    let (child_handle, _cmd_rx, _signals_actor) = wedged_child_handle();
    let cancel_token = CancellationToken::new();
    cancel_token.cancel();
    let request = auto_wake_test_request("cancel-wedge");
    let outcome = tokio::time::timeout(
            20 * CHILD_ACTOR_ACK_TIMEOUT,
            run_one_turn_attempt(OneTurnAttemptInput {
                child_handle: &child_handle,
                request: &request,
                worktree_path: None,
                task_prompt_text: "task",
                prompt_id: uuid::Uuid::now_v7().to_string(),
                inherited_tool_overrides: None,
                gcs_bucket_url: None,
                gcs_upload_method: None,
                turn_number: 0,
                cancel_token,
                child_run_started_at: std::time::Instant::now(),
                prompt_admitted: tokio::sync::oneshot::channel().0,
                initial_attempt_behavior: InitialAttemptBehavior::Normal,
            }),
        )
        .await
        .expect(
            "a cancelled attempt must complete in bounded time under a wedged child",
        );
    assert!(outcome.result.cancelled);
    assert!(
            outcome.cancellation_may_hide_usage,
            "an unanswered signals read must not pass for 'no work done'"
        );
}
/// Regression: a wedged child actor must not park teardown on the
/// streaming-capture take; the capture is skipped in bounded time.
#[tokio::test(start_paused = true)]
async fn streaming_partial_take_is_bounded_when_the_child_actor_is_wedged() {
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let capture = tokio::time::timeout(
            std::time::Duration::from_secs(3600),
            take_child_streaming_partial(
                &cmd_tx,
                deadline,
                "prompt-1".into(),
                false,
                None,
            ),
        )
        .await
        .expect("the streaming take must be bounded under a wedged child actor");
    assert!(capture.is_none(), "a timed-out take skips the capture");
}
/// Regression: the resolved-model read for turn_result.json must degrade
/// to the configured model id in bounded time under a wedged child actor.
#[tokio::test(start_paused = true)]
async fn resolved_model_read_is_bounded_and_falls_back_to_configured() {
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let resolved = tokio::time::timeout(
            std::time::Duration::from_secs(3600),
            resolve_child_model(&cmd_tx, deadline, Some("configured-model".into())),
        )
        .await
        .expect("the model read must be bounded under a wedged child actor");
    assert_eq!(resolved.as_deref(), Some("configured-model"));
}
/// Regression: a completed child's usage fold must not park forever behind
/// a parent actor that never services `cmd_rx`; that leaked the child's
/// session thread, fs watchers, and fds.
#[tokio::test(start_paused = true)]
async fn usage_fold_is_bounded_when_parent_never_services_commands() {
    let (parent_cmd_tx, _parent_cmd_rx) = mpsc::unbounded_channel();
    let by_model = vec![(
            "test-model".to_string(),
            xai_chat_state::UsageTotals {
                input_tokens: 10,
                ..Default::default()
            },
        )];
    let folded = tokio::time::timeout(
            20 * PARENT_ACK_TIMEOUT,
            record_subagent_usage(
                Some(&parent_cmd_tx),
                Some(by_model),
                Some("parent-prompt".to_string()),
                false,
            ),
        )
        .await
        .expect("usage fold must complete in bounded time under a starved parent");
    assert!(
            !folded,
            "an unacked fold must report a miss so the sticky fallback marks the bill incomplete"
        );
}
/// Regression: when the parent never acks, the usage-not-applied mark must
/// fall through to the coordinator's report-level sticky in bounded time.
#[tokio::test(start_paused = true)]
async fn usage_not_applied_mark_falls_back_to_coordinator_when_parent_is_starved() {
    let (parent_cmd_tx, _parent_cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mark = mark_child_usage_not_applied_with_fallback(
        Some(&parent_cmd_tx),
        &event_tx,
        "parent-sess",
        Some("prompt-1".to_string()),
    );
    let coordinator = async {
        let event = event_rx.recv().await.expect("coordinator fallback event");
        let SubagentEvent::MarkUsageNotApplied(req) = event else {
            panic!("expected MarkUsageNotApplied");
        };
        assert_eq!(req.parent_session_id, "parent-sess");
        assert_eq!(req.prompt_id, "prompt-1");
        let _ = req.respond_to.send(());
    };
    tokio::time::timeout(
            20 * PARENT_ACK_TIMEOUT,
            async { tokio::join!(mark, coordinator) },
        )
        .await
        .expect(
            "usage-not-applied mark must complete in bounded time under a starved parent",
        );
}
/// A parent that acks the mark in time owns it: the coordinator fallback
/// must not fire (a double mark would double-report the sticky).
#[tokio::test]
async fn usage_not_applied_mark_skips_coordinator_when_parent_acks() {
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mark = mark_child_usage_not_applied_with_fallback(
        Some(&parent_cmd_tx),
        &event_tx,
        "parent-sess",
        Some("prompt-1".to_string()),
    );
    let parent = async {
        match parent_cmd_rx.recv().await.expect("parent mark command") {
            SessionCommand::MarkSubagentUsageNotApplied { respond_to, .. } => {
                let _ = respond_to.send(());
            }
            _ => panic!("expected MarkSubagentUsageNotApplied"),
        }
    };
    tokio::join!(mark, parent);
    assert!(
            event_rx.try_recv().is_err(),
            "a parent-acked mark must not also mark the coordinator sticky"
        );
}
/// With no parent command channel the mark goes straight to the
/// coordinator's report-level sticky.
#[tokio::test]
async fn usage_not_applied_mark_goes_straight_to_coordinator_without_parent() {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mark = mark_child_usage_not_applied_with_fallback(
        None,
        &event_tx,
        "parent-sess",
        Some("prompt-1".to_string()),
    );
    let coordinator = async {
        let event = event_rx.recv().await.expect("coordinator fallback event");
        let SubagentEvent::MarkUsageNotApplied(req) = event else {
            panic!("expected MarkUsageNotApplied");
        };
        assert_eq!(req.parent_session_id, "parent-sess");
        assert_eq!(req.prompt_id, "prompt-1");
        let _ = req.respond_to.send(());
    };
    tokio::join!(mark, coordinator);
}
/// Terminal backend whose actor never answers — models a parent terminal
/// actor starved by a busy turn.
struct StarvedTerminal;
#[async_trait::async_trait]
impl xai_grok_tools::computer::types::TerminalBackend for StarvedTerminal {
    async fn run(
        &self,
        _request: xai_grok_tools::computer::types::TerminalRunRequest,
    ) -> Result<
        xai_grok_tools::computer::types::TerminalRunResult,
        xai_grok_tools::computer::types::ComputerError,
    > {
        std::future::pending().await
    }
    async fn run_background(
        &self,
        _request: xai_grok_tools::computer::types::TerminalRunRequest,
    ) -> Result<
        xai_grok_tools::computer::types::BackgroundHandle,
        xai_grok_tools::computer::types::ComputerError,
    > {
        std::future::pending().await
    }
    async fn get_task(
        &self,
        _task_id: &str,
    ) -> Option<xai_grok_tools::computer::types::TaskSnapshot> {
        std::future::pending().await
    }
    async fn kill_task(
        &self,
        _task_id: &str,
    ) -> xai_grok_tools::computer::types::KillOutcome {
        std::future::pending().await
    }
    async fn wait_for_completion(
        &self,
        _task_id: &str,
        _timeout: Option<std::time::Duration>,
    ) -> Option<xai_grok_tools::computer::types::TaskSnapshot> {
        std::future::pending().await
    }
    async fn list_tasks(&self) -> Vec<xai_grok_tools::computer::types::TaskSnapshot> {
        std::future::pending().await
    }
    async fn reparent_notifications(
        &self,
        _old_owner_session_id: &str,
        _new_owner_session_id: &str,
        _new_handle: xai_grok_tools::notification::types::ToolNotificationHandle,
        _backend_weak: std::sync::Weak<
            dyn xai_grok_tools::computer::types::TerminalBackend,
        >,
    ) {
        std::future::pending().await
    }
}
/// Regression: the goal-task snapshot and the notification reparent must not park a completed child before Shutdown when the parent terminal actor never answers; a timed-out snapshot skips goal-turn tagging instead of sending a partial record.
#[tokio::test(start_paused = true)]
async fn reparent_is_bounded_when_terminal_actor_never_answers() {
    let parent_tb: std::sync::Arc<
        dyn xai_grok_tools::computer::types::TerminalBackend,
    > = std::sync::Arc::new(StarvedTerminal);
    let notif_handle = xai_grok_tools::notification::types::ToolNotificationHandle::noop();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    tokio::time::timeout(
            20 * PARENT_ACK_TIMEOUT,
            reparent_surviving_child_tasks(
                &parent_tb,
                &notif_handle,
                Some(&cmd_tx),
                "child-sess",
                "parent-sess",
                false,
            ),
        )
        .await
        .expect("teardown must reach Shutdown under a starved terminal actor");
    assert!(
            cmd_rx.try_recv().is_err(),
            "a timed-out list_tasks must not record goal-turn task ids"
        );
}
/// Invariant: resolving a subagent applies the parent session's `--tools`/`--disallowed-tools`/`--permission-mode` — driven through `resolve_agent_definition` so the spawn path can't skip them.
/// Invariant: resolving a subagent applies the parent session's `--tools`/`--disallowed-tools`/`--permission-mode`.
/// They flow through `resolve_agent_definition` so the spawn path can't skip them.
#[tokio::test]
async fn subagent_inherits_session_cli_overrides() {
    use xai_grok_agent::config::{AgentDefinition, PermissionMode};
    let mut probe = AgentDefinition::general_purpose();
    probe.name = "session-override-probe".into();
    probe.permission_mode = PermissionMode::Plan;
    probe.disallowed_tools = vec!["write".into()];
    let mut config = crate::agent::config::Config::default();
    config.cli_agents = vec![probe];
    config.cli_agent_overrides = crate::agent::config::CliAgentOverrides {
        tools: Some(vec!["read_file".into(), "grep".into()]),
        disallowed_tools: Some(vec!["web_search".into(), "write".into()]),
        permission_mode: Some(PermissionMode::AcceptEdits),
        ..Default::default()
    };
    let mut ctx = ctx_with_toggle(std::collections::HashMap::new());
    ctx.agent_config = Some(config);
    let def = resolve_agent_definition("session-override-probe", &ctx)
        .expect("cli agent resolves");
    assert_eq!(
            def.session_tools_allowlist.as_deref(),
            Some(["read_file".into(), "grep".into()].as_slice())
        );
    assert_eq!(
            def.session_tools_denylist.as_deref(),
            Some(["web_search".into(), "write".into()].as_slice())
        );
    assert_eq!(def.disallowed_tools, vec!["write"]);
    // T13: parent AcceptEdits override MUST NOT erase the child's Plan ceiling.
    assert_eq!(def.permission_mode, PermissionMode::Plan);
    assert_eq!(
        def.permission_capabilities_ceiling,
        Some(xai_grok_workspace::permission::types::PermissionCapabilities::plan_only())
    );

    // An unconstrained general-purpose subagent still inherits the parent session's AcceptEdits override.
    let gp = resolve_agent_definition("general-purpose", &ctx)
        .expect("general-purpose resolves");
    assert_eq!(gp.permission_mode, PermissionMode::AcceptEdits);
}
#[test]
fn subagent_bypass_permission_mode_gated_by_policy_pin() {
    use xai_grok_agent::config::PermissionMode;
    const PIN: &str = xai_grok_workspace::permission::resolution::YoloPinReason::DisableBypassPermissionsMode
        .message();
    assert_eq!(
            resolve_subagent_permission_mode(PermissionMode::BypassPermissions, false, None),
            PermissionMode::BypassPermissions,
        );
    assert_eq!(
            resolve_subagent_permission_mode(PermissionMode::BypassPermissions, false, Some(PIN)),
            PermissionMode::Default,
        );
    assert_eq!(
            resolve_subagent_permission_mode(PermissionMode::Plan, false, Some(PIN)),
            PermissionMode::Plan,
        );
    assert_eq!(
            resolve_subagent_permission_mode(PermissionMode::BypassPermissions, true, None),
            PermissionMode::Default,
        );
}
/// The subagent emitter's persist hop (`SessionCommand`) and live broadcast must carry the SAME `eventId`, minted before the fork.
/// Divergent or missing ids degrade cursor reconnects to full replays or re-applied lines.
#[tokio::test]
async fn emit_subagent_notification_stamps_one_event_id_on_both_paths() {
    use crate::test_support::lsp_runtime::test_gateway_with_receiver;
    let (gateway, mut gateway_rx) = test_gateway_with_receiver();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    emit_subagent_notification(
        &gateway,
        "parent-sess",
        SessionUpdate::SubagentFinished {
            attempt_id: None,
            subagent_id: "sa-1".into(),
            child_session_id: "child-1".into(),
            status: "completed".into(),
            error: None,
            tool_calls: 0,
            turns: 0,
            duration_ms: 5,
            tokens_used: 0,
            output: None,
            will_wake: false,
        },
        Some(&cmd_tx),
    );
    let persisted_id = match cmd_rx.try_recv().expect("persist hop must fire") {
        SessionCommand::XaiSessionNotification { notification } => {
            notification
                .meta
                .as_ref()
                .and_then(|m| m.get("eventId"))
                .and_then(|v| v.as_str())
                .expect("persisted subagent lines must carry an eventId")
                .to_string()
        }
        _ => panic!("expected XaiSessionNotification"),
    };
    assert!(persisted_id.starts_with("parent-sess-"));
    let broadcast_id = match gateway_rx.try_recv().expect("broadcast must fire") {
        xai_acp_lib::AcpClientMessage::ExtNotification(args) => {
            let params: serde_json::Value = serde_json::from_str(
                    args.request.params.get(),
                )
                .unwrap();
            params
                .get("_meta")
                .and_then(|m| m.get("eventId"))
                .and_then(|v| v.as_str())
                .expect("broadcast must carry eventId")
                .to_string()
        }
        _ => panic!("expected ExtNotification"),
    };
    assert_eq!(persisted_id, broadcast_id);
}
#[test]
fn subagent_max_turns_definition_wins_else_inherits_parent() {
    assert_eq!(super::resolve_subagent_max_turns(Some(2), Some(5)), Some(2));
    assert_eq!(super::resolve_subagent_max_turns(None, Some(5)), Some(5));
}
#[test]
fn resume_worktree_action_covers_three_outcomes() {
    use super::{ResumeWorktreeAction, resume_worktree_action};
    assert_eq!(
            resume_worktree_action(true, Some("refs/grok/subagents/x")),
            ResumeWorktreeAction::Rehydrate
        );
    assert_eq!(
            resume_worktree_action(false, Some("refs/grok/subagents/x")),
            ResumeWorktreeAction::Rehydrate
        );
    assert_eq!(
            resume_worktree_action(true, None),
            ResumeWorktreeAction::Reuse
        );
    assert_eq!(
            resume_worktree_action(false, None),
            ResumeWorktreeAction::Shared
        );
}
#[test]
fn should_auto_wake_subagent_truth_table() {
    let wakeable = AutoWakeInputs {
        run_in_background: true,
        cancelled: false,
        auto_wake_enabled: true,
        block_waited: false,
        explicitly_killed: false,
        goal_loop_active: false,
        parent_channel_open: true,
    };
    assert!(should_auto_wake_subagent(wakeable));
    let suppressed = [
        AutoWakeInputs {
            run_in_background: false,
            ..wakeable
        },
        AutoWakeInputs {
            cancelled: true,
            ..wakeable
        },
        AutoWakeInputs {
            auto_wake_enabled: false,
            ..wakeable
        },
        AutoWakeInputs {
            block_waited: true,
            ..wakeable
        },
        AutoWakeInputs {
            explicitly_killed: true,
            ..wakeable
        },
        AutoWakeInputs {
            goal_loop_active: true,
            ..wakeable
        },
        AutoWakeInputs {
            parent_channel_open: false,
            ..wakeable
        },
    ];
    for (i, inputs) in suppressed.into_iter().enumerate() {
        assert!(!should_auto_wake_subagent(inputs), "suppressed case {i}");
    }
}
pub(super) fn auto_wake_test_request(id: &str) -> SubagentRequest {
    SubagentRequest {
        id: id.into(),
        prompt: String::new(),
        description: "explore".into(),
        subagent_type: "general-purpose".into(),
        parent_session_id: "parent".into(),
        parent_prompt_id: None,
        resume_from: None,
        cwd: None,
        runtime_overrides: Default::default(),
        run_in_background: true,
        surface_completion: true,
        await_to_completion: false,
        fork_context: false,
        context: xai_tool_types::SubagentContextRequest::default(),
        owner: SubagentOwner::Task,
        cancel_token: CancellationToken::new(),
        spawn_root: Default::default(),
        tool_call_id: None,
    }
}
fn prompt_text(blocks: &[acp::ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            acp::ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}
#[test]
fn completed_followup_wakes_parent_with_exactly_one_prompt() {
    let (gateway, _gateway_rx) = test_gateway_with_receiver();
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    let folded = reduce_prompt_turn_settlement(PromptTurnSettlementInput {
        result: SubagentResult {
            subagent_id: "sa-followup".into(),
            child_session_id: "sa-followup".into(),
            turns: 2,
            ..Default::default()
        },
        disposition: PromptTurnReceiptDisposition::Completed,
        final_receipt: Some(Ok(crate::session::commands::ok_end_turn(1, None))),
        final_text: "follow-up result".to_string(),
        was_cancelled: false,
    });
    assert!(folded.result.success);
    assert!(!folded.result.cancelled);
    let request = auto_wake_test_request("sa-followup");
    let completion = ChildCompletion {
        snapshot: test_snapshot(&request, &folded.result),
        request,
        result: folded.result,
        completion_data: ShellCompletionData {
            auto_wake_enabled: true,
            parent_cmd_tx: Some(parent_cmd_tx),
            task_output_tool_name: "get_command_or_subagent_output".into(),
            ..Default::default()
        },
        disposition: CompletionDisposition {
            foreground_delivered: false,
            backgrounded: true,
            waiter_delivered: false,
            explicitly_killed: false,
            should_surface: true,
        },
    };
    let will_wake = will_wake_for(&completion);
    assert!(will_wake);
    present_child_completion(completion, &gateway, will_wake);
    let mut finish_count = 0;
    let mut prompt_count = 0;
    while let Ok(command) = parent_cmd_rx.try_recv() {
        match command {
            SessionCommand::XaiSessionNotification {
                notification: SessionNotification {
                    update: SessionUpdate::SubagentFinished {
                        status,
                        turns,
                        will_wake,
                        ..
                    },
                    ..
                },
            } => {
                assert_eq!((status.as_str(), turns, will_wake), ("completed", 2, true));
                finish_count += 1;
            }
            SessionCommand::Prompt { prompt_id, .. } => {
                assert!(prompt_id.starts_with("subagent-completed-"));
                prompt_count += 1;
            }
            _ => panic!("unexpected parent command"),
        }
    }
    assert_eq!((finish_count, prompt_count), (1, 1));
}
#[test]
fn inject_subagent_completed_prompt_sends_prompt() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    let mut request = auto_wake_test_request("sa-1");
    request.runtime_overrides.loop_task_id = Some("loop-123".into());
    let result = SubagentResult {
        success: true,
        output: std::sync::Arc::from("PING"),
        subagent_id: "sa-1".into(),
        child_session_id: "sa-1".into(),
        ..Default::default()
    };
    inject_subagent_completed_prompt(InjectParams {
        subagent_id: "sa-1",
        result: &result,
        request: &request,
        snapshot: &test_snapshot(&request, &result),
        parent_cmd_tx: Some(&cmd_tx),
        task_output_tool_name: "get_command_or_subagent_output",
        scheduler_delete_tool_name: Some("renamed_scheduler_delete"),
        scheduler_create_tool_name: Some("renamed_scheduler_create"),
        synthetic_trace_tx: &None,
        goal_loop_active: &std::sync::atomic::AtomicBool::new(false),
    });
    match cmd_rx.try_recv().expect("expected synthetic Prompt") {
        SessionCommand::Prompt { prompt_id, prompt_blocks, verbatim, .. } => {
            assert!(prompt_id.starts_with("subagent-completed-"));
            assert!(verbatim);
            let prompt = prompt_text(&prompt_blocks);
            let block = prompt
                .find("\n=== Output ===\nPING\n\n<subagent_meta>")
                .expect("inlined task output");
            let cleanup = prompt
                .find("If this schedule is no longer relevant")
                .expect("cleanup hint");
            assert!(block < cleanup, "task output precedes the hints: {prompt}");
            assert!(prompt.contains(
                    "Check the subagent output using get_command_or_subagent_output(\"sa-1\")"
                ));
            assert!(prompt.contains("renamed_scheduler_delete(\"loop-123\")"));
            assert!(prompt.contains(
                    "renamed_scheduler_create(new_prompt, interval, \"loop-123\")"
                ));
            assert!(!prompt.contains("update it with scheduler_create("));
        }
        _ => panic!("expected SessionCommand::Prompt"),
    }
}
#[test]
fn inject_subagent_completed_prompt_copies_capped_task_output() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    let output = "x".repeat(20_000);
    let request = auto_wake_test_request("sa-1");
    let result = SubagentResult {
        success: true,
        output: std::sync::Arc::from(output.as_str()),
        subagent_id: "sa-1".into(),
        child_session_id: "sa-1".into(),
        ..Default::default()
    };
    inject_subagent_completed_prompt(InjectParams {
        subagent_id: "sa-1",
        result: &result,
        request: &request,
        snapshot: &test_snapshot(&request, &result),
        parent_cmd_tx: Some(&cmd_tx),
        task_output_tool_name: "get_command_or_subagent_output",
        scheduler_delete_tool_name: None,
        scheduler_create_tool_name: None,
        synthetic_trace_tx: &None,
        goal_loop_active: &std::sync::atomic::AtomicBool::new(false),
    });
    let SessionCommand::Prompt { prompt_blocks, .. } = cmd_rx
        .try_recv()
        .expect("expected synthetic Prompt") else {
        panic!("expected SessionCommand::Prompt");
    };
    let prompt = prompt_text(&prompt_blocks);
    assert!(prompt.contains("\n=== Task sa-1 ===\n"), "{prompt}");
    assert!(
            prompt.contains(&format!(
                "\n[output truncated: {INLINE_SUBAGENT_OUTPUT_BYTES} of 20000 bytes shown]\n\
                 Use get_command_or_subagent_output(\"sa-1\") to see the full output.\n\n\
                 <subagent_meta>id=sa-1, "
            )),
            "{}",
            prompt
                .len()
                .checked_sub(400)
                .and_then(|i| prompt.get(i..))
                .unwrap_or(prompt.as_str())
        );
    let len = prompt.len();
    let threshold = crate::session::acp_session::LARGE_PROMPT_THRESHOLD;
    assert!(len < threshold, "wake prompt was {len} bytes, threshold {threshold}");
}
#[test]
fn inject_subagent_completed_prompt_omits_cleanup_without_loop_task() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    let request = auto_wake_test_request("sa-no-loop");
    let result = SubagentResult {
        success: true,
        subagent_id: "sa-no-loop".into(),
        child_session_id: "sa-no-loop".into(),
        ..Default::default()
    };
    inject_subagent_completed_prompt(InjectParams {
        subagent_id: "sa-no-loop",
        result: &result,
        request: &request,
        snapshot: &test_snapshot(&request, &result),
        parent_cmd_tx: Some(&cmd_tx),
        task_output_tool_name: "get_command_or_subagent_output",
        scheduler_delete_tool_name: Some("scheduler_delete"),
        scheduler_create_tool_name: Some("scheduler_create"),
        synthetic_trace_tx: &None,
        goal_loop_active: &std::sync::atomic::AtomicBool::new(false),
    });
    let SessionCommand::Prompt { prompt_blocks, .. } = cmd_rx
        .try_recv()
        .expect("expected synthetic Prompt") else {
        panic!("expected SessionCommand::Prompt");
    };
    let prompt = prompt_text(&prompt_blocks);
    assert!(!prompt.contains("scheduler_delete"));
    assert!(!prompt.contains("no longer relevant"));
    assert!(!prompt.contains("Check the subagent output"));
}
#[test]
fn inject_subagent_completed_prompt_bails_when_goal_loop_activates_in_gap() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    let request = auto_wake_test_request("sa-goal");
    let result = SubagentResult {
        success: true,
        subagent_id: "sa-goal".into(),
        child_session_id: "sa-goal".into(),
        ..Default::default()
    };
    inject_subagent_completed_prompt(InjectParams {
        subagent_id: "sa-goal",
        result: &result,
        request: &request,
        snapshot: &test_snapshot(&request, &result),
        parent_cmd_tx: Some(&cmd_tx),
        task_output_tool_name: "get_command_or_subagent_output",
        scheduler_delete_tool_name: None,
        scheduler_create_tool_name: None,
        synthetic_trace_tx: &None,
        goal_loop_active: &std::sync::atomic::AtomicBool::new(true),
    });
    assert!(cmd_rx.try_recv().is_err(), "no prompt when the goal loop owns the cadence");
}
#[test]
fn inject_subagent_completed_prompt_bails_when_parent_closed() {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    drop(cmd_rx);
    let (trace_tx, mut trace_rx) = mpsc::unbounded_channel();
    let request = auto_wake_test_request("sa-closed");
    let result = SubagentResult {
        success: true,
        subagent_id: "sa-closed".into(),
        child_session_id: "sa-closed".into(),
        ..Default::default()
    };
    inject_subagent_completed_prompt(InjectParams {
        subagent_id: "sa-closed",
        result: &result,
        request: &request,
        snapshot: &test_snapshot(&request, &result),
        parent_cmd_tx: Some(&cmd_tx),
        task_output_tool_name: "get_command_or_subagent_output",
        scheduler_delete_tool_name: None,
        scheduler_create_tool_name: None,
        synthetic_trace_tx: &Some(trace_tx),
        goal_loop_active: &std::sync::atomic::AtomicBool::new(false),
    });
    assert!(trace_rx.try_recv().is_err(), "no prompt was sent, so no trace request follows");
}
#[test]
fn persist_gate_only_persists_successful_nonempty_outputs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ok = SubagentResult {
        success: true,
        output: std::sync::Arc::from("text"),
        ..Default::default()
    };
    assert_eq!(
            persist_subagent_output(dir.path(), &ok),
            Some(dir.path().to_path_buf())
        );
    let empty = SubagentResult {
        success: true,
        ..Default::default()
    };
    assert_eq!(persist_subagent_output(dir.path(), &empty), None);
    let failed = SubagentResult {
        success: false,
        output: std::sync::Arc::from("partial"),
        ..Default::default()
    };
    assert_eq!(persist_subagent_output(dir.path(), &failed), None);
}
#[test]
fn subagent_output_roundtrips_through_output_json() {
    let dir = tempfile::tempdir().expect("tempdir");
    let output = "line one\nline two with unicode ✓";
    assert!(write_subagent_output(dir.path(), output));
    assert_eq!(read_subagent_output(dir.path()).as_deref(), Some(output));
    assert_eq!(read_subagent_output(&dir.path().join("missing")), None);
    std::fs::write(dir.path().join("output.json"), "not json").expect("corrupt file");
    assert_eq!(read_subagent_output(dir.path()), None);
}
#[test]
fn partial_override_fills_from_role() {
    let overrides = SubagentRuntimeOverrides {
        model: Some("explicit-model".into()),
        ..Default::default()
    };
    let role = xai_grok_subagent_resolution::config::SubagentRole {
        description: "test".into(),
        default_capability_mode: Some("execute".into()),
        ..Default::default()
    };
    let resolved = resolve_effective_overrides(
        &overrides,
        Some(&role),
        &HashMap::new(),
        None,
        None,
    );
    assert_eq!(resolved.model.as_deref(), Some("explicit-model"));
    assert_eq!(
            resolved.capability_mode,
            Some(xai_tool_types::SubagentCapabilityMode::Execute)
        );
}
#[test]
fn invalid_role_capability_mode_ignored() {
    let overrides = SubagentRuntimeOverrides::default();
    let role = xai_grok_subagent_resolution::config::SubagentRole {
        description: "test".into(),
        default_capability_mode: Some("invalid-mode".into()),
        ..Default::default()
    };
    let resolved = resolve_effective_overrides(
        &overrides,
        Some(&role),
        &HashMap::new(),
        None,
        None,
    );
    assert!(
            resolved.capability_mode.is_none(),
            "invalid role mode should not produce a capability_mode"
        );
}
#[test]
fn persona_resolved_from_config() {
    let overrides = SubagentRuntimeOverrides {
        persona: Some("researcher".into()),
        ..Default::default()
    };
    let mut personas = HashMap::new();
    personas
        .insert(
            "researcher".to_string(),
            xai_grok_subagent_resolution::config::SubagentPersona {
                instructions: Some("Be thorough.".into()),
                ..Default::default()
            },
        );
    let resolved = resolve_effective_overrides(&overrides, None, &personas, None, None);
    assert_eq!(resolved.persona.as_deref(), Some("researcher"));
    assert_eq!(
            resolved.persona_instructions.as_deref(),
            Some("Be thorough.")
        );
}
#[test]
fn persona_inline_plus_file_merged_in_order() {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(tmp.path().join("extra.md"), "File-based content.").unwrap();
    let overrides = SubagentRuntimeOverrides {
        persona: Some("combo".into()),
        ..Default::default()
    };
    let mut personas = HashMap::new();
    personas
        .insert(
            "combo".to_string(),
            xai_grok_subagent_resolution::config::SubagentPersona {
                instructions: Some("Inline first.".into()),
                instructions_file: Some("extra.md".into()),
                ..Default::default()
            },
        );
    let resolved = resolve_effective_overrides(
        &overrides,
        None,
        &personas,
        Some(tmp.path()),
        None,
    );
    let pi = resolved.persona_instructions.as_deref().unwrap();
    assert!(
            pi.starts_with("Inline first."),
            "inline should come first: {pi}"
        );
    assert!(
            pi.contains("File-based content."),
            "file content should be included: {pi}"
        );
}
#[test]
fn model_precedence_explicit_over_role_over_persona() {
    let mut personas = HashMap::new();
    personas
        .insert(
            "dev".to_string(),
            xai_grok_subagent_resolution::config::SubagentPersona {
                model: Some("persona-model".into()),
                ..Default::default()
            },
        );
    let role = xai_grok_subagent_resolution::config::SubagentRole {
        description: "test".into(),
        model: Some("role-model".into()),
        ..Default::default()
    };
    let overrides = SubagentRuntimeOverrides {
        persona: Some("dev".into()),
        model: Some("explicit-model".into()),
        ..Default::default()
    };
    let r = resolve_effective_overrides(&overrides, Some(&role), &personas, None, None);
    assert_eq!(r.model.as_deref(), Some("explicit-model"));
    let overrides = SubagentRuntimeOverrides {
        persona: Some("dev".into()),
        ..Default::default()
    };
    let r = resolve_effective_overrides(&overrides, Some(&role), &personas, None, None);
    assert_eq!(r.model.as_deref(), Some("role-model"));
    let role_no_model = xai_grok_subagent_resolution::config::SubagentRole {
        description: "test".into(),
        ..Default::default()
    };
    let r = resolve_effective_overrides(
        &overrides,
        Some(&role_no_model),
        &personas,
        None,
        None,
    );
    assert_eq!(r.model.as_deref(), Some("persona-model"));
    let overrides = SubagentRuntimeOverrides::default();
    let r = resolve_effective_overrides(&overrides, None, &HashMap::new(), None, None);
    assert!(r.model.is_none());
}
#[test]
fn reasoning_effort_precedence_explicit_over_role_over_persona() {
    let mut personas = HashMap::new();
    personas
        .insert(
            "dev".to_string(),
            xai_grok_subagent_resolution::config::SubagentPersona {
                reasoning_effort: Some("low".into()),
                ..Default::default()
            },
        );
    let role = xai_grok_subagent_resolution::config::SubagentRole {
        description: "test".into(),
        reasoning_effort: Some("medium".into()),
        ..Default::default()
    };
    let overrides = SubagentRuntimeOverrides {
        persona: Some("dev".into()),
        reasoning_effort: Some("high".into()),
        ..Default::default()
    };
    let r = resolve_effective_overrides(&overrides, Some(&role), &personas, None, None);
    assert_eq!(r.reasoning_effort.as_deref(), Some("high"));
    let overrides = SubagentRuntimeOverrides {
        persona: Some("dev".into()),
        ..Default::default()
    };
    let r = resolve_effective_overrides(&overrides, Some(&role), &personas, None, None);
    assert_eq!(r.reasoning_effort.as_deref(), Some("medium"));
    let role_no_re = xai_grok_subagent_resolution::config::SubagentRole {
        description: "test".into(),
        ..Default::default()
    };
    let r = resolve_effective_overrides(
        &overrides,
        Some(&role_no_re),
        &personas,
        None,
        None,
    );
    assert_eq!(r.reasoning_effort.as_deref(), Some("low"));
    let overrides = SubagentRuntimeOverrides::default();
    let r = resolve_effective_overrides(&overrides, None, &HashMap::new(), None, None);
    assert!(r.reasoning_effort.is_none());
}
#[test]
fn persona_not_found_produces_error() {
    let overrides = SubagentRuntimeOverrides {
        persona: Some("missing".into()),
        ..Default::default()
    };
    let resolved = resolve_effective_overrides(
        &overrides,
        None,
        &HashMap::new(),
        None,
        None,
    );
    assert!(resolved.persona_error.is_some());
    assert!(
            resolved
                .persona_error
                .as_deref()
                .unwrap()
                .contains("not found"),
        );
}
#[test]
fn prompt_assembly_ordering() {
    let role_prompt = Some(
        "<role-instructions>\nRole content\n</role-instructions>".to_string(),
    );
    let persona_instructions = Some(
        "<persona>\nPersona content\n</persona>".to_string(),
    );
    let task = "Do the task";
    let mut sections = Vec::new();
    sections.push("<fork-context>...</fork-context>".to_string());
    if let Some(ref rp) = role_prompt {
        sections.push(rp.clone());
    }
    if let Some(ref pi) = persona_instructions {
        sections.push(pi.clone());
    }
    sections.push(task.to_string());
    let assembled = sections.join("\n\n");
    let fork_pos = assembled.find("<fork-context>").unwrap();
    let role_pos = assembled.find("<role-instructions>").unwrap();
    let persona_pos = assembled.find("<persona>").unwrap();
    let task_pos = assembled.find("Do the task").unwrap();
    assert!(fork_pos < role_pos, "fork before role");
    assert!(role_pos < persona_pos, "role before persona");
    assert!(persona_pos < task_pos, "persona before task");
}
#[test]
fn no_persona_produces_none() {
    let overrides = SubagentRuntimeOverrides::default();
    let resolved = resolve_effective_overrides(
        &overrides,
        None,
        &HashMap::new(),
        None,
        None,
    );
    assert!(resolved.persona.is_none());
    assert!(resolved.persona_instructions.is_none());
}
#[test]
fn forked_initial_context_normalizes_parent_history() {
    use xai_grok_sampling_types::conversation::ConversationItem;
    let items = vec![
            ConversationItem::system("parent system"),
            ConversationItem::user("UNIQUE_FORK_MARKER_abc123 implement multi-repo fix"),
            ConversationItem::assistant("noted"),
        ];
    let ctx = forked_initial_context(items);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    assert!(ctx.copy_error.is_none());
    assert_eq!(ctx.prefix_len, Some(2));
    assert_eq!(ctx.conversation.len(), 2);
    if let Some(ConversationItem::User(u)) = ctx.conversation.get(1) {
        let text: String = u
            .content
            .iter()
            .filter_map(|p| match p {
                xai_grok_sampling_types::conversation::ContentPart::Text { text } => {
                    Some(text.as_ref())
                }
                _ => None,
            })
            .collect();
        assert!(text.contains("<background_context>"));
        assert!(
                text.contains("UNIQUE_FORK_MARKER_abc123"),
                "distinctive parent token must appear in background: {text}"
            );
    } else {
        panic!("expected User background at [1]");
    }
}
#[test]
fn forked_initial_context_inherits_parent_across_reasoning() {
    use xai_grok_sampling_types::conversation::ConversationItem;
    let items = vec![
            ConversationItem::system("parent system"),
            ConversationItem::user("remember UNIQUE_FORK_MARKER_TEST"),
            ConversationItem::Reasoning(xai_grok_sampling_types::synthesized_reasoning_item(
                "deliberating",
            ).into()),
            ConversationItem::assistant("ack"),
        ];
    let ctx = forked_initial_context(items);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    assert_eq!(ctx.prefix_len, Some(2));
    assert_eq!(ctx.conversation.len(), 2);
    if let Some(ConversationItem::User(u)) = ctx.conversation.get(1) {
        let text: String = u
            .content
            .iter()
            .filter_map(|p| match p {
                xai_grok_sampling_types::conversation::ContentPart::Text { text } => {
                    Some(text.as_ref())
                }
                _ => None,
            })
            .collect();
        assert!(
                text.contains("<background_context>"),
                "background wrapper must be present: {text}"
            );
        assert!(
                text.contains("UNIQUE_FORK_MARKER_TEST"),
                "parent context must be inherited across the reasoning sibling: {text}"
            );
    } else {
        panic!("expected User background at [1]");
    }
}
#[test]
fn forked_initial_context_empty_fails_open_to_new() {
    let ctx = forked_initial_context(vec![]);
    assert_eq!(ctx.source, InitialContextSource::New);
    assert!(ctx.conversation.is_empty());
    assert!(ctx.copy_error.is_some());
}
#[test]
fn resume_vs_fork_helper_shapes_differ() {
    use xai_grok_sampling_types::conversation::ConversationItem;
    let resume_items = vec![
            ConversationItem::system("child system"),
            ConversationItem::user("prior subagent work"),
            ConversationItem::assistant("done"),
        ];
    let resumed = resume_initial_context(resume_items.clone(), false);
    let forked = forked_initial_context(resume_items);
    assert_eq!(resumed.source, InitialContextSource::Resumed);
    assert_eq!(forked.source, InitialContextSource::Forked);
    assert!(resumed.conversation.len() > forked.conversation.len());
    assert!(!matches!(
            resumed.conversation.get(1),
            Some(ConversationItem::User(u))
                if u.content.iter().any(|p| matches!(
                    p,
                    xai_grok_sampling_types::conversation::ContentPart::Text { text }
                        if text.contains("<background_context>")
                ))
        ));
}
#[test]
fn forked_initial_context_applies_fork_filter_before_normalize() {
    use xai_grok_sampling_types::conversation::ConversationItem;
    let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("complete user"),
            ConversationItem::assistant("complete asst"),
            ConversationItem::user("INCOMPLETE_TRAILING"),
        ];
    let ctx = forked_initial_context(items);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    if let Some(ConversationItem::User(u)) = ctx.conversation.get(1) {
        let text: String = u
            .content
            .iter()
            .filter_map(|p| match p {
                xai_grok_sampling_types::conversation::ContentPart::Text { text } => {
                    Some(text.as_ref())
                }
                _ => None,
            })
            .collect();
        assert!(text.contains("complete user"));
        assert!(
                !text.contains("INCOMPLETE_TRAILING"),
                "fork_filter must truncate incomplete trailing turn: {text}"
            );
    } else {
        panic!("expected background user");
    }
}
#[test]
fn verbatim_fork_keeps_items_byte_for_byte_when_small() {
    use xai_grok_sampling_types::conversation::{
        ContentPart, ConversationItem, SyntheticReason, UserItem,
    };
    let items = vec![
            ConversationItem::system("parent system"),
            ConversationItem::user("remember UNIQUE_FORK_MARKER_TEST"),
            ConversationItem::User(UserItem {
                content: vec![ContentPart::Text {
                    text: "SYNTHETIC_KEEP_ME".into(),
                }],
                synthetic_reason: SyntheticReason::SystemReminder,
                ..Default::default()
            }),
            ConversationItem::Reasoning(xai_grok_sampling_types::synthesized_reasoning_item(
                "thinking",
            ).into()),
            ConversationItem::assistant("ack"),
        ];
    let ctx = verbatim_or_normalize_fork(items, 256_000);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    assert!(
            ctx.verbatim_fork,
            "a small, complete-tail parent must mirror verbatim"
        );
    assert_eq!(ctx.prefix_len, Some(5));
    assert_eq!(ctx.conversation.len(), 5);
    assert!(matches!(
            ctx.conversation.first(),
            Some(ConversationItem::System(_))
        ));
    assert!(matches!(
            ctx.conversation.last(),
            Some(ConversationItem::Assistant(_))
        ));
    let text_present = |needle: &str| {
        ctx
            .conversation
            .iter()
            .any(|i| {
                matches!(i, ConversationItem::User(u)
                    if u.content.iter().any(|p| matches!(p,
                        ContentPart::Text { text } if text.contains(needle))))
            })
    };
    assert!(
            text_present("UNIQUE_FORK_MARKER_TEST"),
            "marker must survive verbatim"
        );
    assert!(
            text_present("SYNTHETIC_KEEP_ME"),
            "synthetic-reason item must be preserved verbatim, NOT stripped"
        );
    assert!(
            ctx.conversation
                .iter()
                .any(|i| matches!(i, ConversationItem::User(u) if !u.synthetic_reason.is_human())),
            "the synthetic_reason marker itself must remain in the verbatim mirror"
        );
    assert!(
            !text_present("<background_context>"),
            "verbatim fork must NOT summarize into a background blob"
        );
}
#[test]
fn verbatim_fork_falls_back_to_summary_on_incomplete_tail() {
    use xai_grok_sampling_types::conversation::{
        AssistantItem, ContentPart, ConversationItem, ToolCall,
    };
    let items = vec![
            ConversationItem::system("parent system"),
            ConversationItem::user("q1 UNIQUE_FORK_MARKER_TEST"),
            ConversationItem::assistant("a1"),
            ConversationItem::user("q2"),
            ConversationItem::Assistant(AssistantItem {
                replay: None,
                content: String::new().into(),
                tool_calls: vec![ToolCall {
                    namespace: None,
                    id: "tc1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
                model_id: None,
                model_fingerprint: None,
                reasoning_effort: None,
            }),
        ];
    let ctx = verbatim_or_normalize_fork(items, 256_000);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    assert!(
            !ctx.verbatim_fork,
            "an incomplete (dangling tool call) tail must fall back to summary"
        );
    assert_eq!(ctx.prefix_len, Some(2));
    assert!(
            ctx.conversation.iter().any(|i| {
                matches!(i, ConversationItem::User(u)
                    if u.content.iter().any(|p| matches!(p,
                        ContentPart::Text { text } if text.contains("<background_context>"))))
            }),
            "summarized fallback must produce a background_context blob"
        );
}
#[test]
fn summarized_fork_is_not_a_verbatim_mirror() {
    use xai_grok_sampling_types::conversation::ConversationItem;
    let items = vec![
            ConversationItem::system("parent system prompt"),
            ConversationItem::user("turn one UNIQUE_FORK_MARKER_TEST"),
            ConversationItem::assistant("ack"),
        ];
    let ctx = verbatim_or_normalize_fork(items, 1);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    assert!(!ctx.verbatim_fork);
    let verbatim_mirror_fork = ctx.source == InitialContextSource::Forked
        && ctx.verbatim_fork;
    assert!(
            !verbatim_mirror_fork,
            "a summarized fork must NOT be treated as a verbatim mirror"
        );
}
#[test]
fn verbatim_fork_falls_back_to_summary_when_oversize() {
    use xai_grok_sampling_types::conversation::{ContentPart, ConversationItem};
    let items = vec![
            ConversationItem::system("parent system"),
            ConversationItem::user("turn one UNIQUE_FORK_MARKER_TEST with some text"),
            ConversationItem::assistant("ack one"),
        ];
    let ctx = verbatim_or_normalize_fork(items, 1);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    assert!(
            !ctx.verbatim_fork,
            "oversize parent must fall back to summary"
        );
    assert_eq!(ctx.prefix_len, Some(2));
    let has_blob = ctx
        .conversation
        .iter()
        .any(|i| {
            matches!(i, ConversationItem::User(u)
                if u.content.iter().any(|p| matches!(p,
                    ContentPart::Text { text } if text.contains("<background_context>"))))
        });
    assert!(
            has_blob,
            "oversize fallback must produce a background_context blob"
        );
}
#[test]
fn verbatim_fork_empty_after_filter_fails_open_to_new() {
    use xai_grok_sampling_types::conversation::ConversationItem;
    let items = vec![ConversationItem::user("/goal do the thing")];
    let ctx = verbatim_or_normalize_fork(items, 256_000);
    assert_eq!(ctx.source, InitialContextSource::New);
    assert!(!ctx.verbatim_fork);
    assert!(ctx.conversation.is_empty());
}
#[test]
fn forked_initial_context_system_only_fails_open_to_new() {
    use xai_grok_sampling_types::conversation::ConversationItem;
    let ctx = forked_initial_context(vec![ConversationItem::system("sys")]);
    assert_eq!(ctx.source, InitialContextSource::New);
    assert!(!ctx.verbatim_fork);
    assert!(ctx.conversation.is_empty());
    assert!(ctx.copy_error.is_some());
}
#[test]
fn fork_context_normalized_only_for_summarized() {
    assert!(!fork_context_normalized(
            &InitialContextSource::Forked,
            true
        ));
    assert!(fork_context_normalized(
            &InitialContextSource::Forked,
            false
        ));
    assert!(!fork_context_normalized(&InitialContextSource::New, false));
    assert!(!fork_context_normalized(
            &InitialContextSource::Resumed,
            false
        ));
    use xai_grok_sampling_types::conversation::ConversationItem;
    let verbatim = verbatim_or_normalize_fork(
        vec![
                ConversationItem::system("sys"),
                ConversationItem::user("q"),
                ConversationItem::assistant("a"),
            ],
        256_000,
    );
    assert!(verbatim.verbatim_fork);
    assert!(!fork_context_normalized(
            &verbatim.source,
            verbatim.verbatim_fork
        ));
    let summarized = verbatim_or_normalize_fork(
        vec![
                ConversationItem::system("sys"),
                ConversationItem::user("q with text"),
                ConversationItem::assistant("a"),
            ],
        1,
    );
    assert!(!summarized.verbatim_fork);
    assert!(fork_context_normalized(
            &summarized.source,
            summarized.verbatim_fork
        ));
}
fn bootstrap_test_request(fork_context: bool) -> SubagentRequest {
    SubagentRequest {
        id: "bootstrap-test".into(),
        prompt: "plan".into(),
        description: "d".into(),
        subagent_type: "general-purpose".into(),
        parent_session_id: "parent".into(),
        parent_prompt_id: None,
        resume_from: None,
        cwd: None,
        runtime_overrides: Default::default(),
        run_in_background: false,
        surface_completion: false,
        await_to_completion: false,
        fork_context,
        context: Default::default(),
        owner: SubagentOwner::Task,
        cancel_token: CancellationToken::new(),
        spawn_root: Default::default(),
        tool_call_id: None,
    }
}
#[tokio::test]
async fn bootstrap_native_pin_selects_complete_recent_turn_and_survives_rewind() {
    use crate::session::persistence::{TestGrokHomeGuard, session_dir};
    use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};

    let home = tempfile::tempdir().unwrap();
    let _guard = TestGrokHomeGuard::set(home.path());
    let mut ctx = ctx_with_toggle(HashMap::new());
    let chat = spawn_test_parent_chat_state("model-a");
    let mut config = live_native_fork_config(&mut ctx, chat, "model-a").await;
    config.context_window = 128_000;
    let parent = SessionInfo {
        id: acp::SessionId::new("parent"),
        cwd: "/work".into(),
    };
    ctx.parent_session_info = Some(parent.clone());
    let child = SessionInfo {
        id: acp::SessionId::new("bootstrap-test"),
        cwd: "/work".into(),
    };
    let request = native_v2_request(Some(1));
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(session_dir(&parent));
    adapter
        .init_session(&parent, acp::ModelId::new("model-a"))
        .await
        .unwrap();
    let rows = [
        ConversationItem::system("parent prompt"),
        ConversationItem::user("old turn"),
        ConversationItem::assistant("old reply"),
        ConversationItem::user("latest turn"),
        ConversationItem::assistant("latest reply"),
        ConversationItem::user("pending prompt"),
    ];
    adapter.replace_chat_history(&parent, &rows).await.unwrap();
    let fork = prepare_fork(&request, None, &ctx, &child, &config)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((fork.start, fork.boundary), (3, 5));
    adapter.replace_chat_history(&parent, &[]).await.unwrap();
    let dir = session_dir(&child);
    child_journal::create(&dir, b"contract".to_vec(), Some(fork))
        .await
        .unwrap();
    let out = bootstrap_initial_context(
        &request,
        None,
        &ctx,
        &child,
        &dir,
        "model-a",
        &config,
        super::resume_window::ResumeWindowPolicy {
            context_window: 128_000,
            auto_compact_threshold_percent: 85,
        },
    )
    .await;
    let BootstrapInitialContext::Ready(initial) = out else {
        panic!("fork aborted")
    };
    assert_eq!(initial.source, InitialContextSource::Forked);
    let reader = session::SessionTranscriptReader::open(&dir).unwrap();
    assert!(reader.updates().unwrap().is_empty());
    let history = conversation_joined_text(&reader.chat_history().unwrap());
    assert_eq!(history, conversation_joined_text(&initial.conversation));
    assert!(history.contains("latest turn") && history.contains("latest reply"));
    assert!(!history.contains("old turn") && !history.contains("pending prompt"));
}

#[tokio::test]
async fn bootstrap_resume_pins_peer_before_parent_fork_and_skips_wake_fork() {
    use crate::session::persistence::{TestGrokHomeGuard, session_dir};
    use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};

    let home = tempfile::tempdir().unwrap();
    let _guard = TestGrokHomeGuard::set(home.path());
    let ctx = ctx_with_toggle(HashMap::new());
    let child = SessionInfo {
        id: acp::SessionId::new("bootstrap-test"),
        cwd: "/work".into(),
    };
    let peer = SessionInfo {
        id: acp::SessionId::new("peer"),
        cwd: child.cwd.clone(),
    };
    let source = ResumeSourceData {
        subagent_id: "peer".into(),
        child_session_id: "peer".into(),
        child_cwd: peer.cwd.clone(),
        worktree_path: None,
        snapshot_ref: None,
        subagent_type: "general-purpose".into(),
        persona: None,
        model_id: Some("test-model".into()),
    };
    let mut request = bootstrap_test_request(true);
    request.resume_from = Some("peer".into());
    let config = xai_grok_sampler::SamplerConfig {
        model: "test-model".into(),
        context_window: 128_000,
        ..Default::default()
    };
    let adapter = JsonlStorageAdapter::with_explicit_session_dir(session_dir(&peer));
    adapter
        .init_session(&peer, acp::ModelId::new("test-model"))
        .await
        .unwrap();
    let rows = [
        ConversationItem::system("peer prompt"),
        ConversationItem::user("earlier job"),
        ConversationItem::assistant("peer result"),
    ];
    adapter.replace_chat_history(&peer, &rows).await.unwrap();
    let peer_state = session_dir(&peer).join("tool_state.json");
    std::fs::write(&peer_state, br#"{"todo":"prior"}"#).unwrap();
    adapter
        .write_usage(&peer, &session::usage_file::SessionUsageFile::new("peer"))
        .await
        .unwrap();
    assert!(
        prepare_fork(&request, Some(&source), &ctx, &peer, &config)
            .await
            .unwrap()
            .is_none()
    );
    let fork = prepare_fork(&request, Some(&source), &ctx, &child, &config)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fork.source_session_id, "peer");
    assert!(matches!(fork.projection, Projection::Resume { .. }));
    adapter.replace_chat_history(&peer, &[]).await.unwrap();
    std::fs::write(peer_state, br#"{"todo":"later"}"#).unwrap();
    let dir = session_dir(&child);
    let owner = JsonlStorageAdapter::with_explicit_session_dir(dir.clone());
    owner.open_writer(&child).await.unwrap();
    child_journal::create(&dir, b"contract".to_vec(), Some(fork))
        .await
        .unwrap();
    let out = bootstrap_initial_context(
        &request,
        Some(&source),
        &ctx,
        &child,
        &dir,
        "test-model",
        &config,
        super::resume_window::ResumeWindowPolicy {
            context_window: 128_000,
            auto_compact_threshold_percent: 85,
        },
    )
    .await;
    let BootstrapInitialContext::Ready(initial) = out else {
        panic!("resume aborted")
    };
    assert_eq!(initial.source, InitialContextSource::Resumed);
    assert_eq!(initial.prefix_len, Some(1));
    assert_eq!(initial.conversation[2].text_content(), "peer result");
    let reader = session::SessionTranscriptReader::open(&dir).unwrap();
    assert_eq!(
        reader.bytes("tool_state.json").unwrap(),
        br#"{"todo":"prior"}"#
    );
    assert_eq!(
        owner.read_usage(&child).await.unwrap().unwrap().session_id,
        child.id.to_string()
    );
    assert!(reader.updates().unwrap().is_empty());
    assert_eq!(reader.summary().unwrap().num_chat_messages, rows.len());
    assert_eq!(
        reader.chat_history().unwrap()[1].text_content(),
        "earlier job"
    );
}
#[tokio::test]
async fn bootstrap_in_place_resume_reads_existing_transcript() {
    use crate::session::storage::StorageAdapter;
    use crate::session::storage::jsonl::JsonlStorageAdapter;
    use xai_grok_sampling_types::conversation::ConversationItem;
    let temp = tempfile::TempDir::new().unwrap();
    let child = SessionInfo {
        id: acp::SessionId::new("same-child"),
        cwd: temp.path().to_string_lossy().into_owned(),
    };
    let child_dir = temp.path().join("child-session");
    let storage = JsonlStorageAdapter::with_explicit_session_dir(child_dir.clone());
    storage.init_session(&child, acp::ModelId::new("test-model")).await.unwrap();
    storage
        .append_chat_message(&child, &ConversationItem::system("system"))
        .await
        .unwrap();
    storage
        .append_chat_message(&child, &ConversationItem::user("previous work"))
        .await
        .unwrap();
    let request = bootstrap_test_request(false);
    let source = xai_grok_subagent_resolution::ResumeSourceData {
        subagent_id: "same-child".to_owned(),
        child_session_id: "same-child".to_owned(),
        child_cwd: child.cwd.clone(),
        worktree_path: None,
        snapshot_ref: None,
        subagent_type: "general-purpose".to_owned(),
        persona: None,
        model_id: Some("test-model".to_owned()),
    };
    let out = bootstrap_initial_context(
            &request,
            Some(&source),
            &ctx_with_toggle(HashMap::new()),
            &child,
            &child_dir,
            "test-model",
            &xai_grok_sampler::SamplerConfig {
                model: "test-model".into(),
                base_url: "https://example.test".into(),
                user_id: Some("test-user".into()),
                ..Default::default()
            },
            super::resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(initial) => {
            assert_eq!(initial.source, InitialContextSource::Resumed);
            assert_eq!(initial.conversation.len(), 2);
        }
        BootstrapInitialContext::ResumeAbort(message) => {
            panic!("unexpected abort: {message}")
        }
    }
}
#[tokio::test]
async fn bootstrap_no_fork_is_new() {
    let req = bootstrap_test_request(false);
    let ctx = ctx_with_toggle(HashMap::new());
    let child = SessionInfo {
        id: acp::SessionId::new("child-boot"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_initial_context(
            &req,
            None,
            &ctx,
            &child,
            Path::new("/tmp"),
            "m",
            &xai_grok_sampler::SamplerConfig {
                model: "m".into(),
                base_url: "https://example.test".into(),
                user_id: Some("test-user".into()),
                ..Default::default()
            },
            super::resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::New);
            assert!(ic.conversation.is_empty());
            assert!(ic.copy_error.is_none());
        }
        BootstrapInitialContext::ResumeAbort(m) => panic!("unexpected abort: {m}"),
    }
}
/// Seed the live fixture's journal and exercise the actual admitted fork path,
/// including cold projection after the bootstrap owner exits.
async fn bootstrap_pinned_context(
    request: &SubagentRequest,
    ctx: &mut SubagentSpawnContext,
    child: &SessionInfo,
    model: &str,
    config: &xai_grok_sampler::SamplerConfig,
    window: super::resume_window::ResumeWindowPolicy,
) -> BootstrapInitialContext {
    use crate::session::persistence::{TestGrokHomeGuard, session_dir};
    use crate::session::storage::{JsonlStorageAdapter, StorageAdapter, to_jsonl_bytes};

    let home = tempfile::tempdir().unwrap();
    let _guard = TestGrokHomeGuard::set(home.path());
    if let Some(chat) = &ctx.parent_chat_state {
        let parent = SessionInfo {
            id: acp::SessionId::new("parent"),
            cwd: child.cwd.clone(),
        };
        let adapter = JsonlStorageAdapter::with_explicit_session_dir(session_dir(&parent));
        adapter
            .init_session(&parent, ctx.model_id.clone())
            .await
            .unwrap();
        let items = chat.get_conversation().await;
        adapter.replace_chat_history(&parent, &items).await.unwrap();
        ctx.parent_session_info = Some(parent);
    }
    let mut config = config.clone();
    config.context_window = window.context_window;
    let fork = prepare_fork(request, None, ctx, child, &config)
        .await
        .unwrap();
    let dir = session_dir(child);
    child_journal::create(&dir, b"contract".to_vec(), fork)
        .await
        .unwrap();
    let context =
        bootstrap_initial_context(request, None, ctx, child, &dir, model, &config, window).await;
    if let BootstrapInitialContext::Ready(initial) = &context
        && initial.source == InitialContextSource::Forked
    {
        let reader = session::SessionTranscriptReader::open(&dir).unwrap();
        assert_eq!(
            to_jsonl_bytes(&initial.conversation).unwrap(),
            to_jsonl_bytes(&reader.chat_history().unwrap()).unwrap(),
        );
        assert!(reader.updates().unwrap().is_empty());
    }
    context
}
#[tokio::test]
async fn bootstrap_fork_without_parent_fails_open() {
    let req = bootstrap_test_request(true);
    let mut ctx = ctx_with_toggle(HashMap::new());
    ctx.parent_chat_state = None;
    ctx.parent_session_info = None;
    let child = SessionInfo {
        id: acp::SessionId::new("child-boot2"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_pinned_context(
            &req,
            &mut ctx,
            &child,
            "m",
            &xai_grok_sampler::SamplerConfig {
                model: "m".into(),
                base_url: "https://example.test".into(),
                user_id: Some("test-user".into()),
                ..Default::default()
            },
            super::resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::New);
            assert!(ic.copy_error.is_some());
        }
        BootstrapInitialContext::ResumeAbort(m) => {
            panic!("fork must fail open, not abort: {m}")
        }
    }
}
#[tokio::test]
async fn bootstrap_fork_live_parent_chat_state_is_forked_with_marker() {
    use xai_grok_sampling_types::conversation::ConversationItem;
    const MARKER: &str = "UNIQUE_LIVE_FORK_MARKER_xyz789";
    let req = bootstrap_test_request(true);
    let mut ctx = ctx_with_toggle(HashMap::new());
    let chat = spawn_test_parent_chat_state("grok-4.5");
    chat.replace_conversation(
        vec![
            ConversationItem::system("parent system"),
            ConversationItem::user(format!("{MARKER} implement multi-repo fix")),
            ConversationItem::assistant("noted the multi-repo work"),
        ],
    );
    ctx.parent_chat_state = Some(chat);
    ctx.parent_session_info = None;
    let child = SessionInfo {
        id: acp::SessionId::new("child-boot-live"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_pinned_context(
            &req,
            &mut ctx,
            &child,
            "m",
            &xai_grok_sampler::SamplerConfig {
                model: "m".into(),
                base_url: "https://example.test".into(),
                user_id: Some("test-user".into()),
                ..Default::default()
            },
            super::resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::Forked);
            assert!(ic.copy_error.is_none());
            assert!(
                    ic.verbatim_fork,
                    "small complete-tail parent must mirror verbatim"
                );
            assert_eq!(ic.conversation.len(), 3);
            assert_eq!(ic.prefix_len, Some(3));
            assert!(matches!(
                    ic.conversation.first(),
                    Some(ConversationItem::System(_))
                ));
            assert!(matches!(
                    ic.conversation.get(1),
                    Some(ConversationItem::User(_))
                ));
            assert!(matches!(
                    ic.conversation.get(2),
                    Some(ConversationItem::Assistant(_))
                ));
            let text: String = ic
                .conversation
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::User(u) => {
                        Some(
                            u
                                .content
                                .iter()
                                .filter_map(|p| match p {
                                    xai_grok_sampling_types::conversation::ContentPart::Text {
                                        text,
                                    } => Some(text.as_ref()),
                                    _ => None,
                                })
                                .collect::<String>(),
                        )
                    }
                    _ => None,
                })
                .collect();
            assert!(
                    text.contains(MARKER),
                    "live parent marker must appear verbatim: {text}"
                );
            assert!(
                    !text.contains("<background_context>"),
                    "verbatim mirror must NOT wrap items in a background_context blob: {text}"
                );
        }
        BootstrapInitialContext::ResumeAbort(m) => panic!("unexpected abort: {m}"),
    }
}
/// F7 (item 9, MA-1.4, red-first): a cross-model fork child must receive
/// the plaintext `<forked_context>` digest — never raw parent items. A
/// parent assistant item stamped with model-A provenance and a raw Codex
/// payload must not cross into a model-B child's initial context.
#[tokio::test]
async fn bootstrap_fork_cross_model_child_gets_digest_not_raw_items() {
    use xai_grok_sampling_types::conversation::{
        BackendToolCallItem, BackendToolKind, CodexRawInputItem, ConversationItem,
    };
    const MARKER: &str = "UNIQUE_CROSS_MODEL_PARENT_MARKER_abc123";
    let req = bootstrap_test_request(true);
    let mut ctx = ctx_with_toggle(HashMap::new());
    let chat = spawn_test_parent_chat_state("model-a");
    chat.replace_conversation(vec![
        ConversationItem::system("parent system"),
        ConversationItem::user("find the regression"),
        ConversationItem::assistant_with_model(
            format!("{MARKER} the regression is in unescape()"),
            "model-a",
        ),
        ConversationItem::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                source_affinity: None,
                id: "raw-1".to_string(),
                raw: serde_json::json!({
                    "type": "compaction",
                    "encrypted_content": "SECRET_ENCRYPTED_BLOB"
                }),
                cross_provider_fallback: None,
                mint_tag: None,
            }),
        }),
        ConversationItem::assistant_with_model("done investigating; no further notes", "model-a"),
    ]);
    ctx.parent_chat_state = Some(chat);
    ctx.parent_session_info = None;
    let child = SessionInfo {
        id: acp::SessionId::new("child-boot-xmodel"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_pinned_context(
            &req,
            &mut ctx,
            &child,
            "model-b",
            &xai_grok_sampler::SamplerConfig {
                model: "model-b".into(),
                base_url: "https://example.test".into(),
                user_id: Some("test-user".into()),
                ..Default::default()
            },
            super::resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::Forked);
            assert!(
                    !ic.verbatim_fork,
                    "cross-model fork must not mirror raw parent items"
                );
            assert_eq!(ic.conversation.len(), 2);
            assert!(matches!(ic.conversation[0], ConversationItem::System(_)));
            assert!(matches!(ic.conversation[1], ConversationItem::User(_)));
            // Raw parent items never cross the model boundary.
            assert!(
                    !ic.conversation.iter().any(|item| {
                        matches!(item, ConversationItem::Assistant(a)
                            if a.model_id.as_deref() == Some("model-a"))
                            || matches!(item, ConversationItem::BackendToolCall(_))
                    }),
                    "raw parent assistant/backend items crossed into the cross-model child"
                );
            let user_text = match &ic.conversation[1] {
                ConversationItem::User(u) => u
                    .content
                    .iter()
                    .filter_map(|p| match p {
                        xai_grok_sampling_types::conversation::ContentPart::Text { text } => {
                            Some(text.as_ref())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                other => panic!("expected user digest, got {other:?}"),
            };
            assert!(
                    user_text.starts_with("<forked_context>"),
                    "digest open tag missing: {user_text}"
                );
            assert!(user_text.ends_with("</forked_context>"));
            assert!(
                    !user_text.contains("SECRET_ENCRYPTED_BLOB"),
                    "encrypted raw payload leaked into the cross-model digest"
                );
        }
        BootstrapInitialContext::ResumeAbort(m) => panic!("unexpected abort: {m}"),
    }
}
/// F7 (item 9, MA-1.4): a same-model fork keeps today's verbatim behavior
/// (raw items copied byte-for-byte on a complete tail) — pinned so the
/// cross-model split cannot drift onto same-model forks.
#[tokio::test]
async fn bootstrap_fork_same_model_child_gets_verbatim_mirror() {
    use xai_grok_sampling_types::conversation::ConversationItem;
    const MARKER: &str = "UNIQUE_SAME_MODEL_PARENT_MARKER_def456";
    let req = bootstrap_test_request(true);
    let mut ctx = ctx_with_toggle(HashMap::new());
    let chat = spawn_test_parent_chat_state("model-x");
    chat.replace_conversation(vec![
        ConversationItem::system("parent system"),
        ConversationItem::user(format!("{MARKER} implement multi-repo fix")),
        ConversationItem::assistant_with_model("noted the multi-repo work", "model-x"),
    ]);
    ctx.parent_chat_state = Some(chat);
    ctx.parent_session_info = None;
    let child = SessionInfo {
        id: acp::SessionId::new("child-boot-samemodel"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_pinned_context(
            &req,
            &mut ctx,
            &child,
            "model-x",
            &xai_grok_sampler::SamplerConfig {
                model: "model-x".into(),
                base_url: "https://example.test".into(),
                user_id: Some("test-user".into()),
                ..Default::default()
            },
            super::resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::Forked);
            assert!(
                    ic.verbatim_fork,
                    "same-model fork must mirror verbatim"
                );
            assert_eq!(ic.conversation.len(), 3);
            assert_eq!(ic.prefix_len, Some(3));
            assert!(matches!(
                    &ic.conversation[2],
                    ConversationItem::Assistant(a) if a.model_id.as_deref() == Some("model-x")
                ));
        }
        BootstrapInitialContext::ResumeAbort(m) => panic!("unexpected abort: {m}"),
    }
}
#[tokio::test]
async fn copy_session_data_preserves_parent_chat_history() {
    use crate::sampling::ConversationItem;
    use crate::session::storage::StorageAdapter;
    use crate::session::storage::jsonl::JsonlStorageAdapter;
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    let adapter = JsonlStorageAdapter::with_root(root.to_path_buf());
    let parent_info = SessionInfo {
        id: acp::SessionId::new("parent-fork-test"),
        cwd: "/workspace".to_string(),
    };
    adapter.init_session(&parent_info, acp::ModelId::new("test-model")).await.unwrap();
    adapter
        .append_chat_message(&parent_info, &ConversationItem::user("What files?"))
        .await
        .unwrap();
    adapter
        .append_chat_message(&parent_info, &ConversationItem::assistant("listed"))
        .await
        .unwrap();
    let child_info = SessionInfo {
        id: acp::SessionId::new("child-fork-test"),
        cwd: "/workspace".to_string(),
    };
    let result = adapter
        .copy_session_data_sync(
            &parent_info,
            &child_info,
            crate::session::storage::CopySessionOptions {
                parent_session_id: Some("parent-fork-test".to_string()),
                new_model_id: Some("test-model".to_string()),
                session_kind: Some("subagent_fork".to_string()),
                fork_context_source: Some("forked".to_string()),
                copy_plan_state: false,
                copy_plan_mode_state: false,
                copy_signals: false,
                copy_usage: false,
                copy_tool_state: false,
                fork_filter: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(result.chat_messages_copied > 0, "should copy chat history");
    let child_data = adapter.load_session(&child_info).await.unwrap();
    assert_eq!(
            child_data.summary.session_kind.as_deref(),
            Some("subagent_fork")
        );
    assert_eq!(
            child_data.summary.fork_context_source.as_deref(),
            Some("forked")
        );
    assert_eq!(
            child_data.summary.parent_session_id.as_deref(),
            Some("parent-fork-test")
        );
    assert!(
            !child_data.chat_history.is_empty(),
            "child should have inherited parent chat history"
        );
}
fn make_validation_ctx(toggle: HashMap<String, bool>) -> SubagentValidationContext {
    SubagentValidationContext {
        parent_cwd: PathBuf::from("/tmp"),
        subagent_toggle: toggle,
        ..Default::default()
    }
}
#[test]
fn validate_subagent_type_returns_ok_for_known_enabled_agent() {
    let ctx = make_validation_ctx(HashMap::new());
    let outcome = validate_subagent_type("explore", &ctx);
    assert!(
            matches!(outcome, SubagentValidateTypeOutcome::Ok),
            "expected Ok, got {outcome:?}",
        );
}
#[test]
fn validate_subagent_type_returns_unknown_for_invented_type() {
    let ctx = make_validation_ctx(HashMap::new());
    let outcome = validate_subagent_type("totally-invented-agent-name", &ctx);
    match outcome {
        SubagentValidateTypeOutcome::Unknown { available } => {
            for expected in ["general-purpose", "explore", "plan"] {
                assert!(
                        available.iter().any(|n| n == expected),
                        "available list must include built-in {expected:?}: {available:?}",
                    );
            }
            let mut sorted = available.clone();
            sorted.sort();
            assert_eq!(available, sorted, "available must be sorted");
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
}
#[test]
fn validate_subagent_type_returns_disabled_when_toggled_off() {
    let toggle = HashMap::from([("explore".to_string(), false)]);
    let ctx = make_validation_ctx(toggle);
    let outcome = validate_subagent_type("explore", &ctx);
    assert!(
            matches!(outcome, SubagentValidateTypeOutcome::Disabled),
            "expected Disabled, got {outcome:?}",
        );
}
#[test]
fn validate_subagent_type_returns_not_allowed_when_outside_allow_list() {
    let mut ctx = make_validation_ctx(HashMap::new());
    ctx.allowed_subagent_types = Some(vec!["plan".to_string()]);
    let outcome = validate_subagent_type("explore", &ctx);
    match outcome {
        SubagentValidateTypeOutcome::NotAllowed { allowed } => {
            assert_eq!(allowed, vec!["plan".to_string()]);
        }
        other => panic!("expected NotAllowed, got {other:?}"),
    }
}
#[test]
fn validate_subagent_type_allow_list_is_case_insensitive() {
    for (requested, allowed) in [
        ("explore", vec!["EXPLORE".to_string()]),
        ("EXPLORE", vec!["explore".to_string()]),
        ("Explore", vec!["eXpLoRe".to_string()]),
        ("explore", vec!["plan".to_string(), "EXPLORE".to_string()]),
    ] {
        let mut ctx = make_validation_ctx(HashMap::new());
        ctx.cli_agent_names = vec![requested.to_string()];
        ctx.allowed_subagent_types = Some(allowed.clone());
        assert!(
                matches!(
                    validate_subagent_type(requested, &ctx),
                    SubagentValidateTypeOutcome::Ok,
                ),
                "{requested:?} should be permitted by allow-list {allowed:?}",
            );
    }
}
#[test]
fn validate_subagent_type_unknown_includes_cli_agents_in_available() {
    let mut ctx = make_validation_ctx(HashMap::new());
    ctx.cli_agent_names = vec!["user-defined-agent".to_string()];
    match validate_subagent_type("invented", &ctx) {
        SubagentValidateTypeOutcome::Unknown { available } => {
            assert!(
                    available.iter().any(|n| n == "user-defined-agent"),
                    "cli agent name missing from available list: {available:?}",
                );
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
}
#[test]
fn validate_subagent_type_unknown_dedupes_cli_against_builtins() {
    let mut ctx = make_validation_ctx(HashMap::new());
    ctx.cli_agent_names = vec!["explore".to_string()];
    match validate_subagent_type("invented", &ctx) {
        SubagentValidateTypeOutcome::Unknown { available } => {
            let count = available.iter().filter(|n| n.as_str() == "explore").count();
            assert_eq!(count, 1, "explore must appear once: {available:?}");
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
}
#[test]
fn validate_subagent_type_unknown_omits_disabled_types_from_available_list() {
    let toggle = HashMap::from([("explore".to_string(), false)]);
    let ctx = make_validation_ctx(toggle);
    match validate_subagent_type("explor", &ctx) {
        SubagentValidateTypeOutcome::Unknown { available } => {
            assert!(
                    !available.iter().any(|n| n == "explore"),
                    "disabled type must not appear in available: {available:?}",
                );
            assert!(
                    available.iter().any(|n| n == "general-purpose"),
                    "non-disabled built-ins must still appear: {available:?}",
                );
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
}
#[test]
fn validate_subagent_type_accepts_plugin_types_and_lists_them_when_unknown() {
    use xai_grok_agent::plugins::SharedPluginRegistryHandle;
    use xai_grok_agent::plugins::discovery::DiscoveryConfig;
    let workdir = tempfile::tempdir().expect("workdir");
    let plugin_dir = workdir.path().join("demo-plugin");
    std::fs::create_dir_all(plugin_dir.join("agents")).expect("plugin agents dir");
    std::fs::write(plugin_dir.join("plugin.json"), r#"{"name":"demo-plugin"}"#)
        .expect("plugin manifest");
    std::fs::write(
            plugin_dir.join("agents").join("reviewer.md"),
            "---\nname: reviewer\ndescription: Reviews diffs.\n---\n\nReview the diff.\n",
        )
        .expect("plugin agent");
    let registry = SharedPluginRegistryHandle::new(None, Vec::new())
        .build_for_cwd(
            workdir.path(),
            &DiscoveryConfig {
                cli_plugin_dirs: Vec::new(),
                config_paths: Vec::new(),
                disabled: Vec::new(),
                enabled: Vec::new(),
            },
            &[plugin_dir],
            false,
        );
    let ctx = SubagentValidationContext {
        parent_cwd: workdir.path().to_path_buf(),
        plugin_registry: registry,
        ..Default::default()
    };
    assert!(matches!(
            validate_subagent_type("demo-plugin:reviewer", &ctx),
            SubagentValidateTypeOutcome::Ok,
        ));
    match validate_subagent_type("demo-plugin:invented", &ctx) {
        SubagentValidateTypeOutcome::Unknown { available } => {
            assert!(
                    available.iter().any(|n| n == "demo-plugin:reviewer"),
                    "plugin type missing from available list: {available:?}",
                );
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
}
#[test]
fn validate_subagent_type_recognizes_cli_agent_by_name() {
    let mut ctx = make_validation_ctx(HashMap::new());
    ctx.cli_agent_names = vec!["user-defined".to_string()];
    assert!(matches!(
            validate_subagent_type("user-defined", &ctx),
            SubagentValidateTypeOutcome::Ok,
        ));
}
#[test]
fn summarize_tool_config_uses_name_override_and_strips_namespace() {
    use xai_grok_tools::registry::types::{ToolConfig, ToolServerConfig};
    use xai_grok_tools::types::tool::ToolKind;
    let mut read = ToolConfig::from_id("GrokBuild:read_file");
    read.kind = Some(ToolKind::Read);
    let mut read_dup = ToolConfig::from_id("Codex:read_file");
    read_dup.kind = Some(ToolKind::Read);
    read_dup.name_override = Some("codex_read".to_string());
    let mut grep = ToolConfig::from_id("OpenCode:grep");
    grep.kind = Some(ToolKind::Search);
    grep.name_override = Some("alt_grep".to_string());
    let mcp = ToolConfig::from_id("MCP:custom");
    let config = ToolServerConfig {
        tools: vec![read, read_dup, grep, mcp],
        behavior_preset: None,
    };
    let summary = summarize_tool_config(&config);
    assert_eq!(
            summary.tool_names.get(&ToolKind::Read).unwrap(),
            "read_file"
        );
    assert_eq!(
            summary.tool_names.get(&ToolKind::Search).unwrap(),
            "alt_grep"
        );
    assert!(summary.can_read && summary.can_search && !summary.can_execute);
    assert_eq!(summary.tool_names.len(), 2);
}
#[test]
fn describe_subagent_type_unknown_returns_sorted_available() {
    let ctx = ctx_with_toggle(HashMap::new());
    match describe_subagent_type("totally-invented-type", None, &ctx) {
        SubagentDescribeOutcome::Unknown { available } => {
            let mut sorted = available.clone();
            sorted.sort();
            assert_eq!(available, sorted, "available must be sorted");
            assert!(available.iter().any(|n| n == "general-purpose"));
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
}
/// Regression guard for the DEFAULT grok-build host, the primary `/goal` host. There the only `general-purpose` tool that edits files is `search_replace` (`ToolKind::Edit`).
/// The `write` tool (`ToolKind::Write`) is only injected later, so the pre-injection describe probe never lists it. The planner gate must therefore key on the Edit capability.
#[test]
fn describe_default_host_general_purpose_has_edit_not_write() {
    use xai_grok_tools::types::tool::ToolKind;
    let ctx = ctx_with_toggle(HashMap::new());
    let SubagentDescribeOutcome::Ok(summary) = describe_subagent_type(
        "general-purpose",
        None,
        &ctx,
    ) else {
        panic!("expected Ok for default-host general-purpose");
    };
    assert!(summary.can_read, "default host reads (read_file)");
    assert!(
            summary.tool_names.contains_key(&ToolKind::Edit),
            "default host's file-mutator is search_replace (Edit): {:?}",
            summary.tool_names,
        );
    assert!(
            !summary.tool_names.contains_key(&ToolKind::Write),
            "the injection-only `write` tool must NOT be in the pre-injection probe",
        );
}
/// An `agent_type` that does not resolve to a harness `AgentDefinition` reports `Unknown`.
/// The `/goal` resolver maps that to a `ToolsetUnknown` fail-open to the session harness.
#[test]
fn goal_harness_override_unresolvable_returns_unknown() {
    let ctx = ctx_with_toggle(HashMap::new());
    match describe_subagent_type(
        "general-purpose",
        Some("totally-bogus-harness"),
        &ctx,
    ) {
        SubagentDescribeOutcome::Unknown { .. } => {}
        other => {
            panic!("an unresolvable harness override must fail open as Unknown: {other:?}")
        }
    }
}
/// The model fallback only fires for a strict harness.
/// A custom profile running a stock/vision model leaves subagents on the default harness, so they keep native image input.
#[test]
fn subagent_keeps_default_flavor_when_parent_model_is_non_strict() {
    use xai_grok_agent::config::BuiltinAgentName;
    let mut ctx = ctx_with_toggle(HashMap::new());
    ctx.parent_agent_name = Some("ai-oncall-bot".to_string());
    ctx.parent_model_agent_type = Some(
        BuiltinAgentName::GrokBuildPlan.as_ref().to_string(),
    );
    let mut def = resolve_agent_definition("general-purpose", &ctx).expect("resolves");
    resolve_subagent_toolset("general-purpose", None, &ctx, &mut def);
    assert!(
            !crate::session::is_cursor_user_template(&def.user_message_template),
            "a non-strict parent model must leave subagents on the default harness",
        );
}
fn test_gcs_context(ctx: &SubagentSpawnContext) -> GcsUploadContext {
    GcsUploadContext {
        bucket_url: None,
        upload_method: None,
        model_id: None,
        cwd: None,
        isolation_mode: None,
        capability_mode: None,
        reasoning_effort: None,
        role_name: None,
        parent_prompt_id: None,
        depth: 0,
        auth_manager: ctx.auth_manager.clone(),
    }
}
#[tokio::test]
async fn cancel_pending_shell_child_presents_one_cancelled_finish() {
    let mut ctx = ctx_with_toggle(HashMap::new());
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    ctx.parent_cmd_tx = Some(parent_cmd_tx);
    let (child_cmd_tx, mut child_cmd_rx) = mpsc::unbounded_channel();
    let (gateway, mut gateway_rx) = test_gateway_with_receiver();
    let request = auto_wake_test_request("promote-cancel");
    let meta_dir = tempfile::tempdir().expect("meta dir");
    let result = cancel_pending_shell_child(
            &child_cmd_tx,
            SessionThread::from_handle(std::thread::spawn(|| {})),
            &ctx.workspace_ops,
            &request.id,
            &acp::SessionId::new(request.id.clone()),
            meta_dir.path(),
            None,
            false,
            42,
            &test_gcs_context(&ctx),
            UNPROMOTED_SESSION_THREAD_EXIT_TIMEOUT,
            UnpromotedChildDisposition::Cancelled,
            true,
            &ShellCompletionData::default(),
        )
        .await;
    assert!(matches!(child_cmd_rx.try_recv(), Ok(SessionCommand::Cancel(_))));
    assert!(matches!(
            child_cmd_rx.try_recv(),
            Ok(SessionCommand::Shutdown(_))
        ));
    assert!(result.cancelled);
    assert!(!result.success);
    let completion_data = ShellCompletionData::from_context(
        &ctx,
        xai_message_delivery_core::AttemptId::mint(1),
        None,
    );
    completion_data.mark_spawned_notification_emitted();
    let completion = ChildCompletion {
        snapshot: test_snapshot(&request, &result),
        request,
        result,
        completion_data,
        disposition: CompletionDisposition {
            foreground_delivered: false,
            backgrounded: false,
            waiter_delivered: false,
            explicitly_killed: false,
            should_surface: false,
        },
    };
    let will_wake = will_wake_for(&completion);
    present_child_completion(completion, &gateway, will_wake);
    let mut persisted = 0;
    while let Ok(command) = parent_cmd_rx.try_recv() {
        if matches!(
                command,
                SessionCommand::XaiSessionNotification {
                    notification: SessionNotification {
                        update: SessionUpdate::SubagentFinished { status, .. },
                        ..
                    }
                } if status == "cancelled"
            ) {
            persisted += 1;
        }
    }
    assert_eq!(persisted, 1);
    let mut live = 0;
    while let Ok(message) = gateway_rx.try_recv() {
        if matches!(
                message,
                xai_acp_lib::AcpClientMessage::ExtNotification(args)
                    if args.request.params.get().contains("\"status\":\"cancelled\"")
            ) {
            live += 1;
        }
    }
    assert_eq!(live, 1);
}
async fn run_promote_cancel_with_worktree(
    worktree: &Path,
    worktree_freshly_created: bool,
) {
    let ctx = ctx_with_toggle(HashMap::new());
    let (child_cmd_tx, mut child_cmd_rx) = mpsc::unbounded_channel();
    let meta_dir = tempfile::tempdir().expect("meta dir");
    let result = cancel_pending_shell_child(
            &child_cmd_tx,
            SessionThread::from_handle(std::thread::spawn(|| {})),
            &ctx.workspace_ops,
            "worktree-cancel",
            &acp::SessionId::new("worktree-cancel"),
            meta_dir.path(),
            Some(worktree),
            worktree_freshly_created,
            42,
            &test_gcs_context(&ctx),
            UNPROMOTED_SESSION_THREAD_EXIT_TIMEOUT,
            UnpromotedChildDisposition::Cancelled,
            true,
            &ShellCompletionData::default(),
        )
        .await;
    assert!(matches!(child_cmd_rx.try_recv(), Ok(SessionCommand::Cancel(_))));
    assert!(matches!(
            child_cmd_rx.try_recv(),
            Ok(SessionCommand::Shutdown(_))
        ));
    assert!(result.cancelled);
}
/// A pending cancel removes a freshly-created worktree but preserves a resumed child worktree owned by its source.
#[tokio::test]
async fn cancel_pending_at_promote_removes_fresh_worktree_preserves_resumed() {
    xai_test_utils::require_git!();
    use xai_test_utils::git::{git_commit_all, init_git_repo};
    let temp = tempfile::TempDir::new().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    init_git_repo(&repo);
    std::fs::write(repo.join("tracked.txt"), "original").unwrap();
    git_commit_all(&repo, "initial");
    let fresh = temp.path().join("subagent-fresh");
    xai_fast_worktree::WorktreeBuilder::new(&repo, &fresh)
        .standalone(true)
        .create()
        .unwrap();
    assert!(fresh.exists());
    run_promote_cancel_with_worktree(&fresh, true).await;
    assert!(
            !fresh.exists(),
            "freshly-created worktree must be removed on pending-kill"
        );
    let resumed = temp.path().join("subagent-resumed");
    xai_fast_worktree::WorktreeBuilder::new(&repo, &resumed)
        .standalone(true)
        .create()
        .unwrap();
    std::fs::write(resumed.join("tracked.txt"), "source edit").unwrap();
    assert!(resumed.exists());
    run_promote_cancel_with_worktree(&resumed, false).await;
    assert!(
            resumed.exists(),
            "resumed subagent's reused worktree must be preserved (source owns it)"
        );
    assert_eq!(
            std::fs::read_to_string(resumed.join("tracked.txt")).unwrap(),
            "source edit",
            "the source's working state must be left untouched"
        );
}
fn running_meta_json(id: &str) -> String {
    format!(
            r#"{{
                "subagent_id": "{id}",
                "parent_session_id": "test-parent",
                "child_session_id": "{id}",
                "subagent_type": "explore",
                "description": "",
                "prompt": "",
                "status": "running",
                "started_at": "2026-01-01T00:00:00Z"
            }}"#
        )
}
#[tokio::test]
async fn unproven_thread_exit_preserves_fresh_worktree() {
    let ctx = ctx_with_toggle(HashMap::new());
    let (child_cmd_tx, mut child_cmd_rx) = mpsc::unbounded_channel();
    let meta_dir = tempfile::tempdir().expect("meta dir");
    std::fs::write(meta_dir.path().join("meta.json"), running_meta_json("unproven-exit"))
        .expect("write running meta");
    let worktree = tempfile::tempdir().expect("worktree");
    let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
    let thread = SessionThread::from_handle(
        std::thread::spawn(move || {
            let _ = hold_rx.recv();
        }),
    );
    let result = cancel_pending_shell_child(
            &child_cmd_tx,
            thread,
            &ctx.workspace_ops,
            "unproven-exit",
            &acp::SessionId::new("unproven-exit"),
            meta_dir.path(),
            Some(worktree.path()),
            true,
            42,
            &test_gcs_context(&ctx),
            std::time::Duration::ZERO,
            UnpromotedChildDisposition::Cancelled,
            true,
            &ShellCompletionData::default(),
        )
        .await;
    assert!(matches!(child_cmd_rx.try_recv(), Ok(SessionCommand::Cancel(_))));
    assert!(matches!(
            child_cmd_rx.try_recv(),
            Ok(SessionCommand::Shutdown(_))
        ));
    assert!(result.is_indeterminate());
    assert!(
            worktree.path().exists(),
            "worktree must stay when actor exit is not proven"
        );
    let meta: SubagentMeta = serde_json::from_str(
            &std::fs::read_to_string(meta_dir.path().join("meta.json"))
                .expect("read meta"),
        )
        .expect("parse meta");
    assert_eq!(meta.status, "running");
    assert!(meta.completed_at.is_none());
    drop(hold_tx);
}
#[tokio::test]
async fn startup_admission_timeout_is_failed_not_cancelled() {
    let mut ctx = ctx_with_toggle(HashMap::new());
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    ctx.parent_cmd_tx = Some(parent_cmd_tx);
    let (child_cmd_tx, mut child_cmd_rx) = mpsc::unbounded_channel();
    let (gateway, mut gateway_rx) = test_gateway_with_receiver();
    let request = auto_wake_test_request("promote-timeout");
    let meta_dir = tempfile::tempdir().expect("meta dir");
    std::fs::write(meta_dir.path().join("meta.json"), running_meta_json(&request.id))
        .expect("write running meta");
    let result = cancel_pending_shell_child(
            &child_cmd_tx,
            SessionThread::from_handle(std::thread::spawn(|| {})),
            &ctx.workspace_ops,
            &request.id,
            &acp::SessionId::new(request.id.clone()),
            meta_dir.path(),
            None,
            false,
            42,
            &test_gcs_context(&ctx),
            UNPROMOTED_SESSION_THREAD_EXIT_TIMEOUT,
            UnpromotedChildDisposition::AdmissionTimedOut,
            true,
            &ShellCompletionData::default(),
        )
        .await;
    assert!(matches!(child_cmd_rx.try_recv(), Ok(SessionCommand::Cancel(_))));
    assert!(matches!(
            child_cmd_rx.try_recv(),
            Ok(SessionCommand::Shutdown(_))
        ));
    assert!(!result.cancelled);
    assert!(!result.success);
    assert_eq!(result.status(), "failed");
    assert_eq!(
            result.error.as_deref(),
            Some("Subagent initial prompt was not admitted before the deadline")
        );
    let meta: SubagentMeta = serde_json::from_str(
            &std::fs::read_to_string(meta_dir.path().join("meta.json"))
                .expect("read meta"),
        )
        .expect("parse meta");
    assert_eq!(meta.status, "failed");
    let completion_data = ShellCompletionData::from_context(
        &ctx,
        xai_message_delivery_core::AttemptId::mint(1),
        None,
    );
    completion_data.mark_spawned_notification_emitted();
    let completion = ChildCompletion {
        snapshot: test_snapshot(&request, &result),
        request,
        result,
        completion_data,
        disposition: CompletionDisposition {
            foreground_delivered: false,
            backgrounded: false,
            waiter_delivered: false,
            explicitly_killed: false,
            should_surface: false,
        },
    };
    let will_wake = will_wake_for(&completion);
    present_child_completion(completion, &gateway, will_wake);
    let mut persisted = 0;
    while let Ok(command) = parent_cmd_rx.try_recv() {
        if matches!(
                command,
                SessionCommand::XaiSessionNotification {
                    notification: SessionNotification {
                        update: SessionUpdate::SubagentFinished { status, .. },
                        ..
                    }
                } if status == "failed"
            ) {
            persisted += 1;
        }
    }
    assert_eq!(persisted, 1);
    let mut live = 0;
    while let Ok(message) = gateway_rx.try_recv() {
        if matches!(
                message,
                xai_acp_lib::AcpClientMessage::ExtNotification(args)
                    if args.request.params.get().contains("\"status\":\"failed\"")
            ) {
            live += 1;
        }
    }
    assert_eq!(live, 1);
}
fn test_model_entry(model_id: &str) -> crate::agent::config::ModelEntry {
    crate::agent::config::ModelEntry {
        info: crate::agent::config::ModelInfo {
            model: model_id.to_string(),
            // First-party xAI route by default: the P1 fail-closed credential
            // guard rejects credentialless custom-endpoint models, so a generic
            // catalog test entry must look like a first-party route. Tests that
            // exercise the BYOK/custom path set a non-xAI base_url explicitly.
            base_url: "https://api.x.ai/v1".to_string(),
            context_window: std::num::NonZeroU64::new(256_000).unwrap(),
            ..Default::default()
        },
        mtls_cert_dir: None,
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
    }
}
fn byok_model_entry(model_id: &str) -> crate::agent::config::ModelEntry {
    crate::agent::config::ModelEntry {
        api_key: Some("byok-key".to_string()),
        ..test_model_entry(model_id)
    }
}
#[test]
fn subagent_auth_type_rule() {
    use crate::agent::auth_method::{CACHED_TOKEN_AUTH_METHOD_ID, XAI_API_KEY_METHOD_ID};
    use xai_chat_state::AuthType;
    let session = acp::AuthMethodId::new(CACHED_TOKEN_AUTH_METHOD_ID);
    let api_key = acp::AuthMethodId::new(XAI_API_KEY_METHOD_ID);
    let byok = byok_model_entry("grok-byok");
    let plain = test_model_entry("grok-plain");
    assert_eq!(
            super::subagent_auth_type(Some(&byok), &session),
            AuthType::ApiKey
        );
    assert_eq!(
            super::subagent_auth_type(Some(&byok), &api_key),
            AuthType::ApiKey
        );
    assert_eq!(
            super::subagent_auth_type(Some(&plain), &session),
            AuthType::SessionToken,
        );
    assert_eq!(
            super::subagent_auth_type(Some(&plain), &api_key),
            AuthType::ApiKey
        );
    assert_eq!(
            super::subagent_auth_type(None, &session),
            AuthType::SessionToken
        );
    assert_eq!(super::subagent_auth_type(None, &api_key), AuthType::ApiKey);
}
const SELECTABLE_TOOL: ModelOverrideProvenance = ModelOverrideProvenance::Tool {
    selection: TaskModelSelection::Selectable,
};
#[test]
fn fresh_tool_model_accepts_visible_key_and_internal_id() {
    let mut models = indexmap::IndexMap::new();
    models.insert("grok-3".to_string(), test_model_entry("grok-3-2025-02-15"));
    assert!(
            admit_explicit_tool_model(
                "grok-3",
                TaskModelSelection::Selectable,
                &models,
                false,
            )
            .is_ok(),
            "key lookup should succeed"
        );
    assert!(
            admit_explicit_tool_model(
                "grok-3-2025-02-15",
                TaskModelSelection::Selectable,
                &models,
                false,
            )
            .is_ok(),
            "info().model lookup should succeed"
        );
    assert_eq!(
            admit_explicit_tool_model("grok-3", TaskModelSelection::Inherited, &models, false),
            Err(TaskModelAdmissionError::HiddenSelection),
        );
}
#[test]
fn fresh_tool_model_rejects_unavailable_exact_key_over_visible_slug_collision() {
    let mut models = indexmap::IndexMap::new();
    models.insert("visible-alias".to_string(), test_model_entry("collision"));
    let mut unavailable_exact = test_model_entry("hidden-internal");
    unavailable_exact.info.hidden = true;
    models.insert("collision".to_string(), unavailable_exact);
    assert_eq!(
            admit_explicit_tool_model(
                "collision",
                TaskModelSelection::Selectable,
                &models,
                false,
            ),
            Err(TaskModelAdmissionError::Unavailable(
                "Unknown Task.model slug 'collision'. Valid model slugs: visible-alias. \
                 Omit `model` to inherit the parent model."
                    .to_string()
            )),
            "validation must inspect the unavailable exact-key entry selected by execution"
        );
}
#[test]
fn fresh_tool_model_rejects_unavailable_first_slug_collision() {
    let mut models = indexmap::IndexMap::new();
    let mut unavailable_first = test_model_entry("shared-routing-slug");
    unavailable_first.info.user_selectable = false;
    models.insert("blocked-first".to_string(), unavailable_first);
    models.insert("visible-second".to_string(), test_model_entry("shared-routing-slug"));
    assert_eq!(
            admit_explicit_tool_model(
                "shared-routing-slug",
                TaskModelSelection::Selectable,
                &models,
                false,
            ),
            Err(TaskModelAdmissionError::Unavailable(
                "Unknown Task.model slug 'shared-routing-slug'. Valid model slugs: \
                 visible-second. Omit `model` to inherit the parent model."
                    .to_string()
            )),
            "validation must inspect the first routing-slug entry selected by execution"
        );
}
#[test]
fn fresh_tool_model_rejects_unknown_and_nonavailable_entries() {
    let mut models = indexmap::IndexMap::new();
    models.insert("zeta".to_string(), test_model_entry("zeta-internal"));
    let mut hidden = test_model_entry("hidden-internal");
    hidden.info.hidden = true;
    models.insert("hidden".to_string(), hidden);
    let mut not_selectable = test_model_entry("disabled-internal");
    not_selectable.info.user_selectable = false;
    models.insert("disabled".to_string(), not_selectable);
    let mut oauth_only = test_model_entry("oauth-only-internal");
    oauth_only.info.supported_in_api = false;
    models.insert("oauth-only".to_string(), oauth_only);
    models.insert("alpha".to_string(), test_model_entry("alpha-internal"));
    for requested in [
        "stale-model",
        "hidden",
        "hidden-internal",
        "disabled",
        "disabled-internal",
        "oauth-only",
        "oauth-only-internal",
    ] {
        let error = admit_explicit_tool_model(
                requested,
                TaskModelSelection::Selectable,
                &models,
                false,
            )
            .unwrap_err();
        assert_eq!(
                error,
                TaskModelAdmissionError::Unavailable(format!(
                    "Unknown Task.model slug '{requested}'. Valid model slugs: alpha, zeta. \
                     Omit `model` to inherit the parent model."
                ))
            );
    }
    assert!(
            admit_explicit_tool_model(
                "oauth-only",
                TaskModelSelection::Selectable,
                &models,
                true,
            )
            .is_ok(),
            "OAuth-only model should resolve for session auth"
        );
}
#[test]
fn resumed_tool_model_override_is_ignored() {
    let overrides = SubagentRuntimeOverrides {
        model: Some("stale-model".to_string()),
        model_override_provenance: SELECTABLE_TOOL,
        ..Default::default()
    };
    assert!(
            explicit_tool_model(&overrides, true).is_none(),
            "resume must preserve source-model pinning"
        );
}
#[test]
fn harness_model_override_keeps_internal_fallback_behavior() {
    let overrides = SubagentRuntimeOverrides {
        model: Some("internal-model".to_string()),
        model_override_provenance: ModelOverrideProvenance::Harness,
        ..Default::default()
    };
    assert!(
            explicit_tool_model(&overrides, false).is_none(),
            "internal role/config pins must retain downstream soft fallback"
        );
}
#[test]
fn normalize_forked_context_empty_parent() {
    use xai_grok_sampling_types::conversation::ConversationItem;
    let items = vec![ConversationItem::system("sys prompt")];
    let (conv, prefix_len) = xai_grok_subagent_resolution::context::normalize_forked_context(
        items,
    );
    assert_eq!(conv.len(), 1);
    assert_eq!(prefix_len, 1);
    assert!(matches!(conv.first(), Some(ConversationItem::System(_))));
}
fn test_sampling_config(model_slug: &str) -> xai_grok_sampling_types::SamplingConfig {
    use std::num::NonZeroU64;
    xai_grok_sampling_types::SamplingConfig {
        base_url: "https://api.test/v1".to_string(),
        model: model_slug.to_string(),
        context_window: NonZeroU64::new(256_000).expect("non-zero context window"),
        ..Default::default()
    }
}
fn spawn_test_parent_chat_state(model_slug: &str) -> xai_chat_state::ChatStateHandle {
    let (mock, _persistence_rx) = xai_chat_state::MockChatPersistence::new();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    xai_chat_state::ChatStateActor::spawn(
        vec![],
        test_sampling_config(model_slug),
        Box::new(mock),
        event_tx,
        token,
    )
}
mod rest;
mod wake;
#[tokio::test]
async fn panicked_announced_foreground_child_emits_one_typed_finish() {
    let (gateway, _gateway_rx) = test_gateway_with_receiver();
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    let mut request = auto_wake_test_request("panic-after-spawn");
    request.run_in_background = false;
    let completion_data = ShellCompletionData {
        parent_cmd_tx: Some(parent_cmd_tx),
        attempt_id: Some(xai_message_delivery_core::AttemptId::mint(0xface)),
        ..Default::default()
    };
    let worker_completion_data = completion_data.clone();
    let inner = super::worker_runtime()
        .expect("worker runtime")
        .spawn(async move {
            worker_completion_data.mark_spawned_notification_emitted();
            panic!("worker boom");
        });
    let output = join_worker_task(
            inner,
            ChildRunOutput {
                result: SubagentResult {
                    success: false,
                    error: Some("Subagent runtime panicked".to_owned()),
                    subagent_id: request.id.clone(),
                    child_session_id: request.id.clone(),
                    ..Default::default()
                },
                completion_data,
                snapshot_ref: None,
            },
        )
        .await;
    let snapshot = test_snapshot(&request, &output.result);
    present_child_completion(
        ChildCompletion {
            snapshot,
            request,
            result: output.result,
            completion_data: output.completion_data,
            disposition: CompletionDisposition {
                foreground_delivered: true,
                backgrounded: false,
                waiter_delivered: false,
                explicitly_killed: false,
                should_surface: false,
            },
        },
        &gateway,
        false,
    );
    let finishes = std::iter::from_fn(|| parent_cmd_rx.try_recv().ok())
        .filter_map(|command| match command {
            SessionCommand::XaiSessionNotification {
                notification: SessionNotification {
                    update: SessionUpdate::SubagentFinished { attempt_id, .. },
                    ..
                },
            } => Some(attempt_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(finishes, vec![Some("at1.face".to_owned())]);
}
#[tokio::test]
async fn join_worker_task_drop_aborts_worker() {
    struct SendOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for SendOnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let inner = super::worker_runtime()
        .expect("worker runtime")
        .spawn(async move {
            let _probe = SendOnDrop(Some(dropped_tx));
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
    started_rx.await.expect("worker started");
    let mut fut = Box::pin(join_worker_task(inner, ()));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(
            std::future::Future::poll(fut.as_mut(), &mut cx).is_pending(),
            "worker is pending until aborted"
        );
    drop(fut);
    tokio::time::timeout(std::time::Duration::from_secs(5), dropped_rx)
        .await
        .expect("abort must reach the worker task")
        .expect("drop probe fires on abort");
}
// ── MA-2.4 (item 9, v2 multi-agent port) ────────────────────────────────────
// G6 binding: the v2 spawn path is where `ForkDirective::resolve`'s
// child-vs-parent comparison goes live (MA-1 reserved it for this stage).
// WT-native tests — the v2 bootstrap branch has no OG test counterpart (the
// source's fork wiring lived on the planner spawn; spec §8 MA-2(7)).
fn native_v2_request(fork_turns: Option<usize>) -> SubagentRequest {
    let mut request = bootstrap_test_request(false);
    request.context = xai_tool_types::SubagentContextRequest::FORK;
    request.runtime_overrides.native_agent = Some(NativeAgentSpawn {
        task_name: "worker".into(),
        fork_turns,
        context: xai_tool_types::SubagentContextRequest::FORK,
        message: None,
    });
    request
}
fn conversation_joined_text(items: &[xai_grok_sampling_types::conversation::ConversationItem]) -> String {
    items
        .iter()
        .filter_map(|item| match item {
            xai_grok_sampling_types::conversation::ConversationItem::User(u) => Some(
                u.content
                    .iter()
                    .filter_map(|p| match p {
                        xai_grok_sampling_types::conversation::ContentPart::Text { text } => {
                            Some(text.as_ref())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            xai_grok_sampling_types::conversation::ConversationItem::Assistant(a) => {
                Some(a.content.as_ref().to_owned())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
/// G6 (item 9, MA-2.4): v2 spawn, `fork_turns` on, DIFFERENT-model child ⇒
/// Digest — the plaintext `<forked_context>` re-render, never raw parent
/// items (a model-A assistant item and a raw Codex payload must not cross
/// into a model-B child).
#[tokio::test]
async fn bootstrap_native_v2_cross_model_fork_gets_digest_not_raw_items() {
    use xai_grok_sampling_types::conversation::{
        BackendToolCallItem, BackendToolKind, CodexRawInputItem, ConversationItem,
    };
    let req = native_v2_request(None);
    let mut ctx = ctx_with_toggle(HashMap::new());
    ctx.model_id = acp::ModelId::new("model-a");
    let chat = spawn_test_parent_chat_state("model-a");
    chat.replace_conversation(vec![
        ConversationItem::system("parent system"),
        ConversationItem::user("find the regression"),
        ConversationItem::assistant_with_model(
            "the regression is in unescape()",
            "model-a",
        ),
        ConversationItem::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                source_affinity: None,
                id: "raw-v2".to_string(),
                raw: serde_json::json!({
                    "type": "compaction",
                    "encrypted_content": "SECRET_V2_BLOB"
                }),
                cross_provider_fallback: None,
                mint_tag: None,
            }),
        }),
        ConversationItem::assistant_with_model("done investigating", "model-a"),
    ]);
    ctx.parent_chat_state = Some(chat);
    ctx.parent_session_info = None;
    let child = SessionInfo {
        id: acp::SessionId::new("child-v2-xmodel"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_pinned_context(
            &req,
            &mut ctx,
            &child,
            "model-b",
            &xai_grok_sampler::SamplerConfig {
                model: "model-b".into(),
                base_url: "https://example.test".into(),
                user_id: Some("test-user".into()),
                ..Default::default()
            },
            super::resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::Forked);
            assert!(
                    !ic.verbatim_fork,
                    "v2 cross-model fork must not mirror raw parent items"
                );
            assert_eq!(ic.conversation.len(), 2);
            assert!(matches!(ic.conversation[0], ConversationItem::System(_)));
            assert!(
                    !ic.conversation.iter().any(|item| {
                        matches!(item, ConversationItem::Assistant(a)
                            if a.model_id.as_deref() == Some("model-a"))
                            || matches!(item, ConversationItem::BackendToolCall(_))
                    }),
                    "raw parent assistant/backend items crossed into the v2 cross-model child"
                );
            let user_text = match &ic.conversation[1] {
                ConversationItem::User(u) => u
                    .content
                    .iter()
                    .filter_map(|p| match p {
                        xai_grok_sampling_types::conversation::ContentPart::Text { text } => {
                            Some(text.as_ref())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                other => panic!("expected user digest, got {other:?}"),
            };
            assert!(
                    user_text.starts_with("<forked_context>"),
                    "digest open tag missing: {user_text}"
                );
            assert!(user_text.ends_with("</forked_context>"));
            assert!(
                    !user_text.contains("SECRET_V2_BLOB"),
                    "encrypted raw payload leaked into the v2 cross-model digest"
                );
        }
        BootstrapInitialContext::ResumeAbort(m) => panic!("unexpected abort: {m}"),
    }
}
async fn live_native_fork_config(
    ctx: &mut SubagentSpawnContext,
    chat: xai_chat_state::ChatStateHandle,
    model: &str,
) -> xai_grok_sampler::SamplerConfig {
    let mut live = chat.capture_transport_binding().await.unwrap();
    live.config.model = model.into();
    live.credentials.auth_type = xai_chat_state::AuthType::ApiKey;
    live.credentials.api_key = Some("fixture".into());
    chat.install_transport_binding(live).await.unwrap();
    ctx.parent_chat_state = Some(chat);
    ctx.parent_session_info = None;
    let (mut child_config, _) = read_parent_sampling_config(ctx).await;
    child_config.inherit_replay_scopes(&ctx.sampling_config);
    child_config
}

#[tokio::test]
async fn review_2a_native_v2_fork_matches_live_parent_after_switch() {
    use xai_grok_sampling_types::{ConversationItem, HistoryProjector};

    let mut ctx = ctx_with_toggle(HashMap::new());
    ctx.sampling_config.model = "boot".into();
    let chat = spawn_test_parent_chat_state("boot");
    let child_config = live_native_fork_config(&mut ctx, chat.clone(), "switched").await;
    let binding = child_config.replay_affinity(&Default::default());
    let mut history = vec![
        ConversationItem::system("parent system"),
        ConversationItem::user("task"),
        ConversationItem::assistant_with_model("progress", "switched"),
    ];
    HistoryProjector::stamp(&mut history, &binding, 0, &Default::default());
    chat.replace_conversation(history);
    let child = SessionInfo {
        id: acp::SessionId::new("child-v2-switched"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_pinned_context(
        &native_v2_request(None),
        &mut ctx,
        &child,
        "switched",
        &child_config,
        super::resume_window::ResumeWindowPolicy {
            context_window: 128_000,
            auto_compact_threshold_percent: 85,
        },
    ).await;
    assert!(matches!(out, BootstrapInitialContext::Ready(ic) if ic.verbatim_fork));
}

/// G6 (item 9, MA-2.4): v2 spawn, SAME-model child ⇒ Verbatim mirror — the
/// byte-for-byte fork the v1 same-model path already does, now driven by
/// `ForkDirective::resolve` on the v2 spawn input.
#[tokio::test]
async fn bootstrap_native_v2_same_model_fork_gets_verbatim_mirror() {
    use xai_grok_sampling_types::conversation::ConversationItem;
    let req = native_v2_request(None);
    let mut ctx = ctx_with_toggle(HashMap::new());
    ctx.sampling_config = xai_grok_sampler::SamplerConfig {
        model: "model-a".into(),
        base_url: "https://example.test".into(),
        api_key: Some("fixture".into()),
        ..Default::default()
    };
    ctx.model_id = acp::ModelId::new("model-a");
    let chat = spawn_test_parent_chat_state("model-a");
    chat.replace_conversation(vec![
        ConversationItem::system("parent system"),
        ConversationItem::user("implement multi-repo fix"),
        ConversationItem::assistant_with_model("noted the multi-repo work", "model-a"),
    ]);
    let child_config = live_native_fork_config(&mut ctx, chat, "model-a").await;
    let child = SessionInfo {
        id: acp::SessionId::new("child-v2-samemodel"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_pinned_context(
            &req,
            &mut ctx,
            &child,
            "model-a",
            &child_config,
            super::resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::Forked);
            assert!(
                    ic.verbatim_fork,
                    "v2 same-model fork must mirror verbatim"
                );
            assert_eq!(ic.conversation.len(), 3);
            assert_eq!(ic.prefix_len, Some(3));
            assert!(matches!(
                    &ic.conversation[2],
                    ConversationItem::Assistant(a) if a.model_id.as_deref() == Some("model-a")
                ));
        }
        BootstrapInitialContext::ResumeAbort(m) => panic!("unexpected abort: {m}"),
    }
}
/// MA-2.4 (fork_turns N, spec §6.4): v2 spawn with `fork_turns: Some(1)`
/// truncates to the most recent non-synthetic user turn plus the leading
/// System head — the older user turn must not reach the child.
#[tokio::test]
async fn bootstrap_native_v2_fork_turns_truncates_to_recent_user_turns() {
    use xai_grok_sampling_types::conversation::ConversationItem;
    let req = native_v2_request(Some(1));
    let mut ctx = ctx_with_toggle(HashMap::new());
    ctx.sampling_config = xai_grok_sampler::SamplerConfig {
        model: "model-a".into(),
        base_url: "https://example.test".into(),
        api_key: Some("fixture".into()),
        ..Default::default()
    };
    ctx.model_id = acp::ModelId::new("model-a");
    let chat = spawn_test_parent_chat_state("model-a");
    chat.replace_conversation(vec![
        ConversationItem::system("parent system"),
        ConversationItem::user("FIRST_TASK_MARKER investigate module A"),
        ConversationItem::assistant_with_model("module A checked", "model-a"),
        ConversationItem::user("SECOND_TASK_MARKER now module B"),
        ConversationItem::assistant_with_model("module B checked", "model-a"),
    ]);
    let child_config = live_native_fork_config(&mut ctx, chat, "model-a").await;
    let child = SessionInfo {
        id: acp::SessionId::new("child-v2-truncated"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_pinned_context(
            &req,
            &mut ctx,
            &child,
            "model-a",
            &child_config,
            super::resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::Forked);
            assert!(ic.verbatim_fork, "truncated same-model fork stays verbatim");
            let joined = conversation_joined_text(&ic.conversation);
            assert!(joined.contains("SECOND_TASK_MARKER"));
            assert!(
                    !joined.contains("FIRST_TASK_MARKER"),
                    "fork_turns: 1 must drop the older user turn"
                );
        }
        BootstrapInitialContext::ResumeAbort(m) => panic!("unexpected abort: {m}"),
    }
}
/// Q2 (item 9, MA-2.4, spec §8 MA-2(6)): the credential-guard notice is
/// PRESENT on guard-fire with an explicit `model` argument and ABSENT on
/// clean resolution — including the v1-adjacent cases the notice must not
/// observe (no explicit arg, non-Tool provenance, non-native spawn, unknown
/// model, first-party xAI route, resolvable credential).
#[test]
fn native_model_guard_notice_present_on_guard_fire_and_absent_on_clean_resolution() {
    use crate::agent::config::{EndpointsConfig, ModelEntry};
    use xai_grok_tools::implementations::grok_build::task::types::ModelOverrideProvenance;
    fn entry(slug: &str, base_url: &str) -> ModelEntry {
        let mut entry = ModelEntry::fallback(slug, &EndpointsConfig::default());
        entry.info.base_url = base_url.to_owned();
        entry.api_key = None;
        entry.env_key = None;
        entry.auth_provider = None;
        entry
    }
    let broken = entry("proxy-model", "https://llm-proxy.example.com/v1");
    let mut catalog = indexmap::IndexMap::new();
    catalog.insert("proxy-model".to_owned(), broken);
    // (a) guard-fire with explicit arg ⇒ notice naming the model.
    let notice = super::handle_request::native_model_guard_notice(
        true,
        SELECTABLE_TOOL,
        Some("proxy-model"),
        &catalog,
    )
    .expect("guard-fire must carry the notice");
    assert!(notice.contains("proxy-model"), "notice must name the model: {notice}");
    assert!(
        notice.contains("credential guard"),
        "notice must name the guard: {notice}"
    );
    // (b) resolvable credential ⇒ clean resolution, no notice.
    let clean = {
        let mut clean = entry("proxy-model", "https://llm-proxy.example.com/v1");
        clean.api_key = Some("resolvable-key".to_owned());
        clean
    };
    let mut clean_catalog = indexmap::IndexMap::new();
    clean_catalog.insert("proxy-model".to_owned(), clean);
    assert!(
        super::handle_request::native_model_guard_notice(
            true,
            SELECTABLE_TOOL,
            Some("proxy-model"),
            &clean_catalog,
        )
        .is_none(),
        "resolvable credential is a clean resolution"
    );
    // (c) first-party xAI route without own credentials ⇒ ambient-key last
    // resort stays; the guard does not fire; no notice.
    let xai = entry("grok-test", "https://api.x.ai/v1");
    let mut xai_catalog = indexmap::IndexMap::new();
    xai_catalog.insert("grok-test".to_owned(), xai);
    assert!(
        super::handle_request::native_model_guard_notice(
            true,
            SELECTABLE_TOOL,
            Some("grok-test"),
            &xai_catalog,
        )
        .is_none()
    );
    // (d) no explicit model argument ⇒ no notice (inherited/pinned tiers).
    assert!(
        super::handle_request::native_model_guard_notice(
            true,
            SELECTABLE_TOOL,
            None,
            &catalog,
        )
        .is_none()
    );
    // (e) non-Tool provenance (harness/role/config resolution) ⇒ no notice.
    assert!(
        super::handle_request::native_model_guard_notice(
            true,
            ModelOverrideProvenance::Harness,
            Some("proxy-model"),
            &catalog,
        )
        .is_none()
    );
    // (f) non-native (v1) spawn ⇒ no notice, whatever the guard says.
    assert!(
        super::handle_request::native_model_guard_notice(
            false,
            SELECTABLE_TOOL,
            Some("proxy-model"),
            &catalog,
        )
        .is_none()
    );
    // (g) model not in the catalog ⇒ unknown-model fall-through, no notice.
    assert!(
        super::handle_request::native_model_guard_notice(
            true,
            SELECTABLE_TOOL,
            Some("unknown-model"),
            &catalog,
        )
        .is_none()
    );
}
/// MA-2.4 (closes the MA-1 self-flag): hermetic mock-client test for the
/// LLM-compaction FAIL-OPEN path. The digest planner attempts the LLM
/// compaction side-call only when the deterministic render does not fit the
/// budget and there are earlier items to summarize; a failing side-call
/// (mock endpoint answering HTTP 500) must fall back to the deterministic
/// metadata summary — the same fail-open result as the client-build-failure
/// arm (spec §8 MA-2(9); OG `llm_digest_summary` failure arms return None).
#[tokio::test]
async fn native_v2_digest_falls_back_to_metadata_summary_when_llm_compaction_fails() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use xai_grok_sampling_types::conversation::ConversationItem;
    // Mock LLM endpoint: accepts any request, answers 500, counts hits.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_server = hits.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => break,
            };
            let hits_conn = hits_server.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                let _ = stream.read(&mut buf).await;
                hits_conn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}",
                    )
                    .await;
            });
        }
    });
    let req = native_v2_request(None);
    let mut ctx = ctx_with_toggle(HashMap::new());
    ctx.model_id = acp::ModelId::new("model-a");
    // The 8_000-char minimum digest budget (context_window clamps to it) is
    // far below the rendered early turn, forcing the summarize-earlier
    // branch and therefore the LLM side-call against the mock.
    ctx.sampling_config.base_url = format!("http://{addr}");
    ctx.sampling_config.model = "digest-mock-model".to_owned();
    ctx.sampling_config.api_key = Some("mock-key".to_owned());
    ctx.sampling_config.max_retries = Some(0);
    let chat = spawn_test_parent_chat_state("model-a");
    let early_user = format!("V2_FAIL_OPEN_EARLY_USER_{}", "u".repeat(3_900));
    let early_assistant = format!("V2_FAIL_OPEN_EARLY_ASSISTANT_{}", "a".repeat(3_900));
    chat.replace_conversation(vec![
        ConversationItem::system("parent system"),
        ConversationItem::user(early_user),
        ConversationItem::assistant_with_model(early_assistant, "model-a"),
        ConversationItem::user("V2_FAIL_OPEN_TAIL_USER continue with module B"),
        ConversationItem::assistant_with_model(
            "V2_FAIL_OPEN_TAIL_ASSISTANT module B started",
            "model-a",
        ),
    ]);
    ctx.parent_chat_state = Some(chat);
    ctx.parent_session_info = None;
    let child = SessionInfo {
        id: acp::SessionId::new("child-v2-failopen"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_pinned_context(
            &req,
            &mut ctx,
            &child,
            "model-b",
            &xai_grok_sampler::SamplerConfig {
                model: "model-b".into(),
                base_url: "https://example.test".into(),
                user_id: Some("test-user".into()),
                ..Default::default()
            },
            super::resume_window::ResumeWindowPolicy {
                context_window: 1,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::Forked);
            assert!(!ic.verbatim_fork);
            assert_eq!(ic.conversation.len(), 2);
            let user_text = match &ic.conversation[1] {
                ConversationItem::User(u) => u
                    .content
                    .iter()
                    .filter_map(|p| match p {
                        xai_grok_sampling_types::conversation::ContentPart::Text { text } => {
                            Some(text.as_ref())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                other => panic!("expected user digest, got {other:?}"),
            };
            assert!(user_text.starts_with("<forked_context>"));
            assert!(user_text.ends_with("</forked_context>"));
            // Failed LLM side-call ⇒ deterministic metadata summary of the
            // earlier portion (not LLM text, not raw early items).
            assert!(
                user_text.contains("Messages: 1 user, 1 assistant"),
                "deterministic metadata summary missing: {user_text}"
            );
            assert!(
                !user_text.contains("V2_FAIL_OPEN_EARLY_USER_"),
                "raw early user item crossed into the digest"
            );
            assert!(
                !user_text.contains("V2_FAIL_OPEN_EARLY_ASSISTANT_"),
                "raw early assistant item crossed into the digest"
            );
            // The recent tail stays verbatim.
            assert!(user_text.contains("V2_FAIL_OPEN_TAIL_USER"));
            assert!(user_text.contains("V2_FAIL_OPEN_TAIL_ASSISTANT"));
            // The mock endpoint proves the LLM side-call was attempted
            // (and failed) — fail-open, not a skipped call.
            assert!(
                hits.load(std::sync::atomic::Ordering::SeqCst) >= 1,
                "LLM compaction side-call was not attempted"
            );
        }
        BootstrapInitialContext::ResumeAbort(m) => panic!("unexpected abort: {m}"),
    }
}

// ============================================================================
// Ported security cluster (MA-2.5, F16): HY subagent worktree-path guard tests.
//
// Source tree: HY @ `45e984f3`, `packages/coding-agent/xai-grok-shell/src/agent/
// subagent/tests/mod.rs:719-1175`. The guarded functions themselves are
// re-expressed (not copied) into WT's `agent::subagent::worktree_guard` module
// and re-exported at `agent::subagent/mod.rs`; the `super::` imports below are
// unchanged from the source for that reason.
// ============================================================================

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:720`
/// (fn `validate_subagent_worktree_rejects_symlink_to_parent_cwd`).
/// ADAPTATION: ported verbatim; `super::validate_subagent_worktree_path` now
/// resolves through WT's `subagent::worktree_guard` module (re-exported at
/// `subagent/mod.rs`) instead of HY's in-module item. No behavioral change.
#[test]
fn validate_subagent_worktree_rejects_symlink_to_parent_cwd() {
    use super::validate_subagent_worktree_path;
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().join("parent-cwd");
    let managed_base = tmp.path().join("managed-worktrees");
    std::fs::create_dir_all(&parent).unwrap();
    std::fs::create_dir_all(&managed_base).unwrap();
    std::fs::write(parent.join("secret.txt"), "parent data").unwrap();

    let link = managed_base.join("subagent-evil");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&parent, &link).unwrap();
    #[cfg(not(unix))]
    {
        if std::os::windows::fs::symlink_dir(&parent, &link).is_err() {
            return;
        }
    }

    let err = validate_subagent_worktree_path(&link, &parent, &parent, Some("evil")).unwrap_err();
    assert!(
        err.contains("symbolic link") || err.contains("symlink"),
        "expected symlink rejection, got: {err}"
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:747`
/// (fn `validate_subagent_worktree_rejects_path_outside_managed_base`).
/// ADAPTATION: ported verbatim; `super::` resolves via `worktree_guard`
/// re-exports. Managed-base resolution is the same
/// `worktree_base_dir_for_source` helper in both trees. No behavioral change.
#[test]
fn validate_subagent_worktree_rejects_path_outside_managed_base() {
    use super::validate_subagent_worktree_path;
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().join("parent");
    let external = tmp.path().join("subagent-x");
    std::fs::create_dir_all(&parent).unwrap();
    std::fs::create_dir_all(&external).unwrap();

    let err =
        validate_subagent_worktree_path(&external, &parent, &parent, Some("x")).unwrap_err();
    assert!(
        err.contains("outside managed")
            || err.contains("parent session cwd")
            || err.contains("isolation")
            || err.contains("basename"),
        "expected managed-base / parent rejection, got: {err}"
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:767`
/// (fn `env_test_lock`). ADAPTATION: ported verbatim; test helper.
/// Global lock for tests that mutate process environment (XDG_RUNTIME_DIR).
fn env_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:778`
/// (fn `prepare_secure_temp_base`). ADAPTATION: ported verbatim; test helper
/// whose `super::` targets now resolve via `worktree_guard` re-exports.
/// Prepare the current process's managed temp worktree base as owner-only
/// (Unix 0700). Caller must hold [`env_test_lock`] for the whole setup+validate
/// window so `XDG_RUNTIME_DIR` cannot change between base selection and
/// `validate_subagent_worktree_path` (which re-resolves the same helper).
fn prepare_secure_temp_base() -> std::path::PathBuf {
    use super::subagent_temp_worktree_base;
    let base = subagent_temp_worktree_base();
    std::fs::create_dir_all(&base).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
        if let Err(e) = super::validate_unix_parent_chain(&base) {
            panic!(
                "prepare_secure_temp_base parent chain unsafe for {}: {e}",
                base.display()
            );
        }
        if let Err(e) = super::ensure_real_dir(&base) {
            panic!(
                "prepare_secure_temp_base leaf unsafe for {}: {e}",
                base.display()
            );
        }
    }
    base
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:803`
/// (fn `subagent_temp_worktree_base_is_per_uid_namespaced`).
/// ADAPTATION: ported verbatim; `super::` via `worktree_guard` re-exports.
#[test]
fn subagent_temp_worktree_base_is_per_uid_namespaced() {
    use super::subagent_temp_worktree_base;
    let base = subagent_temp_worktree_base();
    let name = base.file_name().and_then(|n| n.to_str()).unwrap_or("");
    // Per-UID temp/XDG leaf, or home `subagent-worktrees` fallback.
    assert!(
        name.starts_with("grok-subagent-worktrees-") || name == "subagent-worktrees",
        "temp base must be per-UID/user namespaced or home fallback, got {name}"
    );
    assert_ne!(
        name, "grok-subagent-worktrees",
        "must not use shared fixed name under /tmp"
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:820`
/// (fn `unix_mode_is_owner_only_pure`). ADAPTATION: ported verbatim;
/// `super::` via `worktree_guard` re-exports.
#[cfg(unix)]
#[test]
fn unix_mode_is_owner_only_pure() {
    use super::unix_mode_is_owner_only;
    assert!(unix_mode_is_owner_only(0o700));
    assert!(unix_mode_is_owner_only(0o600));
    assert!(unix_mode_is_owner_only(0o100_700)); // with file-type bits
    assert!(!unix_mode_is_owner_only(0o755));
    assert!(!unix_mode_is_owner_only(0o777));
    assert!(!unix_mode_is_owner_only(0o750));
    assert!(!unix_mode_is_owner_only(0o704));
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:833`
/// (fn `unix_parent_component_policy_pure`). ADAPTATION: ported verbatim;
/// `super::` via `worktree_guard` re-exports.
#[cfg(unix)]
#[test]
fn unix_parent_component_policy_pure() {
    use super::{
        unix_mode_has_sticky, unix_mode_no_group_world_write, unix_parent_component_is_safe,
        unix_xdg_runtime_dir_mode_ok,
    };
    let euid = 1000u32;
    // Self-owned 0755 (no g/w write) ok.
    assert!(unix_parent_component_is_safe(euid, 0o755, euid));
    assert!(unix_mode_no_group_world_write(0o755));
    // Self-owned 0775 not ok.
    assert!(!unix_parent_component_is_safe(euid, 0o775, euid));
    assert!(!unix_mode_no_group_world_write(0o775));
    // Root-owned sticky /tmp (1777) ok.
    assert!(unix_mode_has_sticky(0o1777));
    assert!(unix_parent_component_is_safe(0, 0o1777, euid));
    // Root-owned 0777 without sticky not ok.
    assert!(!unix_parent_component_is_safe(0, 0o777, euid));
    // Other user not ok.
    assert!(!unix_parent_component_is_safe(1001, 0o755, euid));
    // XDG: 0700 ok, 0755 ok, 0777 not.
    assert!(unix_xdg_runtime_dir_mode_ok(0o700));
    assert!(unix_xdg_runtime_dir_mode_ok(0o755));
    assert!(!unix_xdg_runtime_dir_mode_ok(0o777));
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:859`
/// (struct `EnvGuard`). ADAPTATION: ported verbatim; test helper. Edition 2024
/// `unsafe` env mutation matches the source.
/// RAII env var restore for tests.
struct EnvGuard {
    key: &'static str,
    prev: Option<String>,
}
impl EnvGuard {
    fn set(key: &'static str, val: &str) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: single-threaded libtest default; tests that touch env should
        // not run in parallel with others that depend on the same key.
        unsafe { std::env::set_var(key, val) };
        Self { key, prev }
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => unsafe { std::env::set_var(self.key, v) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:883`
/// (fn `xdg_runtime_dir_0777_is_not_used`). ADAPTATION: ported verbatim;
/// `super::` via `worktree_guard` re-exports.
#[cfg(unix)]
#[test]
fn xdg_runtime_dir_0777_is_not_used() {
    use super::subagent_temp_worktree_base;
    use std::os::unix::fs::PermissionsExt;
    let _lock = env_test_lock();
    let tmp = tempfile::tempdir().unwrap();
    let fake_xdg = tmp.path().join("xdg-insecure");
    std::fs::create_dir_all(&fake_xdg).unwrap();
    std::fs::set_permissions(&fake_xdg, std::fs::Permissions::from_mode(0o777)).unwrap();
    let _guard = EnvGuard::set("XDG_RUNTIME_DIR", fake_xdg.to_str().unwrap());
    let base = subagent_temp_worktree_base();
    assert!(
        !base.starts_with(&fake_xdg),
        "insecure XDG_RUNTIME_DIR must not be used: {}",
        base.display()
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:902`
/// (fn `xdg_runtime_dir_0700_is_used`). ADAPTATION: ported verbatim;
/// `super::` via `worktree_guard` re-exports.
#[cfg(unix)]
#[test]
fn xdg_runtime_dir_0700_is_used() {
    use super::subagent_temp_worktree_base;
    use std::os::unix::fs::PermissionsExt;
    let _lock = env_test_lock();
    let tmp = tempfile::tempdir().unwrap();
    // Put fake XDG under /tmp-style tree (parent chain: sticky /tmp ok).
    // tempfile is under /tmp so parents are root sticky or euid.
    let fake_xdg = tmp.path().join("xdg-secure");
    std::fs::create_dir_all(&fake_xdg).unwrap();
    std::fs::set_permissions(&fake_xdg, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Also ensure the tempfile root itself is not group-writable if needed.
    if let Some(p) = fake_xdg.parent() {
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
    }
    let _guard = EnvGuard::set("XDG_RUNTIME_DIR", fake_xdg.to_str().unwrap());
    let base = subagent_temp_worktree_base();
    assert!(
        base.starts_with(&fake_xdg),
        "secure XDG_RUNTIME_DIR must be used: got {}, expected under {}",
        base.display(),
        fake_xdg.display()
    );
    let uid = unsafe { libc::geteuid() };
    assert!(
        base.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.contains(&uid.to_string())),
        "leaf should include uid"
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:935`
/// (fn `home_parent_0755_accepts_leaf_under_private_base`).
/// ADAPTATION: ported verbatim; `super::` via `worktree_guard` re-exports.
#[cfg(unix)]
#[test]
fn home_parent_0755_accepts_leaf_under_private_base() {
    use super::{unix_parent_component_is_safe, validate_subagent_worktree_path};
    use std::os::unix::fs::PermissionsExt;
    let _lock = env_test_lock();
    let euid = unsafe { libc::geteuid() };
    assert!(unix_parent_component_is_safe(euid, 0o755, euid));

    let parent = tempfile::tempdir().unwrap();
    let base = prepare_secure_temp_base();
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
    let id = "home-0755";
    let dest = base.join(format!("subagent-{id}"));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let result = validate_subagent_worktree_path(&dest, parent.path(), parent.path(), Some(id));
    let _ = std::fs::remove_dir_all(&dest);
    assert!(
        result.is_ok(),
        "0755 parents + 0700 leaf should work: {result:?}"
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:959`
/// (fn `parent_chain_rejects_group_writable_component`).
/// ADAPTATION: ported verbatim; `super::` via `worktree_guard` re-exports.
#[cfg(unix)]
#[test]
fn parent_chain_rejects_group_writable_component() {
    use super::validate_unix_parent_chain;
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let mid = tmp.path().join("gwrite");
    std::fs::create_dir_all(&mid).unwrap();
    std::fs::set_permissions(&mid, std::fs::Permissions::from_mode(0o775)).unwrap();
    let leaf = mid.join("child");
    let err = validate_unix_parent_chain(&leaf).unwrap_err();
    let _ = std::fs::set_permissions(&mid, std::fs::Permissions::from_mode(0o755));
    assert!(
        err.contains("not a safe parent") || err.contains("group/world") || err.contains("mode"),
        "0775 parent must be rejected: {err}"
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:976`
/// (fn `validate_subagent_worktree_accepts_dir_under_temp_fallback`).
/// ADAPTATION: ported verbatim; `super::` via `worktree_guard` re-exports.
#[test]
fn validate_subagent_worktree_accepts_dir_under_temp_fallback() {
    use super::validate_subagent_worktree_path;
    let _lock = env_test_lock();
    let parent = tempfile::tempdir().unwrap();
    let id = "test-wt-accept";
    let base = prepare_secure_temp_base();
    let dest = base.join(format!("subagent-{id}"));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let result = validate_subagent_worktree_path(&dest, parent.path(), parent.path(), Some(id));
    let _ = std::fs::remove_dir_all(&dest);
    assert!(
        result.is_ok(),
        "secure per-UID temp fallback worktree should be accepted: {result:?}"
    );
    if let Ok(identity) = result {
        assert_eq!(
            identity.path.file_name().and_then(|n| n.to_str()),
            Some(format!("subagent-{id}").as_str())
        );
    }
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:1001`
/// (fn `validate_subagent_worktree_rejects_world_writable_base`).
/// ADAPTATION: ported verbatim; `super::` via `worktree_guard` re-exports.
#[cfg(unix)]
#[test]
fn validate_subagent_worktree_rejects_world_writable_base() {
    use super::validate_subagent_worktree_path;
    use std::os::unix::fs::PermissionsExt;
    let _lock = env_test_lock();
    let parent = tempfile::tempdir().unwrap();
    let id = "world-base";
    let managed = prepare_secure_temp_base();
    // Temporarily make managed 0777.
    std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o777)).unwrap();
    let dest2 = managed.join(format!("subagent-{id}"));
    let _ = std::fs::remove_dir_all(&dest2);
    std::fs::create_dir_all(&dest2).unwrap();
    let err =
        validate_subagent_worktree_path(&dest2, parent.path(), parent.path(), Some(id)).unwrap_err();
    // Restore secure perms for other tests.
    let _ = std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o700));
    let _ = std::fs::remove_dir_all(&dest2);
    assert!(
        err.contains("group/world") || err.contains("0700") || err.contains("mode"),
        "0777 managed base must be rejected: {err}"
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:1026`
/// (fn `validate_subagent_worktree_accepts_owner_only_0700_base`).
/// ADAPTATION: ported verbatim; `super::` via `worktree_guard` re-exports.
#[cfg(unix)]
#[test]
fn validate_subagent_worktree_accepts_owner_only_0700_base() {
    use super::validate_subagent_worktree_path;
    use std::os::unix::fs::PermissionsExt;
    let _lock = env_test_lock();
    let parent = tempfile::tempdir().unwrap();
    let id = "safe-0700";
    let managed = prepare_secure_temp_base();
    std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o700)).unwrap();
    let dest = managed.join(format!("subagent-{id}"));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let result = validate_subagent_worktree_path(&dest, parent.path(), parent.path(), Some(id));
    let _ = std::fs::remove_dir_all(&dest);
    assert!(
        result.is_ok(),
        "0700 owner-only base must be accepted: {result:?}"
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:1046`
/// (fn `validate_subagent_worktree_rejects_wrong_agent_basename`).
/// ADAPTATION: ported verbatim; `super::` via `worktree_guard` re-exports.
#[test]
fn validate_subagent_worktree_rejects_wrong_agent_basename() {
    // Agent A metadata must not point at agent B's directory.
    use super::validate_subagent_worktree_path;
    let _lock = env_test_lock();
    let parent = tempfile::tempdir().unwrap();
    let id_a = "agent-a";
    let id_b = "agent-b";
    let base = prepare_secure_temp_base();
    let dest = base.join(format!("subagent-{id_b}"));
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let err =
        validate_subagent_worktree_path(&dest, parent.path(), parent.path(), Some(id_a)).unwrap_err();
    let _ = std::fs::remove_dir_all(&dest);
    assert!(
        err.contains("must be exactly") || err.contains("basename"),
        "expected basename identity rejection, got: {err}"
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:1067`
/// (fn `validate_subagent_worktree_rejects_unprefixed_legacy_name`).
/// ADAPTATION: ported verbatim; `super::` via `worktree_guard` re-exports.
#[test]
fn validate_subagent_worktree_rejects_unprefixed_legacy_name() {
    use super::validate_subagent_worktree_path;
    let _lock = env_test_lock();
    let parent = tempfile::tempdir().unwrap();
    let id = "legacy-id";
    // Unprefixed directory (legacy style) under temp base — must fail.
    let base = prepare_secure_temp_base();
    let dest = base.join(id);
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::create_dir_all(&dest).unwrap();
    let err =
        validate_subagent_worktree_path(&dest, parent.path(), parent.path(), Some(id)).unwrap_err();
    let _ = std::fs::remove_dir_all(&dest);
    assert!(
        err.contains("must be exactly") || err.contains("subagent-"),
        "unprefixed legacy name must be rejected: {err}"
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:1088`
/// (fn `validate_subagent_worktree_rejects_ancestor_symlink`).
/// ADAPTATION: ported verbatim; `super::` via `worktree_guard` re-exports.
#[cfg(unix)]
#[test]
fn validate_subagent_worktree_rejects_ancestor_symlink() {
    use super::validate_subagent_worktree_path;
    let _lock = env_test_lock();
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().join("parent");
    std::fs::create_dir_all(&parent).unwrap();

    // Real leaf under a temporary real dir, then symlink the parent of dest
    // into the managed temp base path.
    let real_leaf_root = tmp.path().join("real-root");
    let real_leaf = real_leaf_root.join("subagent-anc");
    std::fs::create_dir_all(&real_leaf).unwrap();

    let managed = prepare_secure_temp_base();
    let link_name = managed.join("symlink-mid");
    let _ = std::fs::remove_file(&link_name);
    let _ = std::fs::remove_dir_all(&link_name);
    std::os::unix::fs::symlink(&real_leaf_root, &link_name).unwrap();
    let dest = link_name.join("subagent-anc");

    let err =
        validate_subagent_worktree_path(&dest, &parent, &parent, Some("anc")).unwrap_err();
    let _ = std::fs::remove_file(&link_name);
    assert!(
        err.contains("symbolic link") || err.contains("symlink"),
        "ancestor/mid-path symlink must be rejected: {err}"
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:1119`
/// (fn `validate_subagent_worktree_rejects_dangling_base_symlink`).
/// ADAPTATION: ported verbatim; `super::` via `worktree_guard` re-exports.
#[cfg(unix)]
#[test]
fn validate_subagent_worktree_rejects_dangling_base_symlink() {
    use super::validate_subagent_worktree_path;
    // Path component under managed base is a dangling symlink.
    let _lock = env_test_lock();
    let parent = tempfile::tempdir().unwrap();
    let managed = prepare_secure_temp_base();
    let dangling = managed.join("dangling-link");
    let _ = std::fs::remove_file(&dangling);
    let _ = std::fs::remove_dir_all(&dangling);
    std::os::unix::fs::symlink("/nonexistent/grok-wt-target-xyz", &dangling).unwrap();
    let dest = dangling.join("subagent-dangle");
    let err =
        validate_subagent_worktree_path(&dest, parent.path(), parent.path(), Some("dangle"))
            .unwrap_err();
    let _ = std::fs::remove_file(&dangling);
    assert!(
        err.contains("not accessible")
            || err.contains("symbolic link")
            || err.contains("symlink")
            || err.contains("cannot lstat"),
        "dangling base/component must fail closed: {err}"
    );
}

/// Provenance: HY @ `45e984f3` `packages/coding-agent/xai-grok-shell/src/agent/subagent/tests/mod.rs:1145`
/// (fn `validate_subagent_worktree_inode_recheck_detects_replacement`).
/// ADAPTATION: ported verbatim; `super::` via `worktree_guard` re-exports.
#[cfg(unix)]
#[test]
fn validate_subagent_worktree_inode_recheck_detects_replacement() {
    use super::validate_subagent_worktree_path;
    let _lock = env_test_lock();
    let parent = tempfile::tempdir().unwrap();
    let id = "inode-swap";
    let base = prepare_secure_temp_base();
    let dest = base.join(format!("subagent-{id}"));
    let alt = base.join(format!("subagent-{id}-alt"));
    let aside = base.join(format!("subagent-{id}-aside"));
    let _ = std::fs::remove_dir_all(&dest);
    let _ = std::fs::remove_dir_all(&alt);
    let _ = std::fs::remove_dir_all(&aside);
    std::fs::create_dir_all(&dest).unwrap();
    let identity =
        validate_subagent_worktree_path(&dest, parent.path(), parent.path(), Some(id)).unwrap();

    // Atomic-ish replacement: create a distinct directory then rename it into
    // place. remove+create can reuse the same inode on some filesystems.
    std::fs::create_dir_all(&alt).unwrap();
    std::fs::rename(&dest, &aside).unwrap();
    std::fs::rename(&alt, &dest).unwrap();

    let err = identity.matches_path(&dest).unwrap_err();
    assert!(
        err.contains("inode replaced") || err.contains("identity") || err.contains("changed"),
        "inode swap must be detected: {err}"
    );
    let _ = std::fs::remove_dir_all(&dest);
    let _ = std::fs::remove_dir_all(&aside);
}

/// NEW (MA-2.6, WT-specific — not a HY port): the app's worktree subsystem
/// creates `~/.grok/worktrees/<repo>` with default 0755 mode. The guard must
/// tighten such an existing euid-owned, write-safe base to 0700 instead of
/// refusing it — production isolation=worktree spawns depend on the base
/// surviving validation. Group/world **write** bits stay a refusal (covered
/// by the ported `validate_subagent_worktree_rejects_world_writable_base`).
#[cfg(unix)]
#[test]
fn ensure_real_dir_tightens_app_created_0755_base() {
    use super::ensure_real_dir;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let _lock = env_test_lock();
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("app-created-base");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755)).unwrap();
    ensure_real_dir(&base)
        .expect("0755 euid-owned write-safe base must be accepted (tightened)");
    let meta = std::fs::symlink_metadata(&base).unwrap();
    assert_eq!(meta.mode() & 0o777, 0o700, "base must be tightened to 0700");
}
