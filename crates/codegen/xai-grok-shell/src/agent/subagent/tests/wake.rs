use super::*;

#[derive(Clone)]
struct RunShellChildTestRunner {
    contexts: std::sync::Arc<parking_lot::Mutex<std::collections::VecDeque<SubagentSpawnContext>>>,
    complete_first: std::sync::Arc<std::sync::atomic::AtomicBool>,
    gateway: GatewaySender,
}

impl RunShellChildTestRunner {
    fn new(
        contexts: impl IntoIterator<Item = SubagentSpawnContext>,
        complete_first: bool,
        gateway: GatewaySender,
    ) -> Self {
        Self {
            contexts: std::sync::Arc::new(parking_lot::Mutex::new(contexts.into_iter().collect())),
            complete_first: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(complete_first)),
            gateway,
        }
    }
}

impl xai_grok_tools::implementations::grok_build::task::coordinator::ChildRunner
    for RunShellChildTestRunner
{
    type Control = ShellChildRuntime;
    type RootControl =
        xai_grok_tools::implementations::grok_build::task::root_control::NoRootControl;
    type CompletionData = ShellCompletionData;
    type RunFuture = xai_grok_tools::implementations::grok_build::task::coordinator::LocalBoxFuture<
        ChildRunOutput<ShellCompletionData>,
    >;
    type ValidateFuture =
        xai_grok_tools::implementations::grok_build::task::coordinator::LocalBoxFuture<
            SubagentValidateTypeOutcome,
        >;
    type DescribeFuture =
        xai_grok_tools::implementations::grok_build::task::coordinator::LocalBoxFuture<
            SubagentDescribeOutcome,
        >;

    fn run(
        &self,
        run: xai_grok_tools::implementations::grok_build::task::coordinator::ChildRunRequest<
            Self::Control,
        >,
    ) -> Self::RunFuture {
        if self
            .complete_first
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return Box::pin(std::future::ready(ChildRunOutput {
                result: SubagentResult {
                    success: true,
                    output: std::sync::Arc::from("prior output"),
                    subagent_id: run.request.id.clone(),
                    child_session_id: run.request.id,
                    tool_calls: 2,
                    turns: 1,
                    duration_ms: 7,
                    ..Default::default()
                },
                completion_data: ShellCompletionData::default(),
                snapshot_ref: Some("refs/grok/subagents/prior".to_owned()),
            }));
        }
        let ctx = self.contexts.lock().pop_front().expect("run context");
        let gateway = self.gateway.clone();
        let completion_data = ShellCompletionData::from_context(&ctx, run.attempt_id.clone(), None);
        Box::pin(async move { run_shell_child(run, ctx, completion_data, gateway, None).await })
    }

    fn validate_type(
        &self,
        _subagent_type: String,
        _parent_session_id: String,
    ) -> Self::ValidateFuture {
        Box::pin(std::future::ready(SubagentValidateTypeOutcome::Ok))
    }

    fn describe_type(
        &self,
        _subagent_type: String,
        _harness_agent_type: Option<String>,
        _parent_session_id: String,
    ) -> Self::DescribeFuture {
        Box::pin(std::future::ready(SubagentDescribeOutcome::Unavailable))
    }

    fn supports_wake(&self) -> bool {
        true
    }

    fn on_completed(
        &self,
        completion: ChildCompletion<Self::CompletionData>,
        terminal_published: Box<dyn FnOnce() + Send>,
    ) {
        present_child_completion(completion, &self.gateway, false);
        terminal_published();
    }
}

fn prior_wake_meta(id: &str, model_id: &str) -> SubagentMeta {
    SubagentMeta {
        spawn_depth: None,
        ceiling: Default::default(),
        subagent_id: id.to_owned(),
        attempt_id: Some("at1.prior".to_owned()),
        parent_session_id: "setup-parent".to_owned(),
        child_session_id: id.to_owned(),
        subagent_type: "general-purpose".to_owned(),
        description: "prior description".to_owned(),
        prompt: "prior prompt".to_owned(),
        status: "completed".to_owned(),
        started_at: chrono::Utc::now(),
        completed_at: Some(chrono::Utc::now()),
        duration_ms: Some(7),
        tool_calls: Some(2),
        turns: Some(1),
        error: None,
        effective_context_source: Some("new".to_owned()),
        context_normalized: false,
        fork_copy_error: None,
        persona: None,
        resumed_from: None,
        child_cwd: Some("/tmp".to_owned()),
        worktree_path: None,
        snapshot_ref: Some("refs/grok/subagents/prior".to_owned()),
        effective_model_id: Some(model_id.to_owned()),
    }
}

async fn assert_wake_setup_failure_preserves_prior_durable_state(
    build_failure: impl FnOnce(std::path::PathBuf) -> SubagentSetupFailure,
) {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::ConversationItem;
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };

    let mut ctx = ctx_with_toggle(HashMap::new());
    ctx.sampling_config.model = "test".to_owned();
    ctx.model_id = acp::ModelId::new("test");
    ctx.parent_agent_name = Some("general-purpose".to_owned());
    let meta_dir = tempfile::tempdir().expect("meta dir");
    let id = uuid::Uuid::now_v7().to_string();
    let prior_meta = prior_wake_meta(&id, "test");
    assert!(write_subagent_meta(meta_dir.path(), &prior_meta));
    assert!(write_subagent_output(meta_dir.path(), "prior output"));
    ctx.setup_failure = Some(build_failure(meta_dir.path().to_path_buf()));
    ctx.parent_session_id = "setup-parent".into();
    ctx.parent_cwd = std::path::PathBuf::from("/tmp");
    let child_info = SessionInfo {
        id: acp::SessionId::new(id.clone()),
        cwd: "/tmp".to_owned(),
    };
    let storage = crate::session::storage::jsonl::JsonlStorageAdapter::with_root(
        crate::util::grok_home::grok_home(),
    );
    storage
        .init_session(&child_info, acp::ModelId::new("test"))
        .await
        .expect("session");
    storage
        .append_chat_message(&child_info, &ConversationItem::system("prior system"))
        .await
        .expect("system message");
    storage
        .append_chat_message(&child_info, &ConversationItem::assistant("prior work"))
        .await
        .expect("assistant message");
    storage
        .update_current_model(&child_info, &acp::ModelId::new("prior-model"))
        .await
        .expect("prior model");
    ctx.model_id = acp::ModelId::new("rejected-wake-model");
    ctx.sampling_config.model = "rejected-wake-model".to_owned();
    let child_session_dir = crate::session::persistence::session_dir(&child_info);
    let prior_transcript =
        std::fs::read(child_session_dir.join("chat_history.jsonl")).expect("prior transcript");
    let prior_summary_bytes =
        std::fs::read(child_session_dir.join("summary.json")).expect("prior summary");
    let prior_summary: crate::session::persistence::Summary =
        serde_json::from_slice(&prior_summary_bytes).expect("parse prior summary");
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    ctx.parent_cmd_tx = Some(parent_cmd_tx);
    let (gateway, mut gateway_rx) = test_gateway_with_receiver();
    let (command_tx, command_rx) = SubagentCoordinator::<RunShellChildTestRunner>::channel();
    let coordinator = tokio::task::spawn_local(
        SubagentCoordinator::from_channel(
            command_rx,
            RunShellChildTestRunner::new([ctx], true, gateway),
            CoordinatorConfig::default(),
        )
        .run(),
    );
    let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
    assert!(
        backend
            .spawn(auto_wake_test_request(&id), None)
            .await
            .expect("prior spawn")
            .success
    );
    while parent_cmd_rx.try_recv().is_ok() {}
    while gateway_rx.try_recv().is_ok() {}
    assert_eq!(
        backend
            .send_active_message(
                ActiveAgentMessageRequest::try_new(&id, "continue").expect("wake request")
            )
            .await,
        ActiveAgentMessageOutcome::NotActiveOrFinalizing
    );
    let restored = backend
        .query(&id, false, None)
        .await
        .expect("restored prior snapshot");
    assert!(matches!(
        restored.status,
        SubagentSnapshotStatus::Completed { ref output, .. } if output == "prior output"
    ));
    drop(backend);
    coordinator.await.expect("coordinator");

    let restored_meta: SubagentMeta = serde_json::from_str(
        &std::fs::read_to_string(meta_dir.path().join("meta.json")).expect("meta"),
    )
    .expect("metadata");
    assert_eq!(prior_meta.attempt_id, restored_meta.attempt_id);
    assert_eq!(prior_meta.status, restored_meta.status);
    assert_eq!(prior_meta.completed_at, restored_meta.completed_at);
    assert_eq!(prior_meta.snapshot_ref, restored_meta.snapshot_ref);
    assert_eq!(prior_meta.error, restored_meta.error);
    assert_eq!(
        read_subagent_output(meta_dir.path()).as_deref(),
        Some("prior output")
    );
    assert_eq!(
        std::fs::read(child_session_dir.join("chat_history.jsonl"))
            .expect("transcript after rejected wake"),
        prior_transcript,
    );
    let restored_summary_bytes =
        std::fs::read(child_session_dir.join("summary.json")).expect("restored summary");
    let restored_summary: crate::session::persistence::Summary =
        serde_json::from_slice(&restored_summary_bytes).expect("parse restored summary");
    assert_eq!(restored_summary_bytes, prior_summary_bytes);
    assert_eq!(
        restored_summary.current_model_id,
        prior_summary.current_model_id
    );
    assert_eq!(
        restored_summary.next_trace_turn,
        prior_summary.next_trace_turn
    );
    assert_eq!(restored_summary.attempt_id, prior_summary.attempt_id);
    assert!(parent_cmd_rx.try_recv().is_err());
    assert!(gateway_rx.try_recv().is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn wake_setup_failures_preserve_prior_durable_state_and_lifecycle() {
    tokio::task::LocalSet::new()
        .run_until(async {
            assert_wake_setup_failure_preserves_prior_durable_state(|meta_dir| {
                SubagentSetupFailure::SamplingClient { meta_dir }
            })
            .await;
            let blocker = tempfile::NamedTempFile::new().expect("blocker");
            assert_wake_setup_failure_preserves_prior_durable_state(|meta_dir| {
                SubagentSetupFailure::Persistence {
                    meta_dir,
                    persistence_dir: blocker.path().to_path_buf(),
                }
            })
            .await;
        })
        .await;
}

fn configure_completion_harness(
    ctx: &mut SubagentSpawnContext,
    server: &xai_grok_test_support::MockInferenceServer,
    harness: RunShellChildHarnessConfig,
) {
    ctx.run_shell_child_harness = Some(harness);
    ctx.parent_session_id = "setup-parent".into();
    ctx.sampling_config.base_url = server.url();
    ctx.sampling_config.model = "test-model".into();
    ctx.sampling_config.api_backend = crate::sampling::ApiBackend::Responses;
    ctx.model_id = acp::ModelId::new("test-model");
}

async fn acknowledge_parent_usage(mut parent_cmd_rx: mpsc::UnboundedReceiver<SessionCommand>) {
    while let Some(command) = parent_cmd_rx.recv().await {
        if let SessionCommand::RecordSubagentUsage { respond_to, .. } = command {
            let _ = respond_to.send(());
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn unpublished_wake_completion_preserves_prior_durable_state_and_worktree() {
    xai_test_utils::require_git!();
    use crate::session::storage::StorageAdapter;
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };
    use xai_test_utils::git::{run_git, seed_repo_with_remote};

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let temp = tempfile::TempDir::new().expect("tempdir");
            let (repo, _remote) = seed_repo_with_remote(temp.path());
            let id = uuid::Uuid::now_v7().to_string();
            let worktree = temp.path().join("wake-worktree");
            xai_fast_worktree::WorktreeBuilder::new(&repo, &worktree)
                .create()
                .expect("worktree");
            let meta_dir = temp.path().join("meta");
            let mut prior_meta = prior_wake_meta(&id, "test-model");
            prior_meta.child_cwd = Some(worktree.to_string_lossy().into_owned());
            prior_meta.worktree_path = Some(worktree.to_string_lossy().into_owned());
            prior_meta.snapshot_ref = Some("refs/grok/subagents/prior".to_owned());
            let prior_head = run_git(&repo, &["rev-parse", "HEAD"]);
            let prior_ref = prior_meta.snapshot_ref.as_deref().expect("snapshot ref");
            run_git(&repo, &["update-ref", prior_ref, &prior_head]);
            assert!(write_subagent_meta(&meta_dir, &prior_meta));
            assert!(write_subagent_output(&meta_dir, "prior output"));

            let child_info = SessionInfo {
                id: acp::SessionId::new(id.clone()),
                cwd: worktree.to_string_lossy().into_owned(),
            };
            let storage = crate::session::storage::jsonl::JsonlStorageAdapter::with_root(
                crate::util::grok_home::grok_home(),
            );
            storage
                .init_session(&child_info, acp::ModelId::new("test-model"))
                .await
                .expect("session");
            storage
                .append_chat_message(
                    &child_info,
                    &xai_grok_sampling_types::conversation::ConversationItem::system(
                        "prior system",
                    ),
                )
                .await
                .expect("system message");
            storage
                .append_chat_message(
                    &child_info,
                    &xai_grok_sampling_types::conversation::ConversationItem::assistant(
                        "prior work",
                    ),
                )
                .await
                .expect("assistant message");

            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            let mut ctx = ctx_with_toggle(HashMap::new());
            let completion_harness = RunShellChildHarnessConfig::new(
                meta_dir.clone(),
                InitialAttemptBehavior::CompleteBeforeAdmission,
            );
            configure_completion_harness(&mut ctx, &server, completion_harness.clone());
            ctx.parent_cwd = repo.clone();
            let mut config = crate::agent::config::Config::default();
            config.feature_values.insert(
                crate::agent::config::Feature::SubagentWorktreeSnapshot,
                true,
            );
            ctx.agent_config = Some(config);
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let (gateway, mut gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ctx], true, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            assert!(
                backend
                    .spawn(auto_wake_test_request(&id), None)
                    .await
                    .expect("prior spawn")
                    .success
            );
            while gateway_rx.try_recv().is_ok() {}

            assert_eq!(
                backend
                    .send_active_message(
                        ActiveAgentMessageRequest::try_new(&id, "continue").expect("wake request")
                    )
                    .await,
                ActiveAgentMessageOutcome::NotActiveOrFinalizing
            );
            let restored = backend
                .query(&id, false, None)
                .await
                .expect("restored prior snapshot");
            assert!(matches!(
                restored.status,
                SubagentSnapshotStatus::Completed { ref output, .. }
                    if output == "prior output"
            ));
            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();

            let restored_meta: SubagentMeta = serde_json::from_str(
                &std::fs::read_to_string(meta_dir.join("meta.json")).expect("meta"),
            )
            .expect("metadata");
            assert_eq!(restored_meta.attempt_id, prior_meta.attempt_id);
            assert_eq!(restored_meta.status, prior_meta.status);
            assert_eq!(restored_meta.completed_at, prior_meta.completed_at);
            assert_eq!(restored_meta.snapshot_ref, prior_meta.snapshot_ref);
            assert_eq!(run_git(&repo, &["rev-parse", prior_ref]), prior_head);
            assert_eq!(
                read_subagent_output(&meta_dir).as_deref(),
                Some("prior output")
            );
            assert!(worktree.is_dir());
            assert!(
                std::iter::from_fn(|| gateway_rx.try_recv().ok()).all(|message| {
                    !matches!(
                        message,
                        xai_acp_lib::AcpClientMessage::ExtNotification(args)
                            if args.request.params.get().contains("subagent_spawned")
                    )
                }),
                "unpublished wake must not emit SubagentSpawned"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn ordinary_spawn_with_failed_metadata_write_persists_output_and_disposes_worktree() {
    xai_test_utils::require_git!();
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };
    use xai_test_utils::git::seed_repo_with_remote;

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let temp = tempfile::TempDir::new().expect("tempdir");
            let (repo, _remote) = seed_repo_with_remote(temp.path());
            let meta_dir = temp.path().join("meta");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("ordinary output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ctx,
                &server,
                RunShellChildHarnessConfig::new(meta_dir.clone(), InitialAttemptBehavior::Normal),
            );
            ctx.parent_cwd = repo;
            ctx.fail_start_metadata_write = true;
            let mut config = crate::agent::config::Config::default();
            config.feature_values.insert(
                crate::agent::config::Feature::SubagentWorktreeSnapshot,
                true,
            );
            ctx.agent_config = Some(config);
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let (gateway, _gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let mut request = auto_wake_test_request(&id);
            request.runtime_overrides.isolation =
                Some(xai_tool_types::SubagentIsolationMode::Worktree);
            let result = backend.spawn(request, None).await.expect("ordinary spawn");
            assert!(result.success);
            let output = result.output.to_string();
            assert_eq!(
                read_subagent_output(&meta_dir).as_deref(),
                Some(output.as_str())
            );
            let persisted: SubagentMeta = serde_json::from_str(
                &std::fs::read_to_string(meta_dir.join("meta.json")).expect("completion meta"),
            )
            .expect("metadata");
            assert_eq!(persisted.status, "completed");
            let worktree = persisted.worktree_path.as_deref().expect("worktree path");
            assert!(!std::path::Path::new(worktree).exists());
            assert!(persisted.snapshot_ref.is_some());

            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn ordinary_spawn_disposes_worktree_when_only_remote_settings_enable_snapshot() {
    xai_test_utils::require_git!();
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };
    use xai_test_utils::git::seed_repo_with_remote;

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let temp = tempfile::TempDir::new().expect("tempdir");
            let (repo, _remote) = seed_repo_with_remote(temp.path());
            let meta_dir = temp.path().join("meta");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("ordinary output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ctx,
                &server,
                RunShellChildHarnessConfig::new(meta_dir.clone(), InitialAttemptBehavior::Normal),
            );
            ctx.parent_cwd = repo;
            ctx.remote_settings = Some(crate::util::config::RemoteSettings {
                subagent_worktree_snapshot_enabled: Some(true),
                ..Default::default()
            });
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let (gateway, _gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let mut request = auto_wake_test_request(&id);
            request.runtime_overrides.isolation =
                Some(xai_tool_types::SubagentIsolationMode::Worktree);
            let result = backend.spawn(request, None).await.expect("ordinary spawn");
            assert!(result.success);
            let persisted: SubagentMeta = serde_json::from_str(
                &std::fs::read_to_string(meta_dir.join("meta.json")).expect("completion meta"),
            )
            .expect("metadata");
            assert_eq!(persisted.status, "completed");
            let worktree = persisted.worktree_path.as_deref().expect("worktree path");
            assert!(
                !std::path::Path::new(worktree).exists(),
                "remote subagent_worktree_snapshot_enabled must reach the post-spawn dispose gate"
            );
            assert!(persisted.snapshot_ref.is_some());

            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();
        })
        .await;
}

/// The child's actor no longer binds itself; `run_shell_child` binds it once the actor is up,
/// ahead of the first turn, and teardown releases it.
#[tokio::test(flavor = "current_thread")]
async fn ordinary_spawn_binds_the_child_workspace_session_before_its_first_turn() {
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let temp = tempfile::TempDir::new().expect("tempdir");
            let meta_dir = temp.path().join("meta");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("bound output");
            // Park the child's first turn at the model so its binding is observable mid-turn.
            server.hold_agent_completions();
            let id = uuid::Uuid::now_v7().to_string();
            let mut ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ctx,
                &server,
                RunShellChildHarnessConfig::new(meta_dir.clone(), InitialAttemptBehavior::Normal),
            );
            ctx.parent_cwd = temp.path().to_path_buf();
            let workspace_ops = ctx.workspace_ops.clone();
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let (gateway, _gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let request = auto_wake_test_request(&id);
            let spawned =
                tokio::task::spawn_local(async move { backend.spawn(request, None).await });
            let first_turn_at_model = async {
                while server.request_count() == 0 {
                    tokio::task::yield_now().await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(30), first_turn_at_model)
                .await
                .expect("the child's first turn reaches the model");
            let workspace = workspace_ops
                .workspace_handle()
                .expect("local workspace ops");
            assert!(
                workspace.session(&id).is_some(),
                "the child's toolset is bound before its first turn dispatches"
            );
            server.release_agent_completions();
            let result = spawned.await.expect("spawn task").expect("ordinary spawn");
            assert!(result.success);
            assert!(
                workspace.session(&id).is_none(),
                "teardown releases the child's binding"
            );

            coordinator.await.expect("coordinator");
            usage_ack.abort();
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn unacked_wake_start_and_abort_fail_closed_without_parking_runner() {
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let meta_dir = tempfile::tempdir().expect("meta dir");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("completed output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ordinary_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ordinary_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                ),
            );
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ordinary_ctx.parent_cmd_tx = Some(parent_cmd_tx.clone());
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let mut wake_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut wake_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                )
                .hold_wake_flush_acks(),
            );
            wake_ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let child_cwd = ordinary_ctx.parent_cwd.to_string_lossy().into_owned();
            let (gateway, mut gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ordinary_ctx, wake_ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let ordinary = backend
                .spawn(auto_wake_test_request(&id), None)
                .await
                .expect("ordinary spawn");
            assert!(
                ordinary.success,
                "ordinary spawn failed: {:?}",
                ordinary.error
            );
            let child_info = SessionInfo {
                id: acp::SessionId::new(id.clone()),
                cwd: child_cwd,
            };
            let child_session_dir = crate::session::persistence::session_dir(&child_info);
            let prior_transcript = std::fs::read(child_session_dir.join("chat_history.jsonl"))
                .expect("prior transcript");
            let prior_summary: crate::session::persistence::Summary = serde_json::from_slice(
                &std::fs::read(child_session_dir.join("summary.json")).expect("prior summary"),
            )
            .expect("parse prior summary");
            let prior_meta =
                std::fs::read(meta_dir.path().join("meta.json")).expect("prior metadata");
            while gateway_rx.try_recv().is_ok() {}

            let wake = backend
                .send_active_message(
                    ActiveAgentMessageRequest::try_new(&id, "continue").expect("wake request"),
                )
                .await;
            assert_eq!(wake, ActiveAgentMessageOutcome::NotActiveOrFinalizing);
            let restored = backend
                .query(&id, true, Some(5_000))
                .await
                .expect("restored prior snapshot");
            assert!(matches!(
                restored.status,
                SubagentSnapshotStatus::Completed { ref output, .. }
                    if output == "completed output"
            ));
            assert_eq!(
                std::fs::read(child_session_dir.join("chat_history.jsonl"))
                    .expect("transcript after timeout"),
                prior_transcript
            );
            assert_eq!(
                std::fs::read(meta_dir.path().join("meta.json")).expect("metadata after timeout"),
                prior_meta
            );
            let restored_summary: crate::session::persistence::Summary = serde_json::from_slice(
                &std::fs::read(child_session_dir.join("summary.json"))
                    .expect("summary after timeout"),
            )
            .expect("parse summary after timeout");
            assert_eq!(restored_summary.attempt_id, prior_summary.attempt_id);
            assert_eq!(
                restored_summary.next_trace_turn,
                prior_summary.next_trace_turn
            );
            assert!(
                std::iter::from_fn(|| gateway_rx.try_recv().ok()).all(|message| {
                    !matches!(
                        message,
                        xai_acp_lib::AcpClientMessage::ExtNotification(args)
                            if args.request.params.get().contains("subagent_spawned")
                    )
                }),
                "timed-out wake must not publish a new lifecycle"
            );

            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_deferred_start_restores_prior_without_publication() {
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };

    tokio::task::LocalSet::new()
        .run_until(async {
            let meta_dir = tempfile::tempdir().expect("meta dir");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("completed output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ordinary_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ordinary_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                ),
            );
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ordinary_ctx.parent_cmd_tx = Some(parent_cmd_tx.clone());
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let child_cwd = ordinary_ctx.parent_cwd.to_string_lossy().into_owned();
            let mut wake_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut wake_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                )
                .reject_deferred_start_commit(),
            );
            wake_ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let (gateway, mut gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ordinary_ctx, wake_ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let ordinary = backend
                .spawn(auto_wake_test_request(&id), None)
                .await
                .expect("ordinary spawn");
            assert!(
                ordinary.success,
                "ordinary spawn failed: {:?}",
                ordinary.error
            );
            let child_info = SessionInfo {
                id: acp::SessionId::new(id.clone()),
                cwd: child_cwd,
            };
            let child_session_dir = crate::session::persistence::session_dir(&child_info);
            let prior_summary =
                std::fs::read(child_session_dir.join("summary.json")).expect("prior summary");
            let prior_meta =
                std::fs::read(meta_dir.path().join("meta.json")).expect("prior metadata");
            assert!(write_subagent_output(
                meta_dir.path(),
                "prior output sentinel"
            ));
            while gateway_rx.try_recv().is_ok() {}

            assert_eq!(
                backend
                    .send_active_message(
                        ActiveAgentMessageRequest::try_new(&id, "continue").expect("wake request")
                    )
                    .await,
                ActiveAgentMessageOutcome::NotActiveOrFinalizing
            );
            let restored = backend
                .query(&id, true, Some(5_000))
                .await
                .expect("restored prior completion");
            assert!(
                matches!(restored.status, SubagentSnapshotStatus::Completed { .. }),
                "expected restored completion, got {:?}",
                restored.status
            );
            assert_eq!(
                std::fs::read(meta_dir.path().join("meta.json")).expect("restored metadata"),
                prior_meta
            );
            // Ruling A: the abort recounts `num_messages` from updates.jsonl, so the restored
            // summary equals the prior bytes except for that field.
            let restored_summary_json: serde_json::Value = serde_json::from_slice(
                &std::fs::read(child_session_dir.join("summary.json")).expect("restored summary"),
            )
            .expect("restored summary json");
            let mut prior_summary_json: serde_json::Value =
                serde_json::from_slice(&prior_summary).expect("prior summary json");
            let updates_lines = std::fs::read_to_string(child_session_dir.join("updates.jsonl"))
                .expect("updates file")
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            assert_eq!(
                restored_summary_json["num_messages"].as_u64(),
                Some(updates_lines as u64),
                "num_messages follows updates.jsonl"
            );
            prior_summary_json["num_messages"] = restored_summary_json["num_messages"].clone();
            assert_eq!(restored_summary_json, prior_summary_json);
            assert_eq!(
                read_subagent_output(meta_dir.path()).as_deref(),
                Some("prior output sentinel")
            );
            assert!(
                std::iter::from_fn(|| gateway_rx.try_recv().ok()).all(|message| {
                    !matches!(
                        message,
                        xai_acp_lib::AcpClientMessage::ExtNotification(args)
                            if args.request.params.get().contains("subagent_spawned")
                    )
                }),
                "rejected settle must not publish SubagentSpawned"
            );

            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn started_wake_with_failed_metadata_write_preserves_prior_durable_artifacts() {
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let meta_dir = tempfile::tempdir().expect("meta dir");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("completed output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ordinary_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ordinary_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                ),
            );
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ordinary_ctx.parent_cmd_tx = Some(parent_cmd_tx.clone());
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let mut wake_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut wake_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                ),
            );
            wake_ctx.parent_cmd_tx = Some(parent_cmd_tx);
            wake_ctx.fail_start_metadata_write = true;
            let child_cwd = ordinary_ctx.parent_cwd.to_string_lossy().into_owned();
            let (gateway, mut gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ordinary_ctx, wake_ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let ordinary = backend
                .spawn(auto_wake_test_request(&id), None)
                .await
                .expect("ordinary spawn");
            assert!(
                ordinary.success,
                "ordinary spawn failed: {:?}",
                ordinary.error
            );
            let child_info = SessionInfo {
                id: acp::SessionId::new(id.clone()),
                cwd: child_cwd,
            };
            let child_session_dir = crate::session::persistence::session_dir(&child_info);
            let prior_summary: crate::session::persistence::Summary = serde_json::from_slice(
                &std::fs::read(child_session_dir.join("summary.json")).expect("prior summary"),
            )
            .expect("parse prior summary");
            let prior_meta =
                std::fs::read(meta_dir.path().join("meta.json")).expect("prior metadata");
            assert!(write_subagent_output(
                meta_dir.path(),
                "prior output sentinel"
            ));
            while gateway_rx.try_recv().is_ok() {}

            assert!(matches!(
                backend
                    .send_active_message(
                        ActiveAgentMessageRequest::try_new(&id, "continue").expect("wake request")
                    )
                    .await,
                ActiveAgentMessageOutcome::Accepted { .. }
            ));
            let wake = backend
                .query(&id, true, Some(5_000))
                .await
                .expect("wake completion");
            assert!(matches!(
                wake.status,
                SubagentSnapshotStatus::Completed { .. }
            ));

            assert_eq!(
                std::fs::read(meta_dir.path().join("meta.json")).expect("restored metadata"),
                prior_meta,
            );
            assert_eq!(
                read_subagent_output(meta_dir.path()).as_deref(),
                Some("prior output sentinel"),
            );
            let restored_summary: crate::session::persistence::Summary = serde_json::from_slice(
                &std::fs::read(child_session_dir.join("summary.json")).expect("restored summary"),
            )
            .expect("parse restored summary");
            assert_eq!(
                restored_summary.next_trace_turn,
                prior_summary.next_trace_turn.saturating_add(1)
            );
            assert_ne!(restored_summary.attempt_id, prior_summary.attempt_id);
            assert!(
                restored_summary
                    .attempt_id
                    .as_deref()
                    .and_then(xai_message_delivery_core::AttemptId::parse)
                    .is_some()
            );

            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();
        })
        .await;
}

mod mod_adapter_tests;

/// formal SpawnWake v2, option 3 (lab f19e570): the wake installs its spawn history only after
/// WakeStart is durable, before the gated turn is released. When that install fails, the wake
/// aborts the way a start-flush miss does: the prior completion, summary, metadata and chat file
/// stay as they were and no new lifecycle is published.
#[tokio::test(flavor = "current_thread")]
async fn failed_deferred_history_install_aborts_the_wake_like_a_flush_miss() {
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let meta_dir = tempfile::tempdir().expect("meta dir");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("completed output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ordinary_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ordinary_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                ),
            );
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ordinary_ctx.parent_cmd_tx = Some(parent_cmd_tx.clone());
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let mut wake_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut wake_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                )
                .fail_deferred_history_install(),
            );
            wake_ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let child_cwd = ordinary_ctx.parent_cwd.to_string_lossy().into_owned();
            let (gateway, mut gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ordinary_ctx, wake_ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let ordinary = backend
                .spawn(auto_wake_test_request(&id), None)
                .await
                .expect("ordinary spawn");
            assert!(ordinary.success, "ordinary spawn failed: {:?}", ordinary.error);
            let child_info = SessionInfo {
                id: acp::SessionId::new(id.clone()),
                cwd: child_cwd,
            };
            let child_session_dir = crate::session::persistence::session_dir(&child_info);
            let prior_transcript = std::fs::read(child_session_dir.join("chat_history.jsonl"))
                .expect("prior transcript");
            let prior_summary: crate::session::persistence::Summary = serde_json::from_slice(
                &std::fs::read(child_session_dir.join("summary.json")).expect("prior summary"),
            )
            .expect("parse prior summary");
            let prior_meta =
                std::fs::read(meta_dir.path().join("meta.json")).expect("prior metadata");
            while gateway_rx.try_recv().is_ok() {}

            let wake = backend
                .send_active_message(
                    ActiveAgentMessageRequest::try_new(&id, "continue").expect("wake request"),
                )
                .await;
            assert_eq!(wake, ActiveAgentMessageOutcome::NotActiveOrFinalizing);
            let restored = backend
                .query(&id, true, Some(5_000))
                .await
                .expect("restored prior snapshot");
            assert!(
                matches!(
                    restored.status,
                    SubagentSnapshotStatus::Completed { ref output, .. }
                        if output == "completed output"
                ),
                "expected the restored completion, got {:?}",
                restored.status
            );
            assert_eq!(
                std::fs::read(child_session_dir.join("chat_history.jsonl"))
                    .expect("transcript after the failed install"),
                prior_transcript,
                "the failed install changed the chat file"
            );
            assert_eq!(
                std::fs::read(meta_dir.path().join("meta.json"))
                    .expect("metadata after the failed install"),
                prior_meta
            );
            let restored_summary: crate::session::persistence::Summary = serde_json::from_slice(
                &std::fs::read(child_session_dir.join("summary.json"))
                    .expect("summary after the failed install"),
            )
            .expect("parse summary after the failed install");
            assert_eq!(restored_summary.attempt_id, prior_summary.attempt_id);
            assert_eq!(
                restored_summary.next_trace_turn,
                prior_summary.next_trace_turn
            );
            assert!(
                std::iter::from_fn(|| gateway_rx.try_recv().ok()).all(|message| {
                    !matches!(
                        message,
                        xai_acp_lib::AcpClientMessage::ExtNotification(args)
                            if args.request.params.get().contains("subagent_spawned")
                    )
                }),
                "a wake whose install failed must not publish a new lifecycle"
            );

            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();
        })
        .await;
}

/// A fresh subagent has no chat file when its spawn history is installed. The install must
/// still land, so the child's first request carries the system prompt the spawn built (base
/// 94e53f7f installed it unconditionally; the guarded install refused a missing file as stale).
#[tokio::test(flavor = "current_thread")]
async fn fresh_subagent_spawn_sends_its_system_prompt() {
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };

    tokio::task::LocalSet::new()
        .run_until(async {
            let meta_dir = tempfile::tempdir().expect("meta dir");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("completed output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                ),
            );
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let (gateway, _gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let spawned = backend
                .spawn(auto_wake_test_request(&id), None)
                .await
                .expect("spawn");
            assert!(spawned.success, "spawn failed: {:?}", spawned.error);
            let conversations = server.conversations();
            assert!(!conversations.is_empty(), "the child sent no request");
            assert!(
                conversations
                    .iter()
                    .all(|conversation| conversation.first_system_prompt().is_some()),
                "a fresh child's request carries no system prompt"
            );

            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();
        })
        .await;
}

/// formal SummaryAgree: after an aborted wake the child's `summary.json` describes the chat file
/// that is on disk. The wake's deferred install rewrites the chat file (and the summary's
/// message count, format and cwd-switch bookkeeping with it); the abort must then restore only
/// the wake-owned summary fields, not the whole prior summary.
async fn aborted_wake_summary_agrees_with_the_chat_file(
    wake_harness: impl FnOnce(RunShellChildHarnessConfig) -> RunShellChildHarnessConfig,
) {
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let meta_dir = tempfile::tempdir().expect("meta dir");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("completed output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ordinary_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ordinary_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                ),
            );
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ordinary_ctx.parent_cmd_tx = Some(parent_cmd_tx.clone());
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let mut wake_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut wake_ctx,
                &server,
                wake_harness(RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                )),
            );
            wake_ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let child_cwd = ordinary_ctx.parent_cwd.to_string_lossy().into_owned();
            let (gateway, mut gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ordinary_ctx, wake_ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let ordinary = backend
                .spawn(auto_wake_test_request(&id), None)
                .await
                .expect("ordinary spawn");
            assert!(ordinary.success, "ordinary spawn failed: {:?}", ordinary.error);
            let child_info = SessionInfo {
                id: acp::SessionId::new(id.clone()),
                cwd: child_cwd,
            };
            // A legacy child whose chat file has no system prompt line (written before the
            // spawn persisted one). The wake's spawn history installs the prompt, so the
            // install rewrites the chat file and the summary's message count with it.
            let child_session_dir = crate::session::persistence::session_dir(&child_info);
            let chat_path = child_session_dir.join("chat_history.jsonl");
            let kept: Vec<String> = std::fs::read_to_string(&chat_path)
                .expect("chat file")
                .lines()
                .skip(1)
                .map(str::to_owned)
                .collect();
            std::fs::write(&chat_path, format!("{}\n", kept.join("\n"))).expect("drop the system line");
            let summary_path = child_session_dir.join("summary.json");
            let mut summary_json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&summary_path).expect("summary"))
                    .expect("summary json");
            summary_json["num_chat_messages"] = kept.len().into();
            std::fs::write(&summary_path, serde_json::to_vec_pretty(&summary_json).expect("encode"))
                .expect("legacy summary");
            let chat_lines = |dir: &std::path::Path| {
                std::fs::read_to_string(dir.join("chat_history.jsonl"))
                    .expect("chat file")
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .count()
            };
            let read_summary = |dir: &std::path::Path| -> crate::session::persistence::Summary {
                serde_json::from_slice(&std::fs::read(dir.join("summary.json")).expect("summary"))
                    .expect("parse summary")
            };
            let prior_summary = read_summary(&child_session_dir);
            let prior_lines = chat_lines(&child_session_dir);
            assert_eq!(
                prior_summary.num_chat_messages, prior_lines,
                "precondition: the prior summary counts the prior chat file"
            );
            while gateway_rx.try_recv().is_ok() {}

            assert_eq!(
                backend
                    .send_active_message(
                        ActiveAgentMessageRequest::try_new(&id, "continue").expect("wake request")
                    )
                    .await,
                ActiveAgentMessageOutcome::NotActiveOrFinalizing
            );
            backend
                .query(&id, true, Some(5_000))
                .await
                .expect("restored prior snapshot");
            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();

            let after = read_summary(&child_session_dir);
            let lines = chat_lines(&child_session_dir);
            assert_ne!(
                lines, prior_lines,
                "fixture: the deferred install must have rewritten the chat file"
            );
            assert_eq!(
                after.num_chat_messages, lines,
                "the aborted wake left summary.json out of step with the chat file"
            );
            assert_eq!(after.attempt_id, prior_summary.attempt_id);
            assert_eq!(after.next_trace_turn, prior_summary.next_trace_turn);
            assert_eq!(after.current_model_id, prior_summary.current_model_id);
            // Ruling A (formal SummaryAgree): the summary's update counter follows updates.jsonl.
            let updates_lines = std::fs::read_to_string(child_session_dir.join("updates.jsonl"))
                .expect("updates file")
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            assert_eq!(
                after.num_messages, updates_lines,
                "the aborted wake left summary num_messages out of step with updates.jsonl"
            );
        })
        .await;
}

/// ILATE: the install's reply is lost but the rewrite lands, then the wake aborts.
#[tokio::test(flavor = "current_thread")]
async fn aborted_wake_after_a_late_install_keeps_summary_and_chat_file_in_step() {
    aborted_wake_summary_agrees_with_the_chat_file(|harness| harness.late_deferred_history_install())
        .await;
}

/// CREJ: the install landed and WakeStart is durable, then the commit is rejected.
#[tokio::test(flavor = "current_thread")]
async fn aborted_wake_after_a_rejected_commit_keeps_summary_and_chat_file_in_step() {
    aborted_wake_summary_agrees_with_the_chat_file(|harness| harness.reject_deferred_start_commit())
        .await;
}

/// M61 (formal SpawnWake v2, option 3): a wake's spawn history is installed only once WakeStart is
/// durable. Since 13253394 a fresh ordinary spawn persists its own spawn prefix, so the prior chat
/// file of `unacked_wake_start_and_abort_fail_closed_without_parking_runner` already equals what an
/// install at spawn would write, and that test can no longer see the mutant. This variant makes the
/// child a legacy one (its chat file has no system prompt line, as in the Ruling A legacy fixture),
/// holds both wake flush acks, and pins that the aborted wake leaves the chat file byte-identical,
/// so an install at spawn (before WakeStart) shows up as a rewritten chat file.
#[tokio::test(flavor = "current_thread")]
async fn unacked_wake_of_a_legacy_child_without_a_system_line_leaves_the_chat_file_unpublished() {
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let meta_dir = tempfile::tempdir().expect("meta dir");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("completed output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ordinary_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ordinary_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                ),
            );
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ordinary_ctx.parent_cmd_tx = Some(parent_cmd_tx.clone());
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let mut wake_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut wake_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                )
                .hold_wake_flush_acks(),
            );
            wake_ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let child_cwd = ordinary_ctx.parent_cwd.to_string_lossy().into_owned();
            let (gateway, mut gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ordinary_ctx, wake_ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let ordinary = backend
                .spawn(auto_wake_test_request(&id), None)
                .await
                .expect("ordinary spawn");
            assert!(
                ordinary.success,
                "ordinary spawn failed: {:?}",
                ordinary.error
            );
            let child_info = SessionInfo {
                id: acp::SessionId::new(id.clone()),
                cwd: child_cwd,
            };
            let child_session_dir = crate::session::persistence::session_dir(&child_info);
            // Legacy child: drop the persisted system prompt line (same fixture as the
            // aborted-wake summary/chat agreement test below).
            let chat_path = child_session_dir.join("chat_history.jsonl");
            let kept: Vec<String> = std::fs::read_to_string(&chat_path)
                .expect("chat file")
                .lines()
                .skip(1)
                .map(str::to_owned)
                .collect();
            std::fs::write(&chat_path, format!("{}\n", kept.join("\n"))).expect("drop the system line");
            let prior_transcript = std::fs::read(child_session_dir.join("chat_history.jsonl"))
                .expect("prior transcript");
            let prior_summary: crate::session::persistence::Summary = serde_json::from_slice(
                &std::fs::read(child_session_dir.join("summary.json")).expect("prior summary"),
            )
            .expect("parse prior summary");
            let prior_meta =
                std::fs::read(meta_dir.path().join("meta.json")).expect("prior metadata");
            while gateway_rx.try_recv().is_ok() {}

            let wake = backend
                .send_active_message(
                    ActiveAgentMessageRequest::try_new(&id, "continue").expect("wake request"),
                )
                .await;
            assert_eq!(wake, ActiveAgentMessageOutcome::NotActiveOrFinalizing);
            let restored = backend
                .query(&id, true, Some(5_000))
                .await
                .expect("restored prior snapshot");
            assert!(matches!(
                restored.status,
                SubagentSnapshotStatus::Completed { ref output, .. }
                    if output == "completed output"
            ));
            assert_eq!(
                std::fs::read(child_session_dir.join("chat_history.jsonl"))
                    .expect("transcript after timeout"),
                prior_transcript
            );
            assert_eq!(
                std::fs::read(meta_dir.path().join("meta.json")).expect("metadata after timeout"),
                prior_meta
            );
            let restored_summary: crate::session::persistence::Summary = serde_json::from_slice(
                &std::fs::read(child_session_dir.join("summary.json"))
                    .expect("summary after timeout"),
            )
            .expect("parse summary after timeout");
            assert_eq!(restored_summary.attempt_id, prior_summary.attempt_id);
            assert_eq!(
                restored_summary.next_trace_turn,
                prior_summary.next_trace_turn
            );
            assert!(
                std::iter::from_fn(|| gateway_rx.try_recv().ok()).all(|message| {
                    !matches!(
                        message,
                        xai_acp_lib::AcpClientMessage::ExtNotification(args)
                            if args.request.params.get().contains("subagent_spawned")
                    )
                }),
                "timed-out wake must not publish a new lifecycle"
            );

            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();
        })
        .await;
}

/// NoUnpublishedPrefix (harness-lead): an aborted legacy child whose chat file gained the
/// subagent system prompt from the wake's install, loaded by id through `session/load` by an
/// interactive client. The reloaded session must not keep the subagent's prompt.
/// Why this passes (probe at ad4e151b2, not the memory-section mismatch formal suggested in lab
/// eddf098): the stored subagent head and the fresh prompt both lack the `"\n<memory>\n"` section
/// (logged below), and the spawn prefix build keeps the stored subagent head (spawn.rs:1540-1550,
/// prompt_build.rs:315-331 and :337-364). The head is replaced later: `load_session` restores the
/// persisted model (session_setup.rs:1377, `restore_persisted_model`), the child is persisted as
/// `test-model` and the restore resolves `grok-4.7`, and that model switch rewrites every System
/// item to the interactive prompt (model_switch.rs:179-197). So this test does not cover B (the
/// interactive reload keeping the subagent prompt when nothing replaces it).
/// The `_meta.noReplay: true` on the in-process `session/load` is moot for this check: it is read
/// only by replay (session_setup.rs:1500-1512), which runs after the spawn prefix build that decides
/// the system prompt.
#[tokio::test(flavor = "current_thread")]
async fn interactive_session_load_of_an_aborted_legacy_child_does_not_keep_the_subagent_prompt() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::ConversationItem;
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };
    const SUBAGENT_PROMPT_MARK: &str = "focused worker delegated a specific task";

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let meta_dir = tempfile::tempdir().expect("meta dir");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("completed output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ordinary_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ordinary_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                ),
            );
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ordinary_ctx.parent_cmd_tx = Some(parent_cmd_tx.clone());
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let mut wake_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut wake_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                )
                .reject_deferred_start_commit(),
            );
            wake_ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let child_cwd = ordinary_ctx.parent_cwd.to_string_lossy().into_owned();
            let (gateway, mut gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ordinary_ctx, wake_ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let ordinary = backend
                .spawn(auto_wake_test_request(&id), None)
                .await
                .expect("ordinary spawn");
            assert!(ordinary.success, "ordinary spawn failed: {:?}", ordinary.error);
            let child_info = SessionInfo {
                id: acp::SessionId::new(id.clone()),
                cwd: child_cwd.clone(),
            };
            let child_session_dir = crate::session::persistence::session_dir(&child_info);
            let chat_path = child_session_dir.join("chat_history.jsonl");
            let kept: Vec<String> = std::fs::read_to_string(&chat_path)
                .expect("chat file")
                .lines()
                .skip(1)
                .map(str::to_owned)
                .collect();
            std::fs::write(&chat_path, format!("{}\n", kept.join("\n"))).expect("drop the system line");
            let summary_path = child_session_dir.join("summary.json");
            let mut summary_json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&summary_path).expect("summary"))
                    .expect("summary json");
            summary_json["num_chat_messages"] = kept.len().into();
            std::fs::write(&summary_path, serde_json::to_vec_pretty(&summary_json).expect("encode"))
                .expect("legacy summary");
            while gateway_rx.try_recv().is_ok() {}

            assert_eq!(
                backend
                    .send_active_message(
                        ActiveAgentMessageRequest::try_new(&id, "continue").expect("wake request")
                    )
                    .await,
                ActiveAgentMessageOutcome::NotActiveOrFinalizing
            );
            backend
                .query(&id, true, Some(5_000))
                .await
                .expect("restored prior snapshot");
            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();

            let aborted_chat = std::fs::read_to_string(&chat_path).expect("chat after the abort");
            let stored_head = chat_file_system_head(&aborted_chat);
            assert!(
                stored_head.contains(SUBAGENT_PROMPT_MARK),
                "precondition: the aborted legacy child's chat file starts with the subagent prompt"
            );
            let stored_system_prompt_txt =
                std::fs::read_to_string(child_session_dir.join("system_prompt.txt")).unwrap_or_default();
            eprintln!(
                "memory sections before load: stored chat head <memory>={} system_prompt.txt <memory>={}",
                has_memory_section_marker(&stored_head),
                has_memory_section_marker(&stored_system_prompt_txt)
            );

            // Interactive `session/load` by id.
            use acp::Agent as _;
            use crate::agent::config::Config as AgentConfig;
            use xai_grok_login::{AuthManager, GrokComConfig};
            let auth_dir = tempfile::tempdir().expect("auth dir");
            let auth_manager = std::sync::Arc::new(AuthManager::new(
                auth_dir.path(),
                GrokComConfig::default(),
            ));
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let agent = crate::agent::mvp_agent::MvpAgent::new(
                GatewaySender::new(tx),
                &AgentConfig::default(),
                auth_manager,
                None,
                None,
            )
            .expect("valid test config");
            agent
                .initialize(acp::InitializeRequest::new(acp::ProtocolVersion::V1))
                .await
                .expect("initialize");
            let loaded = agent
                .load_session(
                    acp::LoadSessionRequest::new(
                        acp::SessionId::new(id.clone()),
                        std::path::PathBuf::from(&child_cwd),
                    )
                    .meta(
                        serde_json::json!({ "noReplay": true })
                            .as_object()
                            .cloned(),
                    ),
                )
                .await;
            let loaded = loaded.expect("session/load by id");
            let _ = loaded;
            let handle = agent
                .resident_handle(&acp::SessionId::new(id.clone()))
                .expect("loaded session is resident");
            let conversation = handle.chat_state_handle.get_conversation().await;
            let head = match conversation.first() {
                Some(ConversationItem::System(sys)) => sys.content.to_string(),
                other => format!("{other:?}"),
            };
            eprintln!(
                "memory sections after load: loaded head <memory>={} subagent mark={}",
                has_memory_section_marker(&head),
                head.contains(SUBAGENT_PROMPT_MARK)
            );
            assert!(
                aborted_chat.contains(SUBAGENT_PROMPT_MARK),
                "fixture: the aborted legacy child's chat file holds the wake-installed subagent prompt"
            );
            assert!(
                !head.contains(SUBAGENT_PROMPT_MARK),
                "the interactive reload kept the wake-installed subagent system prompt"
            );
        })
        .await;
}

/// Drift reopen (harness-lead): the aborted legacy child's chat file carries a stale
/// "Current Date" in the wake-installed subagent prompt (builder.rs:1342-1372 renders it
/// from the clock); a reopen must not keep that stale date (spawn.rs:1552-1562 never refreshes
/// the reminder). The stored date is rewritten to 2001-02-03 before the interactive session/load.
/// NoUnpublishedPrefix (harness-lead): an aborted legacy child whose chat file gained the
/// subagent system prompt from the wake's install, loaded by id through `session/load` by an
/// interactive client. The reloaded session must not keep the subagent's prompt.
/// Why this passes (probe at ad4e151b2, not the memory-section mismatch formal suggested in lab
/// eddf098): the stored subagent head and the fresh prompt both lack the `"\n<memory>\n"` section
/// (logged below), and the spawn prefix build keeps the stored subagent head (spawn.rs:1540-1550,
/// prompt_build.rs:315-331 and :337-364). The head is replaced later: `load_session` restores the
/// persisted model (session_setup.rs:1377, `restore_persisted_model`), the child is persisted as
/// `test-model` and the restore resolves `grok-4.7`, and that model switch rewrites every System
/// item to the interactive prompt (model_switch.rs:179-197). So this test does not cover B (the
/// interactive reload keeping the subagent prompt when nothing replaces it).
/// The `_meta.noReplay: true` on the in-process `session/load` is moot for this check: it is read
/// only by replay (session_setup.rs:1500-1512), which runs after the spawn prefix build that decides
/// the system prompt.
#[tokio::test(flavor = "current_thread")]
async fn interactive_session_load_of_an_aborted_legacy_child_does_not_keep_a_stale_current_date() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::ConversationItem;
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };
    const SUBAGENT_PROMPT_MARK: &str = "focused worker delegated a specific task";

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let meta_dir = tempfile::tempdir().expect("meta dir");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("completed output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ordinary_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ordinary_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                ),
            );
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ordinary_ctx.parent_cmd_tx = Some(parent_cmd_tx.clone());
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let mut wake_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut wake_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                )
                .reject_deferred_start_commit(),
            );
            wake_ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let child_cwd = ordinary_ctx.parent_cwd.to_string_lossy().into_owned();
            let (gateway, mut gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ordinary_ctx, wake_ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let ordinary = backend
                .spawn(auto_wake_test_request(&id), None)
                .await
                .expect("ordinary spawn");
            assert!(ordinary.success, "ordinary spawn failed: {:?}", ordinary.error);
            let child_info = SessionInfo {
                id: acp::SessionId::new(id.clone()),
                cwd: child_cwd.clone(),
            };
            let child_session_dir = crate::session::persistence::session_dir(&child_info);
            let chat_path = child_session_dir.join("chat_history.jsonl");
            let kept: Vec<String> = std::fs::read_to_string(&chat_path)
                .expect("chat file")
                .lines()
                .skip(1)
                .map(str::to_owned)
                .collect();
            std::fs::write(&chat_path, format!("{}\n", kept.join("\n"))).expect("drop the system line");
            let summary_path = child_session_dir.join("summary.json");
            let mut summary_json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&summary_path).expect("summary"))
                    .expect("summary json");
            summary_json["num_chat_messages"] = kept.len().into();
            std::fs::write(&summary_path, serde_json::to_vec_pretty(&summary_json).expect("encode"))
                .expect("legacy summary");
            while gateway_rx.try_recv().is_ok() {}

            assert_eq!(
                backend
                    .send_active_message(
                        ActiveAgentMessageRequest::try_new(&id, "continue").expect("wake request")
                    )
                    .await,
                ActiveAgentMessageOutcome::NotActiveOrFinalizing
            );
            backend
                .query(&id, true, Some(5_000))
                .await
                .expect("restored prior snapshot");
            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();

            let aborted_chat = std::fs::read_to_string(&chat_path).expect("chat after the abort");
            let stored_head = chat_file_system_head(&aborted_chat);
            assert!(
                stored_head.contains(SUBAGENT_PROMPT_MARK),
                "precondition: the aborted legacy child's chat file starts with the subagent prompt"
            );
            let stored_system_prompt_txt =
                std::fs::read_to_string(child_session_dir.join("system_prompt.txt")).unwrap_or_default();
            eprintln!(
                "memory sections before load: stored chat head <memory>={} system_prompt.txt <memory>={}",
                has_memory_section_marker(&stored_head),
                has_memory_section_marker(&stored_system_prompt_txt)
            );

            // Make the stored Current Date stale.
            let stale_chat = regex_replace_current_date(&aborted_chat);
            assert_ne!(stale_chat, aborted_chat, "fixture: the stored prompt has a Current Date");
            std::fs::write(&chat_path, &stale_chat).expect("stale date");

            // Interactive `session/load` by id.
            use acp::Agent as _;
            use crate::agent::config::Config as AgentConfig;
            use xai_grok_login::{AuthManager, GrokComConfig};
            let auth_dir = tempfile::tempdir().expect("auth dir");
            let auth_manager = std::sync::Arc::new(AuthManager::new(
                auth_dir.path(),
                GrokComConfig::default(),
            ));
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let agent = crate::agent::mvp_agent::MvpAgent::new(
                GatewaySender::new(tx),
                &AgentConfig::default(),
                auth_manager,
                None,
                None,
            )
            .expect("valid test config");
            agent
                .initialize(acp::InitializeRequest::new(acp::ProtocolVersion::V1))
                .await
                .expect("initialize");
            let loaded = agent
                .load_session(
                    acp::LoadSessionRequest::new(
                        acp::SessionId::new(id.clone()),
                        std::path::PathBuf::from(&child_cwd),
                    )
                    .meta(
                        serde_json::json!({ "noReplay": true })
                            .as_object()
                            .cloned(),
                    ),
                )
                .await;
            let loaded = loaded.expect("session/load by id");
            let _ = loaded;
            let handle = agent
                .resident_handle(&acp::SessionId::new(id.clone()))
                .expect("loaded session is resident");
            let conversation = handle.chat_state_handle.get_conversation().await;
            let head = match conversation.first() {
                Some(ConversationItem::System(sys)) => sys.content.to_string(),
                other => format!("{other:?}"),
            };
            eprintln!(
                "memory sections after load: loaded head <memory>={} subagent mark={}",
                has_memory_section_marker(&head),
                head.contains(SUBAGENT_PROMPT_MARK)
            );
            assert!(
                aborted_chat.contains(SUBAGENT_PROMPT_MARK),
                "fixture: the aborted legacy child's chat file holds the wake-installed subagent prompt"
            );
            assert!(
                !head.contains(SUBAGENT_PROMPT_MARK),
                "the interactive reload kept the wake-installed subagent system prompt"
            );
            assert!(
                !head.contains("Current Date: 2001-02-03") && !stale_in_conversation(&conversation),
                "the interactive reload kept a stale Current Date"
            );
        })
        .await;
}

fn regex_replace_current_date(text: &str) -> String {
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        if let Some(pos) = line.find("Current Date: ") {
            let start = pos + "Current Date: ".len();
            let end = line[start..]
                .find(|c: char| !(c.is_ascii_digit() || c == '-'))
                .map(|i| start + i)
                .unwrap_or(line.len());
            out.push_str(&line[..start]);
            out.push_str("2001-02-03");
            out.push_str(&line[end..]);
        } else {
            out.push_str(line);
        }
    }
    out
}

fn stale_in_conversation(
    conversation: &[xai_grok_sampling_types::conversation::ConversationItem],
) -> bool {
    conversation.iter().any(|item| format!("{item:?}").contains("2001-02-03"))
}


/// (a3) NoUnpublishedPrefix / B: as (a), but the child's summary is rewritten so the persisted model
/// is the one the interactive load restores (grok-4.7). No model switch, so the model-switch prompt
/// rewrite (model_switch.rs:179-197) does not run (probe: skip_prompt_rewrite=true). The memory
/// sections of the stored subagent head and the fresh prompt match (both lack `"\n<memory>\n"`).
/// RED at base d65fb1fd and at head: the interactive reload keeps the wake-installed subagent prompt.
/// The `_meta.noReplay: true` on the in-process `session/load` is moot: it is read only by replay
/// (session_setup.rs:1500-1512), after the spawn prefix build.
#[ignore = "pre-existing at d65fb1fd: legacy-child interactive reload keeps the subagent prompt (formal SpawnPrefixZ V 3/3/3, lab eddf098)"]
#[tokio::test(flavor = "current_thread")]
async fn interactive_session_load_of_an_aborted_legacy_child_with_the_same_model_does_not_keep_the_subagent_prompt() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::ConversationItem;
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };
    const SUBAGENT_PROMPT_MARK: &str = "focused worker delegated a specific task";

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let meta_dir = tempfile::tempdir().expect("meta dir");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("completed output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ordinary_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ordinary_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                ),
            );
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ordinary_ctx.parent_cmd_tx = Some(parent_cmd_tx.clone());
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let mut wake_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut wake_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                )
                .reject_deferred_start_commit(),
            );
            wake_ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let child_cwd = ordinary_ctx.parent_cwd.to_string_lossy().into_owned();
            let (gateway, mut gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ordinary_ctx, wake_ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let ordinary = backend
                .spawn(auto_wake_test_request(&id), None)
                .await
                .expect("ordinary spawn");
            assert!(ordinary.success, "ordinary spawn failed: {:?}", ordinary.error);
            let child_info = SessionInfo {
                id: acp::SessionId::new(id.clone()),
                cwd: child_cwd.clone(),
            };
            let child_session_dir = crate::session::persistence::session_dir(&child_info);
            let chat_path = child_session_dir.join("chat_history.jsonl");
            let kept: Vec<String> = std::fs::read_to_string(&chat_path)
                .expect("chat file")
                .lines()
                .skip(1)
                .map(str::to_owned)
                .collect();
            std::fs::write(&chat_path, format!("{}\n", kept.join("\n"))).expect("drop the system line");
            let summary_path = child_session_dir.join("summary.json");
            let mut summary_json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&summary_path).expect("summary"))
                    .expect("summary json");
            summary_json["num_chat_messages"] = kept.len().into();
            std::fs::write(&summary_path, serde_json::to_vec_pretty(&summary_json).expect("encode"))
                .expect("legacy summary");
            while gateway_rx.try_recv().is_ok() {}

            assert_eq!(
                backend
                    .send_active_message(
                        ActiveAgentMessageRequest::try_new(&id, "continue").expect("wake request")
                    )
                    .await,
                ActiveAgentMessageOutcome::NotActiveOrFinalizing
            );
            backend
                .query(&id, true, Some(5_000))
                .await
                .expect("restored prior snapshot");
            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();

            let aborted_chat = std::fs::read_to_string(&chat_path).expect("chat after the abort");
            let stored_head = chat_file_system_head(&aborted_chat);
            assert!(
                stored_head.contains(SUBAGENT_PROMPT_MARK),
                "precondition: the aborted legacy child's chat file starts with the subagent prompt"
            );
            let stored_system_prompt_txt =
                std::fs::read_to_string(child_session_dir.join("system_prompt.txt")).unwrap_or_default();
            eprintln!(
                "memory sections before load: stored chat head <memory>={} system_prompt.txt <memory>={}",
                has_memory_section_marker(&stored_head),
                has_memory_section_marker(&stored_system_prompt_txt)
            );

            // (a3)/(b3): persist the model the interactive load restores (grok-4.7), so the load's
            // model restore has nothing to switch and its prompt rewrite does not run.
            {
                let mut summary_json: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&summary_path).expect("summary")).expect("summary json");
                summary_json["current_model_id"] = serde_json::Value::String("grok-4.7".into());
                std::fs::write(&summary_path, serde_json::to_vec_pretty(&summary_json).expect("encode")).expect("set model");
            }
            // Interactive `session/load` by id.
            use acp::Agent as _;
            use crate::agent::config::Config as AgentConfig;
            use xai_grok_login::{AuthManager, GrokComConfig};
            let auth_dir = tempfile::tempdir().expect("auth dir");
            let auth_manager = std::sync::Arc::new(AuthManager::new(
                auth_dir.path(),
                GrokComConfig::default(),
            ));
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let agent = crate::agent::mvp_agent::MvpAgent::new(
                GatewaySender::new(tx),
                &AgentConfig::default(),
                auth_manager,
                None,
                None,
            )
            .expect("valid test config");
            agent
                .initialize(acp::InitializeRequest::new(acp::ProtocolVersion::V1))
                .await
                .expect("initialize");
            let loaded = agent
                .load_session(
                    acp::LoadSessionRequest::new(
                        acp::SessionId::new(id.clone()),
                        std::path::PathBuf::from(&child_cwd),
                    )
                    .meta(
                        serde_json::json!({ "noReplay": true })
                            .as_object()
                            .cloned(),
                    ),
                )
                .await;
            let loaded = loaded.expect("session/load by id");
            let _ = loaded;
            let handle = agent
                .resident_handle(&acp::SessionId::new(id.clone()))
                .expect("loaded session is resident");
            let conversation = handle.chat_state_handle.get_conversation().await;
            let head = match conversation.first() {
                Some(ConversationItem::System(sys)) => sys.content.to_string(),
                other => format!("{other:?}"),
            };
            eprintln!(
                "memory sections after load: loaded head <memory>={} subagent mark={}",
                has_memory_section_marker(&head),
                head.contains(SUBAGENT_PROMPT_MARK)
            );
            assert!(
                aborted_chat.contains(SUBAGENT_PROMPT_MARK),
                "fixture: the aborted legacy child's chat file holds the wake-installed subagent prompt"
            );
            assert!(
                !head.contains(SUBAGENT_PROMPT_MARK),
                "the interactive reload kept the wake-installed subagent system prompt"
            );
        })
        .await;
}

/// Drift reopen (harness-lead): the aborted legacy child's chat file carries a stale
/// "Current Date" in the wake-installed subagent prompt (builder.rs:1342-1372 renders it
/// from the clock); a reopen must not keep that stale date (spawn.rs:1552-1562 never refreshes
/// the reminder). The stored date is rewritten to 2001-02-03 before the interactive session/load.
/// NoUnpublishedPrefix (harness-lead): an aborted legacy child whose chat file gained the
/// subagent system prompt from the wake's install, loaded by id through `session/load` by an
/// interactive client. The reloaded session must not keep the subagent's prompt.
/// Why this passes (probe at ad4e151b2, not the memory-section mismatch formal suggested in lab
/// eddf098): the stored subagent head and the fresh prompt both lack the `"\n<memory>\n"` section
/// (logged below), and the spawn prefix build keeps the stored subagent head (spawn.rs:1540-1550,
/// prompt_build.rs:315-331 and :337-364). The head is replaced later: `load_session` restores the
/// persisted model (session_setup.rs:1377, `restore_persisted_model`), the child is persisted as
/// `test-model` and the restore resolves `grok-4.7`, and that model switch rewrites every System
/// item to the interactive prompt (model_switch.rs:179-197). So this test does not cover B (the
/// interactive reload keeping the subagent prompt when nothing replaces it).
/// The `_meta.noReplay: true` on the in-process `session/load` is moot for this check: it is read
/// only by replay (session_setup.rs:1500-1512), which runs after the spawn prefix build that decides
/// the system prompt.

/// (b3) Drift reopen / B: as (b), but the child's summary is rewritten so the persisted model is the
/// one the interactive load restores (grok-4.7). No model switch, so the model-switch prompt rewrite
/// (model_switch.rs:179-197) does not run (probe: skip_prompt_rewrite=true). The stored "Current Date"
/// is rewritten to 2001-02-03 before the interactive session/load. RED at base d65fb1fd and at head:
/// it fails on the subagent-prompt assert, which comes before the stale-date assert, so the reload
/// keeps the wake-installed subagent prompt (and with it the stored reminder).
/// The `_meta.noReplay: true` on the in-process `session/load` is moot: it is read only by replay
/// (session_setup.rs:1500-1512), after the spawn prefix build.
#[ignore = "pre-existing at d65fb1fd: legacy-child interactive reload keeps the subagent prompt and its stale reminder (formal RemObsEquiv V 7/7/4, lab eddf098)"]
#[tokio::test(flavor = "current_thread")]
async fn interactive_session_load_of_an_aborted_legacy_child_with_the_same_model_refreshes_the_stale_reminder() {
    use crate::session::storage::StorageAdapter;
    use xai_grok_sampling_types::conversation::ConversationItem;
    use xai_grok_tools::implementations::grok_build::task::backend::{
        ChannelBackend, SubagentBackend,
    };
    use xai_grok_tools::implementations::grok_build::task::coordinator::{
        CoordinatorConfig, SubagentCoordinator,
    };
    const SUBAGENT_PROMPT_MARK: &str = "focused worker delegated a specific task";

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let meta_dir = tempfile::tempdir().expect("meta dir");
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock server");
            server.set_response("completed output");
            let id = uuid::Uuid::now_v7().to_string();
            let mut ordinary_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut ordinary_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                ),
            );
            let (parent_cmd_tx, parent_cmd_rx) = mpsc::unbounded_channel();
            ordinary_ctx.parent_cmd_tx = Some(parent_cmd_tx.clone());
            let usage_ack = tokio::task::spawn_local(acknowledge_parent_usage(parent_cmd_rx));
            let mut wake_ctx = ctx_with_toggle(HashMap::new());
            configure_completion_harness(
                &mut wake_ctx,
                &server,
                RunShellChildHarnessConfig::new(
                    meta_dir.path().to_path_buf(),
                    InitialAttemptBehavior::Normal,
                )
                .reject_deferred_start_commit(),
            );
            wake_ctx.parent_cmd_tx = Some(parent_cmd_tx);
            let child_cwd = ordinary_ctx.parent_cwd.to_string_lossy().into_owned();
            let (gateway, mut gateway_rx) = test_gateway_with_receiver();
            let (command_tx, command_rx) =
                SubagentCoordinator::<RunShellChildTestRunner>::channel();
            let coordinator = tokio::task::spawn_local(
                SubagentCoordinator::from_channel(
                    command_rx,
                    RunShellChildTestRunner::new([ordinary_ctx, wake_ctx], false, gateway),
                    CoordinatorConfig::default(),
                )
                .run(),
            );
            let backend = ChannelBackend::for_coordinator_session(command_tx, "setup-parent");
            let ordinary = backend
                .spawn(auto_wake_test_request(&id), None)
                .await
                .expect("ordinary spawn");
            assert!(ordinary.success, "ordinary spawn failed: {:?}", ordinary.error);
            let child_info = SessionInfo {
                id: acp::SessionId::new(id.clone()),
                cwd: child_cwd.clone(),
            };
            let child_session_dir = crate::session::persistence::session_dir(&child_info);
            let chat_path = child_session_dir.join("chat_history.jsonl");
            let kept: Vec<String> = std::fs::read_to_string(&chat_path)
                .expect("chat file")
                .lines()
                .skip(1)
                .map(str::to_owned)
                .collect();
            std::fs::write(&chat_path, format!("{}\n", kept.join("\n"))).expect("drop the system line");
            let summary_path = child_session_dir.join("summary.json");
            let mut summary_json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&summary_path).expect("summary"))
                    .expect("summary json");
            summary_json["num_chat_messages"] = kept.len().into();
            std::fs::write(&summary_path, serde_json::to_vec_pretty(&summary_json).expect("encode"))
                .expect("legacy summary");
            while gateway_rx.try_recv().is_ok() {}

            assert_eq!(
                backend
                    .send_active_message(
                        ActiveAgentMessageRequest::try_new(&id, "continue").expect("wake request")
                    )
                    .await,
                ActiveAgentMessageOutcome::NotActiveOrFinalizing
            );
            backend
                .query(&id, true, Some(5_000))
                .await
                .expect("restored prior snapshot");
            drop(backend);
            coordinator.await.expect("coordinator");
            usage_ack.abort();

            let aborted_chat = std::fs::read_to_string(&chat_path).expect("chat after the abort");
            let stored_head = chat_file_system_head(&aborted_chat);
            assert!(
                stored_head.contains(SUBAGENT_PROMPT_MARK),
                "precondition: the aborted legacy child's chat file starts with the subagent prompt"
            );
            let stored_system_prompt_txt =
                std::fs::read_to_string(child_session_dir.join("system_prompt.txt")).unwrap_or_default();
            eprintln!(
                "memory sections before load: stored chat head <memory>={} system_prompt.txt <memory>={}",
                has_memory_section_marker(&stored_head),
                has_memory_section_marker(&stored_system_prompt_txt)
            );

            // Make the stored Current Date stale.
            let stale_chat = regex_replace_current_date(&aborted_chat);
            assert_ne!(stale_chat, aborted_chat, "fixture: the stored prompt has a Current Date");
            std::fs::write(&chat_path, &stale_chat).expect("stale date");

            // (a3)/(b3): persist the model the interactive load restores (grok-4.7), so the load's
            // model restore has nothing to switch and its prompt rewrite does not run.
            {
                let mut summary_json: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&summary_path).expect("summary")).expect("summary json");
                summary_json["current_model_id"] = serde_json::Value::String("grok-4.7".into());
                std::fs::write(&summary_path, serde_json::to_vec_pretty(&summary_json).expect("encode")).expect("set model");
            }
            // Interactive `session/load` by id.
            use acp::Agent as _;
            use crate::agent::config::Config as AgentConfig;
            use xai_grok_login::{AuthManager, GrokComConfig};
            let auth_dir = tempfile::tempdir().expect("auth dir");
            let auth_manager = std::sync::Arc::new(AuthManager::new(
                auth_dir.path(),
                GrokComConfig::default(),
            ));
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let agent = crate::agent::mvp_agent::MvpAgent::new(
                GatewaySender::new(tx),
                &AgentConfig::default(),
                auth_manager,
                None,
                None,
            )
            .expect("valid test config");
            agent
                .initialize(acp::InitializeRequest::new(acp::ProtocolVersion::V1))
                .await
                .expect("initialize");
            let loaded = agent
                .load_session(
                    acp::LoadSessionRequest::new(
                        acp::SessionId::new(id.clone()),
                        std::path::PathBuf::from(&child_cwd),
                    )
                    .meta(
                        serde_json::json!({ "noReplay": true })
                            .as_object()
                            .cloned(),
                    ),
                )
                .await;
            let loaded = loaded.expect("session/load by id");
            let _ = loaded;
            let handle = agent
                .resident_handle(&acp::SessionId::new(id.clone()))
                .expect("loaded session is resident");
            let conversation = handle.chat_state_handle.get_conversation().await;
            let head = match conversation.first() {
                Some(ConversationItem::System(sys)) => sys.content.to_string(),
                other => format!("{other:?}"),
            };
            eprintln!(
                "memory sections after load: loaded head <memory>={} subagent mark={}",
                has_memory_section_marker(&head),
                head.contains(SUBAGENT_PROMPT_MARK)
            );
            assert!(
                aborted_chat.contains(SUBAGENT_PROMPT_MARK),
                "fixture: the aborted legacy child's chat file holds the wake-installed subagent prompt"
            );
            assert!(
                !head.contains(SUBAGENT_PROMPT_MARK),
                "the interactive reload kept the wake-installed subagent system prompt"
            );
            assert!(
                !head.contains("Current Date: 2001-02-03") && !stale_in_conversation(&conversation),
                "the interactive reload kept a stale Current Date"
            );
        })
        .await;
}

/// The content of the chat file's first line when it is a System item (empty otherwise).
fn chat_file_system_head(chat: &str) -> String {
    let Some(first) = chat.lines().next() else {
        return String::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(first) else {
        return String::new();
    };
    if value["type"] != "system" {
        return String::new();
    }
    value["content"].as_str().unwrap_or("").to_string()
}

/// Same marker as `has_memory_section` (prompt_build.rs:366-368).
fn has_memory_section_marker(prompt: &str) -> bool {
    prompt.contains("\n<memory>\n")
}
