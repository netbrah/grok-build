use super::super::support::*;
fn at<T>(xs: &[T], i: usize) -> &T {
    let Some(x) = xs.get(i) else {
        panic!("expected index {i}, len {}", xs.len());
    };
    x
}
use super::super::*;
use super::{AutoCompactTriggerInfo, SuppressReason};
use crate::session::SwitchContextWindow;
use crate::session::acp_session::McpReminderMode;
use crate::terminal::AsyncTerminalRunner;
use crate::terminal::runner::{TerminalError, TerminalRunRequest, TerminalRunResult};
use std::sync::OnceLock;
use std::sync::atomic::Ordering::Relaxed;
use tokio::sync::mpsc;
use xai_grok_paths::AbsPathBuf;
use xai_grok_workspace::file_system::MockFs;
use xai_grok_workspace::permission::PermissionHandle;
#[derive(Debug)]
struct DummyTerminal;
#[async_trait::async_trait]
impl AsyncTerminalRunner for DummyTerminal {
    async fn run(&self, _request: TerminalRunRequest) -> Result<TerminalRunResult, TerminalError> {
        Err(TerminalError::Other("dummy terminal".into()))
    }
}
async fn create_test_actor(
    total_tokens: u64,
    context_window: u64,
    threshold_percent: u8,
    gateway_tx: mpsc::UnboundedSender<xai_acp_lib::AcpClientMessage>,
    persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
) -> SessionActor {
    let cwd = AbsPathBuf::new(std::path::PathBuf::from("/tmp")).unwrap();
    let fs = Arc::new(MockFs::new(cwd.to_path_buf()));
    let terminal = Arc::new(DummyTerminal {});
    let (hunk_tx, _hunk_rx) = tokio::sync::mpsc::unbounded_channel();
    let hunk_tracker_handle = xai_hunk_tracker::HunkTrackerActor::spawn(
        "test-auto-compact".to_string(),
        cwd.to_path_buf(),
        hunk_tx,
        xai_hunk_tracker::TrackingMode::AgentOnly,
        tokio_util::sync::CancellationToken::new(),
    );
    let tool_context = ToolContext::new(cwd.clone(), None, None, fs, terminal, hunk_tracker_handle);
    let state = TokioMutex::new(State {
        running_task: None,
        finalization_gate: Default::default(),
        message_delivery: Default::default(),
        pending_inputs: VecDeque::new(),
        edit_holds: HashMap::new(),
        pending_notifications: Vec::new(),
        notifications_suppressed: false,
        rewindable: false,
        front_message_committed: false,
        hook_block_hold: Default::default(),
        nudges_used_this_session: 0,
    });
    let (chat_event_tx, _chat_event_rx) = tokio::sync::mpsc::unbounded_channel();
    let (event_tx, _event_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::session::replay_events::SessionEvent>();
    let chat_state_handle = xai_chat_state::ChatStateActor::spawn(
        vec![],
        xai_grok_sampling_types::SamplingConfig {
            base_url: "http://localhost".to_string(),
            model: "test".to_string(),
            context_window: std::num::NonZeroU64::new(context_window)
                .expect("test context_window must be non-zero"),
            ultra_wire_effort: None,
            cache_ttl: None,
            thinking_replay: None,
            top_k: None,
            stop_sequences: None,
            disable_parallel_tool_use: None,
            tool_cache_breakpoint: None,
            supports_search_tool: false,
            server_tools: None,
            mcp_servers: None,
            mcp_toolset_server: None,
            ..Default::default()
        },
        Box::new(xai_chat_state::NullChatPersistence),
        chat_event_tx,
        tokio_util::sync::CancellationToken::new(),
    );
    chat_state_handle.record_token_usage(total_tokens);
    SessionActor {
        pending_native_agent_messages: Default::default(),
        pending_worker_time_reminders: Default::default(),
        vcs_root: None,
        transient_retry_enabled: true,
        transient_retries_prompt_total: std::cell::Cell::new(0),
        switches: Default::default(),
        transient_episode_start: std::cell::Cell::new(None),
        status_wake: Default::default(),
        unattributed_background_usage: std::sync::atomic::AtomicBool::new(false),
        session_info: SessionInfo {
            id: acp::SessionId::new("test-auto-compact"),
            cwd: cwd.as_str().to_string(),
        },
        auth_method_id: test_auth_method_id("test-auth"),
        model_auth_memo: std::cell::RefCell::new(None),
        attribution_callback: None,
        auth_manager: None,
        is_chat_kind: false,
        state,
        notifications: NotificationSender::for_tests(
            GatewaySender::new(gateway_tx),
            persistence_tx,
        ),
        permissions: PermissionHandle::allow_all(),
        tool_context,
        deny_read_globs: Vec::new(),
        mcp_state: Arc::new(TokioMutex::new(McpState::new(vec![]))),
        mcp_strategy: std::cell::Cell::new(McpInitStrategy::Blocking),
        delivery_tools: std::cell::RefCell::new(Vec::new()),
        attach_non_interactive: std::rc::Rc::new(std::cell::Cell::new(false)),
        chat_state_handle,
        current_prompt_id: std::sync::Arc::new(std::sync::Mutex::new(None)),
        active_work: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        pending_interactions: std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::HashMap::new(),
        )),
        telemetry_enabled: false,
        supports_backend_search: std::cell::Cell::new(false),
        tool_overrides: std::cell::RefCell::new(None),
        resolved_tool_overrides: std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        compactions_remaining: std::cell::Cell::new(None),
        compaction_at_tokens: std::cell::Cell::new(None),
        doom_loop_recovery: None,
        doom_loop_turn_tally: Default::default(),
        file_state_tracker: Arc::new(FileStateTracker::new()),
        rewind_pending_prompt: std::sync::Mutex::new(None),
        startup_hints: StartupHints::default(),
        forked_tool_override: None,
        compaction: test_compaction_config(threshold_percent),
        long_reasoning_reminder: crate::session::long_reasoning_reminder::LongReasoningReminder {
            enabled: false,
            tokens: crate::session::long_reasoning_reminder::DEFAULT_TOKENS,
            delay: crate::session::long_reasoning_reminder::DEFAULT_DELAY,
        },
        long_reasoning_turn_state: Default::default(),
        memory: crate::session::memory_state::SessionMemory {
            configured_mode: None,
            routes: Default::default(),
            capture_routes: Default::default(),
            v2_config: Default::default(),
            v2_status: None,
            configured_storage: None,
            process_disabled: false,
            config_opt_out: false,
            v2_legacy_carryover: false,
            prompt_sync_pending: std::sync::atomic::AtomicBool::new(false),
            flush_config: crate::config::MemoryFlushConfig::default(),
            is_flushing: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            capture_worker: std::cell::RefCell::new(None),
            dream_workers: crate::session::memory_state::V2DreamWorkers::default(),
            last_capture_failure: std::cell::RefCell::new(None),
            last_flush_compaction: std::sync::atomic::AtomicU64::new(0),
            storage: std::cell::RefCell::new(None),
            save_on_end: true,
            backend_params: None,
            initial_injection_config: Default::default(),
            context_injected: std::sync::atomic::AtomicBool::new(false),
            transcript_reader: std::sync::Arc::new(
                crate::session::memory::transcript_reader::JsonlTranscriptReader,
            ),
            flush_count: std::sync::atomic::AtomicU64::new(0),
            last_flush_content: std::cell::RefCell::new(None),
            flush_success_count: std::sync::atomic::AtomicU64::new(0),
            flush_error_count: std::sync::atomic::AtomicU64::new(0),
            search_counter: std::cell::RefCell::new(None),
            injection_count: std::sync::atomic::AtomicU64::new(0),
            compaction_recovery_count: std::sync::atomic::AtomicU64::new(0),
            chunks_added: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            init_reindex_handle: std::cell::RefCell::new(None),
            dream_config: Default::default(),
            dream_count: std::sync::atomic::AtomicU64::new(0),
            dream_success_count: std::sync::atomic::AtomicU64::new(0),
            dream_error_count: std::sync::atomic::AtomicU64::new(0),
            token_totals: Default::default(),
        },
        session_start: std::time::Instant::now(),
        inference_idle_timeout: std::time::Duration::from_secs(300),
        uncharged_401_park_enabled: true,
        max_retries: 3,
        rate_limit_waits: crate::session::acp_session::RateLimitWaitConfig::default(),
        max_turns: None,
        pending_interjections: InterjectionBuffer::new(),
        pending_skill_reminders: Mutex::new(Vec::new()),
        idle_flush_timeout: None,
        dream_check_timeout: None,
        last_idle_flush_conversation_len: std::sync::atomic::AtomicUsize::new(0),
        event_tx,
        buffering_settings: None,
        client_identifier: None,
        origin_client: None,
        feedback_manager: Arc::new(FeedbackManager::local_only("test-session")),
        upload_queue: Arc::new(OnceLock::new()),
        sync_loop_cancel: None,
        agent: std::cell::RefCell::new(test_agent_default().await),
        last_reported_branch: std::sync::Arc::new(parking_lot::Mutex::new(None)),
        git_head_enabled: false,
        status_line_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        models_manager: Default::default(),
        display_cwd: std::sync::OnceLock::new(),
        active_agent_type: parking_lot::Mutex::new(None),
        queue_exit_reminder_on_approved_exit: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        emit_local_background_tasks: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        active_skill: parking_lot::Mutex::new(None),
        current_prompt_mode: Arc::new(parking_lot::Mutex::new(PromptMode::Agent)),
        turn_start_prompt_mode: parking_lot::Mutex::new(PromptMode::Agent),
        turn_prompt_mode: Arc::new(parking_lot::Mutex::new(PromptMode::Agent)),
        plan_mode: Arc::new(parking_lot::Mutex::new(
            crate::session::plan_mode::PlanModeTracker::new(std::path::PathBuf::from(
                "/tmp/test-session",
            )),
        )),
        goal_enabled: false,
        background_workflows_enabled: false,
        goal_harness_enabled: std::sync::atomic::AtomicBool::new(false),
        goal_harness_availability_reconciled: std::sync::atomic::AtomicBool::new(false),
        goal_tracker: Arc::new(parking_lot::Mutex::new(
            crate::session::goal_tracker::GoalTracker::new(std::path::PathBuf::from(
                "/tmp/test-session",
            )),
        )),
        goal_turn_task_ids: parking_lot::Mutex::new(std::collections::HashSet::new()),
        goal_continuation_streak: std::sync::atomic::AtomicU32::new(0),
        goal_blocked_streak: std::sync::atomic::AtomicU32::new(0),
        goal_update_rx: std::cell::RefCell::new(None),
        goal_update_tx: tokio::sync::mpsc::unbounded_channel().0,
        workflow_manager: crate::session::workflow::manager::WorkflowManager::test_bundle().0,
        workflow_launch_tx: tokio::sync::mpsc::unbounded_channel().0,
        goal_classifier_enabled: false,
        goal_planner_enabled: false,
        goal_summary_enabled: false,
        length_salvage_remote_budget: None,
        goal_verifier_skeptic_count: 1,
        goal_role_models: Default::default(),
        goal_use_current_model_only: false,
        goal_classifier_max_runs: crate::session::goal_classifier::GOAL_CLASSIFIER_MAX_RUNS_DEFAULT,
        goal_strategist_every: 5,
        goal_reverify_after: crate::session::acp_session::GOAL_REVERIFY_AFTER_DEFAULT,
        goal_plan_reconciled: std::sync::atomic::AtomicBool::new(false),
        pending_classifier_completions: parking_lot::Mutex::new(std::collections::VecDeque::new()),
        goal_classifier_in_flight: std::sync::atomic::AtomicBool::new(false),
        managed_mcp_handle: Default::default(),
        initial_client_mcp_servers: Default::default(),
        tool_metadata_snapshot: Arc::new(std::sync::Mutex::new(Default::default())),
        mcp_announcements: Default::default(),
        mcp_reminder_mode: McpReminderMode::Delta,
        mcp_reminder_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        mcp_connecting_reminder_injected: std::cell::Cell::new(false),
        mcp_refresh_gate: Arc::new(tokio::sync::Mutex::new(())),
        user_input_generation: std::sync::atomic::AtomicU64::new(0),
        laziness_debug_log: None,
        last_live_orphan_reconcile: std::cell::Cell::new(None),
        deferred_prefix: DeferredPrefix::new(),
        mcp_startup_waits: Default::default(),
        mcp_init_tasks: Default::default(),
        weak_self: std::sync::Weak::new(),
        startup_tasks: Default::default(),
        extension_registry: xai_agent_lifecycle::LocalExtensionRegistry::default(),
        last_announced_local_date: std::cell::Cell::new(chrono::Local::now().date_naive()),
        prefix_carries_fallback_date: std::cell::Cell::new(false),
        last_search_prompt_index: std::sync::atomic::AtomicI64::new(-1),
        last_api_request_at: std::sync::atomic::AtomicI64::new(0),
        hook_registry: std::cell::RefCell::new(None),
        hook_disabled: Default::default(),
        turn_report: Default::default(),
        turn_abort: Default::default(),
        turn_end_tx: Default::default(),
        client_hooks: Default::default(),
        hook_resolved_workspace_root: String::new(),
        hook_load_errors: std::cell::RefCell::new(Vec::new()),
        plugin_registry: std::cell::RefCell::new(None),
        plugin_registry_handle: None,
        events: crate::session::events::EventTracker::new(std::path::Path::new("/tmp")),
        observability_bridge: noop_observability_bridge(),
        current_turn_number: std::cell::Cell::new(0),
        turn_phases: std::sync::Arc::default(),
        last_recap_main_turn: std::cell::Cell::new(0),
        recap_in_flight: std::cell::Cell::new(false),
        recap_epoch: std::cell::Cell::new(0),
        turn_summary_task: std::cell::RefCell::new(None),
        turn_summary_generation: std::cell::Cell::new(0),
        title_refresh_task: std::cell::RefCell::new(None),
        title_refresh_generation: std::cell::Cell::new(0),
        next_title_refresh_idx: std::cell::Cell::new(0),
        turn_summary_enabled: false,
        title_refresh_enabled: false,
        session_turn_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        streaming_turn_capture: parking_lot::Mutex::new(
            crate::session::acp_session::StreamingTurnCapture::default(),
        ),
        stream_apply_span: parking_lot::Mutex::new(None),
        current_turn_span_id: parking_lot::Mutex::new(None),
        turn_stream_drained: parking_lot::Mutex::new(std::collections::HashMap::new()),
        pending_image_strip: parking_lot::Mutex::new(std::collections::HashMap::new()),
        pending_model_bound_strip: parking_lot::Mutex::new(HashMap::new()),
        image_strip_rewrite_barrier: ImageStripRewriteBarrier::new(),
        sampler_handle: xai_grok_sampler::SamplerHandle::noop(),
        sampling_gate: None,
        rebuild_spec: crate::session::agent_rebuild::test_rebuild_spec_default(),
        image_description_model: crate::test_support::TEST_MODEL.to_owned(),
        image_describe_cache: Arc::new(crate::session::image_describe::ImageDescribeCache::new()),
        subagent_token_records: parking_lot::Mutex::new(std::collections::HashMap::new()),
        workspace_ops: xai_grok_workspace::WorkspaceOps::for_test(),
        trace_config_template: std::cell::RefCell::new(None),
    }
}
/// Suppression gates both AUTO paths; the reset scope depends on the reason.
/// `other` clears next turn, `credit_block` holds until a successful model call, `size` is sticky until a full reset (success/rewind/model switch).
#[tokio::test(flavor = "current_thread")]
async fn suppression_gates_and_reset_is_reason_scoped() {
    use crate::session::compaction_config::{SUPPRESS_NONE, SUPPRESS_TURN, SUPPRESS_UNTIL_SUCCESS};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(214_000, 200_000, 85, gateway_tx, persistence_tx).await;
            let err = api_error_with_context_window(200_000);
            assert!(actor.check_auto_compact_needed().await.is_some());
            assert!(actor.should_compact_on_error(&err).await);
            actor
                .suppress_auto_compaction(SuppressReason::Other, "", 1_000, 200_000)
                .await;
            assert!(actor.check_auto_compact_needed().await.is_none());
            assert!(!actor.should_compact_on_error(&err).await);
            let _ = actor.compaction.auto_compact_suppressed.compare_exchange(
                SUPPRESS_TURN,
                SUPPRESS_NONE,
                Relaxed,
                Relaxed,
            );
            assert!(actor.check_auto_compact_needed().await.is_some());
            actor
                .suppress_auto_compaction(SuppressReason::CreditBlock, "", 1_000, 200_000)
                .await;
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_UNTIL_SUCCESS
            );
            assert!(actor.check_auto_compact_needed().await.is_none());
            assert!(!actor.should_compact_on_error(&err).await);
            let _ = actor.compaction.auto_compact_suppressed.compare_exchange(
                SUPPRESS_TURN,
                SUPPRESS_NONE,
                Relaxed,
                Relaxed,
            );
            assert!(
                actor.check_auto_compact_needed().await.is_none(),
                "credit-block suppression must survive the per-turn reset"
            );
            let _ = actor.compaction.auto_compact_suppressed.compare_exchange(
                SUPPRESS_UNTIL_SUCCESS,
                SUPPRESS_NONE,
                Relaxed,
                Relaxed,
            );
            assert!(actor.check_auto_compact_needed().await.is_some());
            actor
                .suppress_auto_compaction(SuppressReason::Size, "", 1_000, 200_000)
                .await;
            assert!(actor.check_auto_compact_needed().await.is_none());
            let _ = actor.compaction.auto_compact_suppressed.compare_exchange(
                SUPPRESS_TURN,
                SUPPRESS_NONE,
                Relaxed,
                Relaxed,
            );
            assert!(
                actor.check_auto_compact_needed().await.is_none(),
                "sticky suppression must survive the per-turn reset"
            );
            actor
                .compaction
                .auto_compact_suppressed
                .store(SUPPRESS_NONE, Relaxed);
            assert!(actor.check_auto_compact_needed().await.is_some());
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn schema_rejection_suppresses_auto_compaction_on_later_turns() {
    use crate::session::compaction_config::{SUPPRESS_NONE, SUPPRESS_STICKY, SUPPRESS_TURN};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(
                    214_000,
                    200_000,
                    85,
                    gateway_tx,
                    persistence_tx,
                )
                .await;
            let schema = r#"{"error":{"message":"the summary request does not match the schema","type":"invalid_request_error"}}"#;
            assert_eq!(
                SessionActor::classify_suppress_reason(schema),
                SuppressReason::Schema
            );
            assert_eq!(
                SessionActor::classify_suppress_reason("mock upstream failure 400"),
                SuppressReason::Other
            );
            actor
                .suppress_auto_compaction(SuppressReason::Schema, "", 1_000, 200_000)
                .await;
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_STICKY
            );
            assert!(actor.check_auto_compact_needed().await.is_none());
            let _ = actor
                .compaction
                .auto_compact_suppressed
                .compare_exchange(SUPPRESS_TURN, SUPPRESS_NONE, Relaxed, Relaxed);
            assert!(
                actor.check_auto_compact_needed().await.is_none(),
                "a schema rejection must keep auto-compaction off after the turn resets"
            );
            actor.compaction.auto_compact_suppressed.store(SUPPRESS_NONE, Relaxed);
            actor
                .suppress_auto_compaction(SuppressReason::Other, "", 1_000, 200_000)
                .await;
            let _ = actor
                .compaction
                .auto_compact_suppressed
                .compare_exchange(SUPPRESS_TURN, SUPPRESS_NONE, Relaxed, Relaxed);
            assert!(
                actor.check_auto_compact_needed().await.is_some(),
                "a plain summary failure must let the next turn compact"
            );
        })
        .await;
}
/// The background two-pass prefire is an AUTO trigger: suppression must gate
/// it (else it silently re-sends the doomed request) and resets re-enable it.
#[tokio::test(flavor = "current_thread")]
async fn suppression_gates_prefire_two_pass() {
    use crate::session::compaction_config::{SUPPRESS_NONE, SUPPRESS_TURN};
    use std::sync::atomic::Ordering::Relaxed;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(160_000, 200_000, 85, gateway_tx, persistence_tx).await;
            assert!(actor.should_prefire_two_pass().await);
            actor
                .suppress_auto_compaction(SuppressReason::Size, "", 1_000, 200_000)
                .await;
            assert!(
                !actor.should_prefire_two_pass().await,
                "suppressed prefire must not fire"
            );
            actor
                .compaction
                .auto_compact_suppressed
                .store(SUPPRESS_NONE, Relaxed);
            assert!(actor.should_prefire_two_pass().await);
            actor
                .suppress_auto_compaction(SuppressReason::Other, "", 1_000, 200_000)
                .await;
            assert!(!actor.should_prefire_two_pass().await);
            let _ = actor.compaction.auto_compact_suppressed.compare_exchange(
                SUPPRESS_TURN,
                SUPPRESS_NONE,
                Relaxed,
                Relaxed,
            );
            assert!(actor.should_prefire_two_pass().await);
        })
        .await;
}
/// A model switch clears suppression the switch (or the fresh budget-driven trigger) can resolve — sticky size/schema and a stale per-turn `other` — so the gates re-evaluate against the new window.
/// Account-state credit/auth is covered by `model_switch_keeps_account_state_suppression`.
#[tokio::test(flavor = "current_thread")]
async fn model_switch_clears_sticky_suppression() {
    use crate::session::compaction_config::{PreviousModelInfo, SUPPRESS_NONE};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await);
            for reason in [SuppressReason::Size, SuppressReason::Other] {
                actor
                    .suppress_auto_compaction(reason, "", 1_000, 200_000)
                    .await;
                assert_ne!(
                    actor.compaction.auto_compact_suppressed.load(Relaxed),
                    SUPPRESS_NONE,
                    "{reason:?} should set suppression"
                );
                actor.compaction.previous_model.set(Some(PreviousModelInfo {
                    model_slug: "old-small-model".to_string(),
                    context_window: 100_000,
                }));
                actor
                    .maybe_compact_on_model_switch()
                    .await
                    .expect("non-auth model-switch path must not abort");
                assert_eq!(
                    actor.compaction.auto_compact_suppressed.load(Relaxed),
                    SUPPRESS_NONE,
                    "model switch must clear {reason:?} suppression so the gates re-evaluate"
                );
            }
        })
        .await;
}
/// Model switch must not clear credit/auth suppress or compact under it.
#[tokio::test(flavor = "current_thread")]
async fn model_switch_keeps_account_state_suppression() {
    use crate::session::compaction_config::{
        PreviousModelInfo, SUPPRESS_AUTH, SUPPRESS_UNTIL_SUCCESS,
    };
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(214_000, 200_000, 85, gateway_tx, persistence_tx).await);
            for (reason, expected) in [
                (SuppressReason::CreditBlock, SUPPRESS_UNTIL_SUCCESS),
                (SuppressReason::Auth, SUPPRESS_AUTH),
            ] {
                actor
                    .suppress_auto_compaction(reason, "", 1_000, 200_000)
                    .await;
                assert_eq!(
                    actor.compaction.auto_compact_suppressed.load(Relaxed),
                    expected,
                    "{reason:?} suppress state"
                );
                actor.compaction.previous_model.set(Some(PreviousModelInfo {
                    model_slug: "old-big-model".to_string(),
                    context_window: 400_000,
                }));
                actor
                    .maybe_compact_on_model_switch()
                    .await
                    .expect("suppressed model-switch path must not abort");
                assert_eq!(
                    actor.compaction.auto_compact_suppressed.load(Relaxed),
                    expected,
                    "model switch must NOT clear {reason:?} suppression"
                );
                actor
                    .compaction
                    .auto_compact_suppressed
                    .store(crate::session::compaction_config::SUPPRESS_NONE, Relaxed);
            }
        })
        .await;
}
/// Auth suppress clears on credential recovery, not on a model 200.
#[tokio::test(flavor = "current_thread")]
async fn auth_suppress_clears_on_credential_recovery() {
    use crate::session::compaction_config::{SUPPRESS_AUTH, SUPPRESS_NONE};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await;
            actor
                .suppress_auto_compaction(SuppressReason::Auth, "", 1_000, 200_000)
                .await;
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_AUTH
            );
            assert!(actor.check_auto_compact_needed().await.is_none());
            actor.clear_auth_compact_suppression();
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE
            );
            assert!(actor.check_auto_compact_needed().await.is_some());
        })
        .await;
}
/// Auth recovery must not clear credit suppress.
#[tokio::test(flavor = "current_thread")]
async fn clear_auth_suppress_leaves_credit_suppress() {
    use crate::session::compaction_config::SUPPRESS_UNTIL_SUCCESS;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await;
            actor
                .suppress_auto_compaction(SuppressReason::CreditBlock, "", 1_000, 200_000)
                .await;
            actor.clear_auth_compact_suppression();
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_UNTIL_SUCCESS,
                "credential recovery must not clear a credit-block suppress"
            );
        })
        .await;
}
/// After /login, clearing auth suppress must re-enable pre-sampling compact before the next sample.
/// This ordering broke when prepare_sampler ran after the gate.
#[tokio::test(flavor = "current_thread")]
async fn clear_auth_suppress_rearms_pre_sampling_compact_gate() {
    use crate::session::compaction_config::SUPPRESS_AUTH;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await;
            actor
                .suppress_auto_compaction(SuppressReason::Auth, "", 1_000, 200_000)
                .await;
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_AUTH
            );
            assert!(
                actor.check_auto_compact_needed().await.is_none(),
                "auth suppress must block pre-sampling compact"
            );
            actor.clear_auth_compact_suppression();
            assert!(
                actor.check_auto_compact_needed().await.is_some(),
                "after credential recovery, pre-sampling compact must re-arm"
            );
        })
        .await;
}
#[test]
fn is_auth_compact_error_classifies_401_messages() {
    let auth =
        acp::Error::internal_error().data("compact failed: API error (status 401 Unauthorized)");
    assert!(SessionActor::is_auth_compact_error(&auth));
    let credit = acp::Error::internal_error().data("compact failed: out of credits");
    assert!(!SessionActor::is_auth_compact_error(&credit));
    let size = acp::Error::internal_error()
        .data("compact failed: The prompt is too long for this model's context window.");
    assert!(!SessionActor::is_auth_compact_error(&size));
}
#[tokio::test(flavor = "current_thread")]
async fn surface_compact_auth_failure_emits_reauthable_retry_state() {
    use crate::extensions::notification::SessionUpdate as XaiSessionUpdate;
    use crate::session::storage::SessionUpdate;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(10_000, 200_000, 85, gateway_tx, persistence_tx).await;
            let err = acp::Error::internal_error()
                .data("compact failed: API error (status 401 Unauthorized)");
            let out = actor.surface_compact_auth_failure(err).await;
            assert_eq!(out.code, acp::Error::auth_required().code);
            let mut saw_retry_auth = false;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(SessionUpdate::Xai(notif)) = msg
                    && let XaiSessionUpdate::RetryState(
                        crate::extensions::notification::RetryState::Failed {
                            error_type,
                            message,
                        },
                    ) = &notif.update
                {
                    assert_eq!(error_type, "auth");
                    assert!(
                        message.contains("Unauthorized (401)") || message.contains("401"),
                        "message={message}"
                    );
                    saw_retry_auth = true;
                }
            }
            assert!(
                saw_retry_auth,
                "expected RetryState::Failed auth notification"
            );
        })
        .await;
}
/// The suppression notification text is tailored to the failure reason; the unclassified `Other` bucket carries the normalized real error.
#[test]
fn suppression_notification_message_is_reason_specific() {
    let msg = SessionActor::suppress_notification_message;
    let detail = "compact failed: API error (status 500 Internal Server Error)";
    assert_eq!(
        msg(SuppressReason::CreditBlock, detail),
        "out of credits or over your spending limit. Add credits and retry."
    );
    assert_eq!(
        msg(SuppressReason::Auth, detail),
        "authentication problem — re-authenticate using /login and retry."
    );
    assert_eq!(
        msg(SuppressReason::Size, detail),
        "this conversation is too large to compact."
    );
    assert_eq!(
        msg(SuppressReason::Schema, detail),
        "this conversation can't be summarized."
    );
    assert_eq!(
        msg(SuppressReason::Other, detail),
        "it'll retry on the next turn, or start a new session using /new.\n\
         API error (status 500 Internal Server Error)"
    );
    assert_eq!(
        msg(SuppressReason::Other, ""),
        "it'll retry on the next turn, or start a new session using /new."
    );
    assert_eq!(
        msg(SuppressReason::Other, " \n\t "),
        "it'll retry on the next turn, or start a new session using /new."
    );
    let long_detail = format!("compact failed: {}", "x".repeat(600));
    let truncated = msg(SuppressReason::Other, &long_detail);
    let (headline, detail_line) = truncated.split_once('\n').expect("two-line composition");
    assert_eq!(
        headline,
        "it'll retry on the next turn, or start a new session using /new."
    );
    assert!(
        detail_line.starts_with('x'),
        "detail line starts with the capped detail (no indent): {detail_line}"
    );
    assert!(
        !detail_line.contains(&"x".repeat(400)),
        "detail must be truncated: {} chars",
        detail_line.len()
    );
    assert!(
        detail_line.ends_with('…'),
        "truncation marker: {detail_line}"
    );
}
/// The suppress transition emits one `AutoCompactFailed` carrying exactly the composed, scrubbed message.
#[tokio::test(flavor = "current_thread")]
async fn suppression_emits_composed_notification() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(10_000, 200_000, 85, gateway_tx, persistence_tx).await;
            let Some(&(service, replacement)) =
                crate::sampling::error::SERVICE_NAME_REWRITES.first()
            else {
                panic!("SERVICE_NAME_REWRITES must be non-empty");
            };
            let detail = format!("compact failed: {service}: upstream timeout");
            actor
                .suppress_auto_compaction(SuppressReason::Other, &detail, 1_000, 200_000)
                .await;
            let mut text = None;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(crate::session::storage::SessionUpdate::Xai(notif)) =
                    msg
                    && let crate::extensions::notification::SessionUpdate::AutoCompactFailed {
                        error,
                    } = &notif.update
                {
                    text = Some(error.clone());
                }
            }
            let text = text.expect("expected an AutoCompactFailed notification");
            assert_eq!(
                text,
                SessionActor::suppress_notification_message(SuppressReason::Other, &detail)
            );
            assert!(
                !text.contains(service),
                "service names must never reach the notification: {text}"
            );
            assert!(
                text.contains(&format!("{replacement}: upstream timeout")),
                "scrubbed detail must survive: {text}"
            );
        })
        .await;
}
async fn spawn_deterministic_400_server() -> String {
    spawn_status_body_server(
        400,
        r#"{"error":{"type":"invalid_request_error","message":"bad schema"}}"#,
    )
    .await
}
async fn spawn_deterministic_401_server() -> String {
    spawn_status_body_server(
        401,
        r#"{"error":{"type":"authentication_error","message":"Unauthorized (401)"}}"#,
    )
    .await
}
async fn spawn_transient_500_server() -> String {
    spawn_status_body_server(
        500,
        r#"{"error":{"type":"internal_error","message":"upstream exploded"}}"#,
    )
    .await
}
async fn spawn_status_body_server(status: u16, body: &'static str) -> String {
    spawn_capturing_status_body_server(status, body).await.0
}
/// Like [`spawn_status_body_server`] but also captures each request body (in
/// arrival order), for tests that assert how many attempts a flow made and
/// what each attempt sent.
async fn spawn_capturing_status_body_server(
    status: u16,
    body: &'static str,
) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let status_line = match status {
        400 => "400 Bad Request",
        401 => "401 Unauthorized",
        413 => "413 Payload Too Large",
        500 => "500 Internal Server Error",
        other => panic!("add status line for {other}"),
    };
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&captured);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let sink = Arc::clone(&sink);
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                let request_body = loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break String::new(),
                        Ok(n) => {
                            let Some(chunk) = buf.get(..n) else {
                                break String::new();
                            };
                            raw.extend_from_slice(chunk);
                        }
                    }
                    if let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let Some(header_bytes) = raw.get(..header_end) else {
                            break String::new();
                        };
                        let headers = String::from_utf8_lossy(header_bytes).to_ascii_lowercase();
                        let content_length: usize = headers
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        let body_start = header_end + 4;
                        if let Some(body) = raw.get(body_start..body_start + content_length) {
                            break String::from_utf8_lossy(body).into_owned();
                        }
                    }
                };
                sink.lock().unwrap().push(request_body);
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), captured)
}
fn switch_target_config(model: &str, base_url: String) -> xai_grok_sampler::SamplerConfig {
    xai_grok_sampler::SamplerConfig {
        api_key: Some("test-key".to_string()),
        base_url,
        model: model.to_string(),
        context_window: 256_000,
        api_backend: crate::sampling::ApiBackend::Responses,
        ..Default::default()
    }
}
/// All renderable text of a conversation (system content, user text parts,
/// assistant content) — the assertion surface for "the summary message
/// replaced the history" vs "nothing was compacted".
fn conversation_text(items: &[ConversationItem]) -> String {
    let mut out = String::new();
    for item in items {
        match item {
            ConversationItem::System(sys) => out.push_str(&sys.content),
            ConversationItem::User(user) => {
                for part in &user.content {
                    if let xai_grok_sampling_types::ContentPart::Text { text } = part {
                        out.push_str(text);
                    }
                }
            }
            ConversationItem::Assistant(assistant) => out.push_str(&assistant.content),
            _ => {}
        }
    }
    out
}

/// An assistant item minted by `model` — the owner marker the .71
/// switch-time projection reads (`forward_owner_model`).
fn assistant_with_model(content: &str, model: &str) -> ConversationItem {
    let mut item = ConversationItem::assistant(content);
    if let ConversationItem::Assistant(assistant) = &mut item {
        assistant.model_id = Some(model.to_string());
    }
    item
}
/// A switch preserves foreign reasoning and tool history without sampling a summary.
#[tokio::test(flavor = "current_thread")]
async fn family_switch_responses_target_skips_compact_and_preserves_history() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(10_000, 200_000, 85, gateway_tx, persistence_tx).await);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
                ConversationItem::Reasoning(
                    xai_grok_sampling_types::rs::ReasoningItem {
                        id: Some("tco_res-uuid_call-uuid-0".to_string()),
                        summary: vec![],
                        content: None,
                        encrypted_content: Some("tco_SEALEDCIPHERTEXT".to_string()),
                        status: None,
                    }
                    .into(),
                ),
                ConversationItem::assistant_tool_calls(vec![xai_grok_sampling_types::ToolCall {
                    namespace: None,
                    id: std::sync::Arc::<str>::from("call_xai_minted_id"),
                    name: "run_terminal_command".to_string(),
                    arguments: std::sync::Arc::<str>::from(r#"{"command":"ls"}"#),
                }]),
                ConversationItem::ToolResult(xai_grok_sampling_types::ToolResultItem {
                    tool_call_id: "call_xai_minted_id".to_string(),
                    content: std::sync::Arc::<str>::from("file listing"),
                    images: Vec::new(),
                    is_error: false,
                    repair: None,
                }),
                ConversationItem::assistant("done"),
            ]);
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock inference server");
            actor
                .handle_set_session_model(crate::session::SessionModelSwitch {
                    skip_prompt_rewrite: true,
                    ..test_model_switch(switch_target_config("new-model", server.url()))
                })
                .await
                .expect("the switch must succeed");
            assert!(
                server.requests().is_empty(),
                "a /v1/responses target must not fire the preemptive family-switch compact"
            );
            let conversation = actor.chat_state_handle.get_conversation().await;
            assert!(
                conversation
                    .iter()
                    .any(|item| matches!(item, ConversationItem::Reasoning(_))),
                "the foreign reasoning item must survive a Responses-target switch"
            );
            assert!(
                !conversation_text(&conversation)
                    .contains("This session is being continued from a previous conversation"),
                "no continuation summary may replace the intact history"
            );
        })
        .await;
}
/// The Responses projection can re-key foreign reasoning while the stored branch keeps its IDs.
#[tokio::test(flavor = "current_thread")]
async fn family_switch_responses_target_preserves_reasoning_for_projection() {
    use xai_grok_sampling_types::conversation::projection::{
        TargetRoute, model_boundary_class, project_switch_history,
    };
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(10_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let history = vec![
                ConversationItem::system("sys"),
                ConversationItem::user("solve 17*23"),
                ConversationItem::Reasoning(xai_grok_sampling_types::rs::ReasoningItem {
                    id: Some("rs_qwen_res-0".to_string()),
                    summary: vec![xai_grok_sampling_types::rs::SummaryPart::SummaryText(
                        xai_grok_sampling_types::rs::SummaryTextContent {
                            text: "Let me multiply 17 and 23.".to_string(),
                        },
                    )],
                    // The tagged `ReasoningItemContent` is 0.42.1's shape and the only faithful
                    // port, but the `xw_` re-key hashes exactly these bytes
                    // (`projection.rs:487-500`), so the wrap moves the minted id. The only pin
                    // on that id is the `xw_` prefix check below — a known-answer golden is owed
                    // on apex-99sf, so this suite being green is NOT evidence of `xw_` stability.
                    content: Some(vec![
                        xai_grok_sampling_types::rs::ReasoningItemContent::ReasoningText(
                            xai_grok_sampling_types::rs::ReasoningTextContent {
                                text: "17*23 = 17*20 + 17*3 = 340 + 51 = 391.".to_string(),
                            },
                        ),
                    ]),
                    encrypted_content: None,
                    status: None,
                }.into()),
                assistant_with_model("The answer is 391.", "qwen3.8-27b"),
                ConversationItem::user("now divide by 4"),
                ConversationItem::Reasoning(xai_grok_sampling_types::rs::ReasoningItem {
                    id: Some("rs_qwen_res-1".to_string()),
                    summary: vec![xai_grok_sampling_types::rs::SummaryPart::SummaryText(
                        xai_grok_sampling_types::rs::SummaryTextContent {
                            text: "Divide 391 by 4.".to_string(),
                        },
                    )],
                    // Tagged 0.42.1 shape — it moves the `xw_` preimage; see the note on the
                    // first reasoning item of this history.
                    content: Some(vec![
                        xai_grok_sampling_types::rs::ReasoningItemContent::ReasoningText(
                            xai_grok_sampling_types::rs::ReasoningTextContent {
                                text: "391/4 = 97.75.".to_string(),
                            },
                        ),
                    ]),
                    encrypted_content: None,
                    status: None,
                }.into()),
                assistant_with_model("97.75.", "qwen3.8-27b"),
            ];
            actor.chat_state_handle.replace_conversation(history);
            let pre_switch = actor.chat_state_handle.get_conversation().await;
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock inference server");
            actor
                .handle_set_session_model(crate::session::SessionModelSwitch {
                    skip_prompt_rewrite: true,
                    ..test_model_switch(switch_target_config("gpt-5.6-sol", server.url()))
                })
                .await
                .expect("the switch must succeed");
            // (a) the preemptive family-switch compact must be skipped.
            assert!(
                server.requests().is_empty(),
                "a /v1/responses target must not fire the preemptive family-switch compact"
            );
            let post_switch = actor.chat_state_handle.get_conversation().await;
            assert!(
                !conversation_text(&post_switch)
                    .contains("This session is being continued from a previous conversation"),
                "no continuation summary may replace the intact history"
            );
            assert_eq!(
                post_switch
                    .iter()
                    .filter(|item| matches!(item, ConversationItem::Reasoning(_)))
                    .count(),
                2,
                "both foreign reasoning items must survive a Responses-target switch"
            );
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(crate::session::storage::SessionUpdate::Xai(notif)) =
                    msg
                    && let crate::extensions::notification::SessionUpdate::AutoCompactStarted {
                        ..
                    } = &notif.update
                {
                    panic!(
                        "no AutoCompactStarted notification may be emitted \
                         when the compact is skipped"
                    );
                }
            }
            // The projection is a request view. Switching retains the original IDs.
            assert_eq!(serde_json::to_vec(&pre_switch).unwrap(), serde_json::to_vec(&post_switch).unwrap());
            let oracle = project_switch_history(
                &pre_switch,
                "gpt-5.6-sol",
                model_boundary_class("gpt-5.6-sol"),
                None,
                &TargetRoute::new(
                    xai_grok_sampling_types::ApiBackend::Responses,
                    model_boundary_class("gpt-5.6-sol"),
                    xai_grok_sampling_types::SearchAdmission {
                        supports_search_tool: false,
                        has_searchable_tools: false,
                    },
                ),
            )
            .items;
            let pre_reasoning: Vec<_> = pre_switch
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::Reasoning(store) => Some(store),
                    _ => None,
                })
                .collect();
            let oracle_reasoning: Vec<_> = oracle
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::Reasoning(store) => Some(store),
                    _ => None,
                })
                .collect();
            assert_eq!(
                pre_reasoning.len(),
                oracle_reasoning.len(),
                "the projected history must carry the same reasoning items as the oracle"
            );
            for idx in 0..pre_reasoning.len() {
                let got = oracle_reasoning[idx];
                let pre = pre_reasoning[idx];

                assert!(
                    got.id.as_deref().is_some_and(|id| id.starts_with("xw_")),
                    "the T1 re-key must mint an xw_ id, got {:?}",
                    got.id
                );
                assert_eq!(
                    got.mint_tag,
                    pre.mint_tag,
                    "the mint tag must ride the projected item"
                );
            }
        })
        .await;
}
/// Changing wires retains the original branch for lossless replay.
#[tokio::test(flavor = "current_thread")]
async fn family_switch_messages_preserves_canonical_history() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(10_000, 200_000, 85, gateway_tx, persistence_tx).await);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
                ConversationItem::Reasoning(xai_grok_sampling_types::rs::ReasoningItem {
                    id: Some("tco_res-uuid_call-uuid-0".to_string()),
                    summary: vec![],
                    content: None,
                    encrypted_content: Some("tco_SEALEDCIPHERTEXT".to_string()),
                    status: None,
                }.into()),
                ConversationItem::assistant("done"),
            ]);
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock inference server");
            server.set_response("Summary of prior work. ".repeat(30));
            let target = xai_grok_sampler::SamplerConfig {
                api_key: Some("test-key".to_string()),
                base_url: server.url(),
                model: "claude-sonnet-5".to_string(),
                context_window: 256_000,
                api_backend: crate::sampling::ApiBackend::Messages,
                ..Default::default()
            };
            let before = serde_json::to_vec(&actor.chat_state_handle.get_conversation().await).unwrap();
            let original = actor.chat_state_handle.capture_turn_snapshot().await.unwrap();
            actor
                .handle_set_session_model(crate::session::SessionModelSwitch {
                    skip_prompt_rewrite: true,
                    ..test_model_switch(target)
                })
                .await
                .expect("the target wire projects foreign history at send time");
            assert!(server.requests().is_empty());
            let current = actor.chat_state_handle.capture_turn_snapshot().await.unwrap();
            assert_eq!(original.head.branch, current.head.branch);
            assert_eq!(original.head.history_revision, current.head.history_revision);
            assert!(current.head.switch_gen > original.head.switch_gen);
            assert_ne!(original.binding.config.model, current.binding.config.model);
            assert_eq!(before, serde_json::to_vec(&actor.chat_state_handle.get_conversation().await).unwrap());
        })
        .await;
}
/// A foreign tool pair must stay available for a return to its originating model.
#[tokio::test(flavor = "current_thread")]
async fn family_switch_chat_preserves_canonical_tool_history() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(10_000, 200_000, 85, gateway_tx, persistence_tx).await);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
                ConversationItem::Reasoning(
                    xai_grok_sampling_types::rs::ReasoningItem {
                        id: Some("tco_res-uuid_call-uuid-0".to_string()),
                        summary: vec![],
                        content: None,
                        encrypted_content: Some("tco_SEALEDCIPHERTEXT".to_string()),
                        status: None,
                    }
                    .into(),
                ),
                ConversationItem::assistant_tool_calls(vec![xai_grok_sampling_types::ToolCall {
                    namespace: None,
                    id: std::sync::Arc::<str>::from("call_xai_minted_id"),
                    name: "run_terminal_command".to_string(),
                    arguments: std::sync::Arc::<str>::from(r#"{"command":"ls"}"#),
                }]),
                ConversationItem::ToolResult(xai_grok_sampling_types::ToolResultItem {
                    tool_call_id: "call_xai_minted_id".to_string(),
                    content: std::sync::Arc::<str>::from("file listing"),
                    images: Vec::new(),
                    is_error: false,
                    repair: None,
                }),
                ConversationItem::assistant("done"),
            ]);
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock inference server");
            let before = serde_json::to_vec(&actor.chat_state_handle.get_conversation().await).unwrap();
            let original = actor.chat_state_handle.capture_turn_snapshot().await.unwrap();
            actor
                .handle_set_session_model(crate::session::SessionModelSwitch {
                    sampling_config: xai_grok_sampler::SamplerConfig {
                        api_backend: crate::sampling::ApiBackend::ChatCompletions,
                        ..switch_target_config("new-model", server.url())
                    },
                    use_concise: false,
                    file_edit_profile: None,
                    apply_prompt_override: false,
                    skip_prompt_rewrite: true,
                    auto_compact_threshold_percent: 85,
                    system_prompt_label: xai_grok_agent::DEFAULT_SYSTEM_PROMPT_LABEL.to_owned(),
                    context_window_selection: SwitchContextWindow::Set(None),
                    supported_context_windows: Vec::new(),
                })
                .await
                .expect("the target wire projects foreign history at send time");
            assert!(server.requests().is_empty());
            let current = actor.chat_state_handle.capture_turn_snapshot().await.unwrap();
            assert_eq!(original.head.branch, current.head.branch);
            assert_eq!(original.head.history_revision, current.head.history_revision);
            assert!(current.head.switch_gen > original.head.switch_gen);
            assert_ne!(original.binding.config.model, current.binding.config.model);
            assert_eq!(before, serde_json::to_vec(&actor.chat_state_handle.get_conversation().await).unwrap());
        })
        .await;
}
/// 401 auto-compact: SUPPRESS_AUTH and a reauthable RetryState (abort for /login).
#[tokio::test(flavor = "current_thread")]
async fn e2e_auto_compact_401_suppresses_auth_and_surfaces_reauth() {
    use crate::extensions::notification::SessionUpdate as XaiSessionUpdate;
    use crate::session::compaction_config::SUPPRESS_AUTH;
    use crate::session::storage::SessionUpdate;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let base_url = spawn_deterministic_401_server().await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
                ConversationItem::assistant("hi"),
                ConversationItem::user("compact me"),
            ]);
            let err = actor
                .run_compact_only(
                    AutoCompactTriggerInfo {
                        tokens_used: 180_000,
                        context_window: 200_000,
                        percentage: 90,
                        reason_override: None,
                    },
                    false,
                )
                .await
                .expect_err("401 mock must fail auto-compact");
            assert!(
                SessionActor::is_auth_compact_error(&err),
                "401 compact failure must classify as auth: {err:?}"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_AUTH,
                "auth compact failure must use SUPPRESS_AUTH (cleared on re-login)"
            );
            let surfaced = actor.surface_compact_auth_failure(err).await;
            assert_eq!(surfaced.code, acp::Error::auth_required().code);
            let mut saw_retry_auth = false;
            let mut saw_auto_failed = false;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(SessionUpdate::Xai(notif)) = msg {
                    match &notif.update {
                        XaiSessionUpdate::RetryState(
                            crate::extensions::notification::RetryState::Failed {
                                error_type,
                                message,
                            },
                        ) => {
                            assert_eq!(error_type, "auth");
                            assert!(
                                message.contains("Unauthorized") || message.contains("401"),
                                "message={message}"
                            );
                            saw_retry_auth = true;
                        }
                        XaiSessionUpdate::AutoCompactFailed { error } => {
                            assert!(
                                error.contains("/login") || error.contains("authentication"),
                                "auto-failed={error}"
                            );
                            saw_auto_failed = true;
                        }
                        _ => {}
                    }
                }
            }
            assert!(saw_auto_failed, "expected AutoCompactFailed notification");
            assert!(
                saw_retry_auth,
                "expected RetryState::Failed auth so pager can stash + reauth"
            );
            actor.clear_auth_compact_suppression();
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                crate::session::compaction_config::SUPPRESS_NONE
            );
        })
        .await;
}
/// A 413 with a GENERIC body must walk the whole input ladder — verbatim →
/// verbatim_fitted → lossy, one request per stage — and only then suppress
/// as sticky `size`, with the "too large to compact" notification.
#[tokio::test(flavor = "current_thread")]
async fn e2e_auto_compact_413_steps_ladder_then_sticky_size_suppress() {
    use crate::extensions::notification::SessionUpdate as XaiSessionUpdate;
    use crate::session::compaction_config::SUPPRESS_STICKY;
    use crate::session::storage::SessionUpdate;
    use std::sync::atomic::Ordering::Relaxed;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let (base_url, requests) = spawn_capturing_status_body_server(
                413,
                r#"{"error":{"type":"request_error","message":"Request failed."}}"#,
            )
            .await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
                ConversationItem::assistant_tool_calls(vec![xai_grok_sampling_types::ToolCall {
                    namespace: None,
                    id: std::sync::Arc::<str>::from("call_1"),
                    name: "run_terminal_command".to_string(),
                    arguments: std::sync::Arc::<str>::from(r#"{"command":"ls"}"#),
                }]),
                ConversationItem::ToolResult(xai_grok_sampling_types::ToolResultItem {
                    tool_call_id: "call_1".to_string(),
                    content: std::sync::Arc::<str>::from("file listing"),
                    images: Vec::new(),
                    is_error: false,
                    repair: None,
                }),
                ConversationItem::assistant("hi"),
                ConversationItem::user("compact me"),
            ]);
            actor.chat_state_handle.record_token_usage(180_000);
            actor
                .run_compact_only(
                    AutoCompactTriggerInfo {
                        tokens_used: 180_000,
                        context_window: 200_000,
                        percentage: 90,
                        reason_override: None,
                    },
                    false,
                )
                .await
                .expect_err("413 mock must fail auto-compact");
            let bodies = requests.lock().unwrap().clone();
            assert_eq!(
                bodies.len(),
                2,
                "an overflowing cold slice gets one smaller retry"
            );
            assert!(
                !at(&bodies, 0).is_empty(),
                "server must capture request bodies"
            );
            assert_ne!(
                at(&bodies, 1),
                at(&bodies, 0),
                "cold overflow must rebudget the same slice"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_STICKY,
                "ladder exhaustion on 413 must suppress as sticky size, not per-turn other"
            );
            let mut saw_size_notification = false;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(SessionUpdate::Xai(notif)) = msg
                    && let XaiSessionUpdate::AutoCompactFailed { error } = &notif.update
                {
                    assert!(
                        error.contains("too large to compact"),
                        "413 exhaustion must surface the size notification, got: {error}"
                    );
                    saw_size_notification = true;
                }
            }
            assert!(
                saw_size_notification,
                "expected the size AutoCompactFailed notification"
            );
        })
        .await;
}
/// Model-switch compact 401 must surface reauth (same path as pre-sampling).
#[tokio::test(flavor = "current_thread")]
async fn e2e_model_switch_compact_401_surfaces_reauth() {
    use crate::extensions::notification::SessionUpdate as XaiSessionUpdate;
    use crate::session::compaction_config::{PreviousModelInfo, SUPPRESS_AUTH};
    use crate::session::storage::SessionUpdate;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(214_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let base_url = spawn_deterministic_401_server().await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
                ConversationItem::assistant("hi"),
                ConversationItem::user("compact me"),
            ]);
            actor.chat_state_handle.record_token_usage(214_000);
            actor.compaction.previous_model.set(Some(PreviousModelInfo {
                model_slug: "old-big-model".to_string(),
                context_window: 400_000,
            }));
            let err = actor
                .maybe_compact_on_model_switch()
                .await
                .expect_err("model-switch 401 compact must abort for reauth");
            assert_eq!(err.code, acp::Error::auth_required().code);
            assert!(
                SessionActor::is_auth_compact_error(&err)
                    || err.message.to_ascii_lowercase().contains("unauthorized")
                    || format!("{err:?}").contains("401"),
                "surfaced error should be reauthable auth: {err:?}"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_AUTH,
                "auth compact failure must use SUPPRESS_AUTH"
            );
            let mut saw_retry_auth = false;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(SessionUpdate::Xai(notif)) = msg
                    && let XaiSessionUpdate::RetryState(
                        crate::extensions::notification::RetryState::Failed {
                            error_type,
                            message,
                        },
                    ) = &notif.update
                {
                    assert_eq!(error_type, "auth");
                    assert!(
                        message.contains("Unauthorized") || message.contains("401"),
                        "message={message}"
                    );
                    saw_retry_auth = true;
                }
            }
            assert!(
                saw_retry_auth,
                "expected RetryState::Failed auth so pager can stash + reauth"
            );
        })
        .await;
}
/// Non-auth model-switch compact failures stay log-only (turn continues).
#[tokio::test(flavor = "current_thread")]
async fn e2e_model_switch_compact_non_auth_failure_does_not_abort() {
    use crate::session::compaction_config::{PreviousModelInfo, SUPPRESS_NONE};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(214_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let base_url = spawn_deterministic_400_server().await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
            ]);
            actor.chat_state_handle.record_token_usage(214_000);
            actor.compaction.previous_model.set(Some(PreviousModelInfo {
                model_slug: "old-big-model".to_string(),
                context_window: 400_000,
            }));
            actor
                .maybe_compact_on_model_switch()
                .await
                .expect("non-auth model-switch compact failure must not abort the turn");
            assert_ne!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE,
                "schema/other compact failure must suppress after attempt"
            );
        })
        .await;
}
/// After clearing auth suppress, a switch to a smaller window can re-evaluate and compact.
#[tokio::test(flavor = "current_thread")]
async fn clear_auth_suppress_allows_model_switch_compact_reeval() {
    use crate::session::compaction_config::{PreviousModelInfo, SUPPRESS_AUTH, SUPPRESS_NONE};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(214_000, 200_000, 85, gateway_tx, persistence_tx).await);
            actor
                .suppress_auto_compaction(SuppressReason::Auth, "", 1_000, 200_000)
                .await;
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_AUTH
            );
            actor.compaction.previous_model.set(Some(PreviousModelInfo {
                model_slug: "old-big-model".to_string(),
                context_window: 400_000,
            }));
            actor
                .maybe_compact_on_model_switch()
                .await
                .expect("suppressed switch must not abort");
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_AUTH
            );
            actor.clear_auth_compact_suppression();
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE
            );
            actor.compaction.previous_model.set(Some(PreviousModelInfo {
                model_slug: "old-big-model".to_string(),
                context_window: 400_000,
            }));
            let base_url = spawn_deterministic_400_server().await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
            ]);
            actor.chat_state_handle.record_token_usage(214_000);
            actor
                .maybe_compact_on_model_switch()
                .await
                .expect("post-clear switch compact re-eval must not abort on non-auth");
            assert_ne!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE,
                "post-clear switch must re-evaluate and attempt compact"
            );
        })
        .await;
}
/// A deterministic failure suppresses auto-compaction only on the AUTO path, never for a bare manual `/compact`.
#[tokio::test(flavor = "current_thread")]
async fn bare_manual_compact_failure_does_not_suppress_auto() {
    use crate::session::compaction_config::SUPPRESS_NONE;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let base_url = spawn_deterministic_400_server().await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
            ]);
            let result = actor.run_compact().await;
            let err = result.expect_err("mock 400 must fail the compaction");
            assert_eq!(
                crate::session::helpers::session_compact::compact_error_kind(&err),
                Some(crate::session::helpers::session_compact::CompactErrorKind::Failed),
                "manual failures must carry the typed failure kind"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE,
                "manual /compact (even without args) must never set auto-compact suppression"
            );
            let result = actor
                .run_compact_only(
                    AutoCompactTriggerInfo {
                        tokens_used: 180_000,
                        context_window: 200_000,
                        percentage: 90,
                        reason_override: None,
                    },
                    false,
                )
                .await;
            assert!(result.is_err(), "mock 400 must fail the compaction");
            assert_ne!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE,
                "the same deterministic failure on the AUTO path must suppress"
            );
        })
        .await;
}
/// A transient failure (500, retries exhausted) on the AUTO path notifies with guidance and the normalized error.
/// The test takes ~6s: real retry delays run.
#[tokio::test(flavor = "current_thread")]
async fn transient_auto_compact_failure_notifies_with_real_error() {
    use crate::session::compaction_config::SUPPRESS_NONE;
    use std::sync::atomic::Ordering::Relaxed;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let base_url = spawn_transient_500_server().await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
            ]);
            let result = actor
                .run_compact_only(
                    AutoCompactTriggerInfo {
                        tokens_used: 180_000,
                        context_window: 200_000,
                        percentage: 90,
                        reason_override: None,
                    },
                    false,
                )
                .await;
            assert!(result.is_err(), "mock 500 must fail the compaction");
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE,
                "a transient failure must not suppress auto-compaction"
            );
            let mut error_text = None;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(crate::session::storage::SessionUpdate::Xai(notif)) =
                    msg
                    && let crate::extensions::notification::SessionUpdate::AutoCompactFailed {
                        error,
                    } = &notif.update
                {
                    error_text = Some(error.clone());
                }
            }
            let error_text = error_text.expect("transient failure must emit AutoCompactFailed");
            let (headline, detail_line) = error_text
                .split_once('\n')
                .expect("guidance + detail composition");
            assert_eq!(
                headline,
                "it'll retry on the next turn, or start a new session using /new."
            );
            assert!(
                detail_line.contains("500"),
                "must surface the upstream status: {detail_line}"
            );
            assert!(
                !detail_line
                    .to_ascii_lowercase()
                    .starts_with("compact failed:"),
                "internal prefix must be stripped: {detail_line}"
            );
        })
        .await;
}
/// Point the actor's sampling at a mock server that answers every request with `summary`.
/// Callers keep the returned server bound: dropping it shuts the server down.
async fn route_compaction_to_mock_server(
    actor: &SessionActor,
    summary: String,
) -> xai_grok_test_support::MockInferenceServer {
    let server = xai_grok_test_support::MockInferenceServer::start()
        .await
        .unwrap();
    server.set_response(summary);
    let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
    cfg.base_url = server.url();
    actor.chat_state_handle.update_sampling_config(cfg);
    server
}
/// A successful compaction lets failed-server announcements fire again.
/// The failure reminder was dropped with the compacted context (unlike connected servers, which the compaction context carries).
/// So the announced episodes clear and the MCP reminder goes dirty for a re-announcement at the next injection.
#[tokio::test(flavor = "current_thread")]
async fn compaction_rearms_failed_server_announcements() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let _server =
                route_compaction_to_mock_server(&actor, "Summary of prior work. ".repeat(30)).await;
            let filler = "x".repeat(8_000);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user(format!("u0 {filler}")),
                ConversationItem::assistant(format!("a0 {filler}")),
                ConversationItem::user("final query"),
            ]);
            actor
                .mcp_announcements
                .lock()
                .failed
                .insert("dead".to_string(), Default::default());
            actor
                .mcp_reminder_dirty
                .store(false, std::sync::atomic::Ordering::Relaxed);
            let result = actor.run_compact().await;
            assert!(result.is_ok(), "compaction should succeed: {result:?}");
            assert!(
                actor.mcp_announcements.lock().failed.is_empty(),
                "compaction must re-arm failed-server announcements"
            );
            assert!(
                actor
                    .mcp_reminder_dirty
                    .load(std::sync::atomic::Ordering::Relaxed),
                "compaction must mark the MCP reminder dirty"
            );
        })
        .await;
}
/// The re-added last query keeps the image parts and `<image_files>` block of the turn it came from,
/// both in the live conversation and in the persisted compaction checkpoint.
#[tokio::test(flavor = "current_thread")]
async fn compaction_keeps_last_user_turn_images_and_paths() {
    const IMAGE_SENTINEL: &str = "data:image/png;base64,last-turn-image-sentinel";
    const IMAGE_FILES_BLOCK: &str =
        "<image_files>\n1. /tmp/test-session/assets/image-1.png\n</image_files>";
    fn carried_image_item(items: &[ConversationItem]) -> Option<&ConversationItem> {
        items
            .iter()
            .find(|item| {
                matches!(
                item,
                ConversationItem::User(user)
                    if user.synthetic_reason.is_human()
                        && user.content.iter().any(|part| {
                            matches!(part, ContentPart::Image { url } if url.as_ref() == IMAGE_SENTINEL)
                        })
            )
            })
    }
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let mut actor = create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await;
            let (_root, _store, chat, dir) = crate::session::persistence::store_actor::tests::test_store().await;
            chat.update_sampling_config(actor.chat_state_handle.get_sampling_config().await.unwrap());
            actor.chat_state_handle = chat;
            let actor = Arc::new(actor);
            let _server = route_compaction_to_mock_server(
                    &actor,
                    "Summary of prior work. ".repeat(30),
                )
                .await;
            let filler = "x".repeat(8_000);
            actor
                .chat_state_handle
                .replace_conversation_guarded_acked(
                    vec![
                ConversationItem::system("sys"),
                ConversationItem::user(format!("u0 {filler}")),
                ConversationItem::assistant(format!("a0 {filler}")),
                ConversationItem::user_with_parts(vec![
                    ContentPart::Text {
                        text: format!(
                            "{IMAGE_FILES_BLOCK}\n\n<user_query>\nwhat is in this screenshot?\n</user_query>"
                        )
                        .into(),
                    },
                    ContentPart::Image {
                        url: IMAGE_SENTINEL.into(),
                    },
                ]),
            ],
                ).await;
            let result = actor.run_compact().await;
            assert!(result.is_ok(), "compaction should succeed: {result:?}");
            let conversation = actor.chat_state_handle.get_conversation().await;
            let carried = carried_image_item(&conversation)
                .expect("compacted history must keep a human item with the image");
            let text = carried.text_content();
            assert!(text.contains(IMAGE_FILES_BLOCK), "{text}");
            assert!(
                text.contains("<user_query>\nwhat is in this screenshot?\n</user_query>"),
                "{text}"
            );
            assert!(!std::iter::from_fn(|| persistence_rx.try_recv().ok())
                .any(|m| matches!(m, PersistenceMsg::CompactionCheckpoint(_))));
            let reader = crate::session::SessionTranscriptReader::open(&dir).unwrap();
            let mut checkpoints = reader.files().filter(|(name,_)| name.starts_with("compaction_checkpoints/"));
            let (_, bytes) = checkpoints.next().expect("the store receipt contains the checkpoint");
            assert!(checkpoints.next().is_none());
            let checkpoint: crate::extensions::notification::CompactionCheckpointFile = serde_json::from_slice(bytes).unwrap();
            assert_eq!(serde_json::to_value(&checkpoint.compacted_history).unwrap(), serde_json::to_value(reader.chat_history().unwrap()).unwrap());
            let persisted = carried_image_item(&checkpoint.compacted_history)
                .expect("checkpoint must keep the human item with the image");
            assert!(persisted.text_content().contains(IMAGE_FILES_BLOCK));
        })
        .await;
}
/// Paths of earlier attachments come back as one note listing only regular files inside the session
/// assets dir, and a second compaction re-harvests that note instead of losing it.
#[tokio::test(flavor = "current_thread")]
async fn compaction_paths_note_survives_second_compaction_and_filters_missing_files() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = Arc::new(
                create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await,
            );
            let assets_dir = crate::session::image_describe::session_assets_dir(
                &crate::session::persistence::ensure_owner_only_session_dir(
                        &actor.session_info,
                    )
                    .unwrap(),
            );
            crate::util::grok_home::create_dir_all_owner_only(&assets_dir).unwrap();
            let existing = assets_dir.join("image-note-flow.png");
            std::fs::write(&existing, b"png").unwrap();
            let existing = existing.to_string_lossy().into_owned();
            let missing = assets_dir
                .join("image-gone.png")
                .to_string_lossy()
                .into_owned();
            let planted = "/etc/hostname";
            let _server = route_compaction_to_mock_server(
                    &actor,
                    "Summary of prior work. ".repeat(30),
                )
                .await;
            let filler = "x".repeat(8_000);
            actor
                .chat_state_handle
                .replace_conversation(
                    vec![
                ConversationItem::system("sys"),
                ConversationItem::user(format!(
                    "<image_files>\n1. {existing}\n2. {planted}\n</image_files>\n\n<user_query>\nu0 {filler}\n</user_query>"
                )),
                ConversationItem::assistant(format!("a0 {filler}")),
                ConversationItem::user(format!(
                    "<image_files>\n1. {missing}\n</image_files>\n\n<user_query>\nu1\n</user_query>"
                )),
                ConversationItem::assistant("a1"),
                ConversationItem::user("final query"),
            ],
                );
            let result = actor.run_compact().await;
            assert!(result.is_ok(), "first compaction should succeed: {result:?}");
            let mut conversation = actor.chat_state_handle.get_conversation().await;
            conversation
                .push(ConversationItem::user("<user_query>\nnext task\n</user_query>"));
            conversation.push(ConversationItem::assistant("on it"));
            actor.chat_state_handle.replace_conversation(conversation);
            let result = actor.run_compact().await;
            assert!(result.is_ok(), "second compaction should succeed: {result:?}");
            let conversation = actor.chat_state_handle.get_conversation().await;
            std::fs::remove_file(&existing).unwrap();
            let notes: Vec<String> = conversation
                .iter()
                .filter(|item| {
                    matches!(
                        item,
                        ConversationItem::User(user)
                            if user.synthetic_reason == SyntheticReason::CompactionMeta
                    )
                })
                .map(ConversationItem::text_content)
                .filter(|text| text.starts_with("<image_files>"))
                .collect();
            let [note] = notes.as_slice() else {
                panic!("exactly one paths note expected, got: {notes:?}");
            };
            assert_eq!(note.matches(existing.as_str()).count(), 1, "{note}");
            assert!(!note.contains(missing.as_str()), "{note}");
            assert!(!note.contains(planted), "{note}");
        })
        .await;
}
/// A forked session whose whole-transcript inherited prefix alone exceeds the auto-compact threshold releases the prefix on compaction.
/// That lets the conversation actually shrink below the threshold.
/// The release stays sticky across further compactions (no unbounded compaction loop).
#[tokio::test(flavor = "current_thread")]
async fn forked_prefix_released_under_pressure_and_stays_released() {
    use crate::session::compaction_config::SUPPRESS_NONE;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let filler = "x".repeat(8_000);
            let mut conv = vec![ConversationItem::system("small system prompt")];
            for i in 0..9 {
                conv.push(ConversationItem::user(format!("u{i} {filler}")));
                conv.push(ConversationItem::assistant(format!("a{i} {filler}")));
            }
            conv.push(ConversationItem::user("final query"));
            let prefix_len = conv.len();
            let mut actor = create_test_actor(0, 40_000, 80, gateway_tx, persistence_tx).await;
            actor.startup_hints.inherited_prefix_len = Some(prefix_len);
            let actor = Arc::new(actor);
            let _server =
                route_compaction_to_mock_server(&actor, "Summary of prior work. ".repeat(30)).await;
            actor.chat_state_handle.replace_conversation(conv);
            let threshold_tokens = 40_000u64 * 80 / 100;
            let before = actor.chat_state_handle.get_total_tokens().await;
            assert!(
                before > threshold_tokens,
                "seed must exceed threshold: {before} <= {threshold_tokens}"
            );
            let result = actor.run_compact().await;
            assert!(result.is_ok(), "compaction should succeed: {result:?}");
            assert!(
                actor.compaction.prefix_released.load(Relaxed),
                "prefix must be released under pressure"
            );
            let after = actor.chat_state_handle.get_total_tokens().await;
            assert!(
                after < threshold_tokens,
                "released history must drop below threshold: {after} >= {threshold_tokens}"
            );
            assert!(
                actor.chat_state_handle.get_conversation_len().await < prefix_len,
                "conversation must shrink below the pinned prefix floor"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE,
                "a shrunk conversation must not suppress AUTO"
            );
            let result = actor.run_compact().await;
            assert!(
                result.is_ok(),
                "second compaction should succeed: {result:?}"
            );
            assert!(
                actor.compaction.prefix_released.load(Relaxed),
                "release must stay sticky across compactions"
            );
            let after2 = actor.chat_state_handle.get_total_tokens().await;
            assert!(
                after2 < threshold_tokens,
                "sticky release must keep the session under threshold: {after2}"
            );
        })
        .await;
}
/// A system prefix exceeding the body limit must not replace or checkpoint history.
#[tokio::test(flavor = "current_thread")]
async fn over_cap_system_candidate_fails_loud_and_suppresses_auto() {
    use crate::session::compaction_config::SUPPRESS_STICKY;
    use xai_grok_test_support::MockInferenceServer;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let huge_system = compaction_over_body_limit_text(0);
            let conv = vec![
                ConversationItem::system(huge_system),
                ConversationItem::user("q"),
                ConversationItem::assistant("a"),
                ConversationItem::user("final query"),
            ];
            let prefix_len = conv.len();
            let mut actor = create_test_actor(0, 40_000, 80, gateway_tx, persistence_tx).await;
            actor.startup_hints.inherited_prefix_len = Some(prefix_len);
            let actor = Arc::new(actor);
            let server = MockInferenceServer::start().await.unwrap();
            server.set_response("Summary. ".repeat(70));
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = server.url();
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(conv);
            let threshold_tokens = 40_000u64 * 80 / 100;
            let before = actor.chat_state_handle.get_total_tokens().await;
            assert!(
                before > threshold_tokens,
                "seed must exceed threshold: {before}"
            );
            let result = actor.run_compact().await;
            assert!(
                result.is_err(),
                "an over-cap candidate (system prompt alone over the encoded-body limit) \
                 must fail LOUD at install — nothing may be installed (C1-lite, apex-ayl.89): \
                 {result:?}"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_STICKY,
                "a caps failure must set sticky suppression (stops the auto re-loop)"
            );
            // Nothing installed, nothing persisted (Site A fires before
            // the checkpoint persistence and the replace).
            let conversation = actor.chat_state_handle.get_conversation().await;
            assert_eq!(
                conversation.len(),
                prefix_len,
                "the live conversation must stay untouched when the caps fail"
            );
            let mut saw_failure = false;
            let mut saw_checkpoint = false;
            while let Ok(msg) = persistence_rx.try_recv() {
                match &msg {
                    PersistenceMsg::CompactionCheckpoint(_) => saw_checkpoint = true,
                    PersistenceMsg::Update(crate::session::storage::SessionUpdate::Xai(notif)) => {
                        if matches!(
                            &notif.update,
                            crate::extensions::notification::SessionUpdate::AutoCompactFailed { .. }
                        ) {
                            saw_failure = true;
                        }
                    }
                    _ => {}
                }
            }
            assert!(
                !saw_checkpoint,
                "Site A fires before the checkpoint persistence — nothing may be persisted"
            );
            assert!(
                !saw_failure,
                "manual trigger: the Err surfaces through the slash path — \
                 no AutoCompactFailed (that is the AUTO-trigger contract)"
            );
        })
        .await;
}
/// The pathological case: even the released (summarized) history exceeds the threshold because the system prompt alone is over budget.
/// A forked session then sets sticky suppression instead of clearing it, WITHOUT a user-facing failure event.
/// So AUTO is not immediately re-enabled while the compaction itself still reports success.
#[tokio::test(flavor = "current_thread")]
async fn forked_release_still_over_threshold_suppresses_auto() {
    use crate::session::compaction_config::SUPPRESS_STICKY;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let huge_system = "s".repeat(150_000);
            let conv = vec![
                ConversationItem::system(huge_system),
                ConversationItem::user("q"),
                ConversationItem::assistant("a"),
                ConversationItem::user("final query"),
            ];
            let prefix_len = conv.len();
            let mut actor = create_test_actor(0, 40_000, 80, gateway_tx, persistence_tx).await;
            actor.startup_hints.inherited_prefix_len = Some(prefix_len);
            let actor = Arc::new(actor);
            let _server = route_compaction_to_mock_server(&actor, "Summary. ".repeat(70)).await;
            actor.chat_state_handle.replace_conversation(conv);
            let threshold_tokens = 40_000u64 * 80 / 100;
            let before = actor.chat_state_handle.get_total_tokens().await;
            assert!(
                before > threshold_tokens,
                "seed must exceed threshold: {before}"
            );
            let result = actor.run_compact().await;
            assert!(result.is_ok(), "compaction should succeed: {result:?}");
            assert!(
                actor.compaction.prefix_released.load(Relaxed),
                "prefix must be released under pressure"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_STICKY,
                "an over-threshold released history must set sticky suppression"
            );
            let mut saw_failure = false;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(crate::session::storage::SessionUpdate::Xai(notif)) =
                    msg
                    && matches!(
                        &notif.update,
                        crate::extensions::notification::SessionUpdate::AutoCompactFailed { .. }
                    )
                {
                    saw_failure = true;
                }
            }
            assert!(
                !saw_failure,
                "successful compaction must not emit AutoCompactFailed"
            );
        })
        .await;
}
/// The cancel error carries the typed kind AND still extracts to the plain cancel text for text-only consumers (old pagers, log sinks).
#[test]
fn cancelled_error_is_typed_and_extracts_to_cancel_text() {
    use crate::session::helpers::session_compact::{COMPACT_CANCELLED_MSG, CompactFailure};
    use crate::session::helpers::session_compact::{CompactErrorKind, compact_error_kind};
    let err = CompactFailure::cancelled_error();
    assert_eq!(compact_error_kind(&err), Some(CompactErrorKind::Cancelled));
    assert_eq!(
        crate::sampling::error::acp_error_message(&err),
        COMPACT_CANCELLED_MSG
    );
    assert_eq!(
        SessionActor::user_facing_compact_error(&crate::sampling::error::acp_error_message(&err)),
        COMPACT_CANCELLED_MSG
    );
}
/// Raw producer input is scrubbed, single-lined, and capped at the chokepoint; already-normalized input passes through byte-identical.
#[test]
fn compact_error_data_scrubs_and_caps_raw_producer_input() {
    use crate::session::helpers::session_compact::{CompactErrorKind, compact_error_data};
    let Some(&(service, replacement)) = crate::sampling::error::SERVICE_NAME_REWRITES.first()
    else {
        panic!("SERVICE_NAME_REWRITES must be non-empty");
    };
    let raw = format!("{service} exploded:\nsecond line {}", "z".repeat(400));
    let data = compact_error_data(CompactErrorKind::Failed, &raw);
    let message = j(&data, "message").as_str().expect("message key");
    assert!(
        !message.contains(service),
        "service names must be scrubbed at the wire: {message}"
    );
    assert!(
        message.starts_with(&format!("{replacement} exploded: second line")),
        "scrubbed and single-lined: {message}"
    );
    assert!(message.len() <= 300, "capped: {} bytes", message.len());
    assert!(message.ends_with('…'), "truncation marker: {message}");
    let cased = service.to_ascii_uppercase();
    assert_eq!(
        j(
            &compact_error_data(CompactErrorKind::Failed, &format!("{cased} timed out")),
            "message",
        ),
        &format!("{replacement} timed out")
    );
    let normalized = "API error (status 400 Bad Request): invalid_image: too big";
    assert_eq!(
        j(
            &compact_error_data(CompactErrorKind::Failed, normalized),
            "message",
        ),
        normalized
    );
}
/// Prefix strip (nested wrappers included), single-line, and cap.
#[test]
fn user_facing_compact_error_strips_prefix_single_lines_and_caps() {
    use crate::session::helpers::session_compact::{COMPACT_CANCELLED_MSG, COMPACT_FAILED_PREFIX};
    assert_eq!(
        SessionActor::user_facing_compact_error("compact failed: API error\n  detail  line\t2"),
        "API error detail line 2"
    );
    let nested = xai_grok_compaction::sampler::CompactionSampleError::Build(format!(
        "{COMPACT_FAILED_PREFIX}API error (status 400 Bad Request): invalid_image: too big"
    ))
    .to_string();
    assert_eq!(
        SessionActor::user_facing_compact_error(&nested),
        "API error (status 400 Bad Request): invalid_image: too big"
    );
    assert_eq!(
        SessionActor::user_facing_compact_error(
            "COMPACT FAILED: Compaction Sampler Start Failed: connection refused"
        ),
        "connection refused",
        "prefixes strip case-insensitively and in any order"
    );
    assert_eq!(
        SessionActor::user_facing_compact_error(&format!(
            "{}conversation is empty",
            super::COMPACTION_FAILED_GUARD_PREFIX
        )),
        "conversation is empty"
    );
    assert_eq!(
        SessionActor::user_facing_compact_error(COMPACT_CANCELLED_MSG),
        COMPACT_CANCELLED_MSG
    );
    for (pattern, replacement) in crate::sampling::error::SERVICE_NAME_REWRITES {
        assert_eq!(
            SessionActor::user_facing_compact_error(&format!(
                "compact failed: {pattern}: connection reset"
            )),
            format!("{replacement}: connection reset")
        );
    }
    assert_eq!(
        SessionActor::user_facing_compact_error("  no prefix here  "),
        "no prefix here"
    );
    let capped = SessionActor::user_facing_compact_error(&"y".repeat(600));
    assert!(capped.len() <= 300, "capped to {} bytes", capped.len());
    assert!(capped.ends_with('…'), "truncation marker: {capped}");
}
/// `classify_suppress_reason` maps each deterministic-failure shape to its fixed [`SuppressReason`].
#[test]
fn classify_suppress_reason_maps_error_text() {
    let classify = SessionActor::classify_suppress_reason;
    assert_eq!(
        classify("caller does not have permission … spending-limit reached"),
        SuppressReason::CreditBlock
    );
    assert_eq!(
        classify("you have run out of credits"),
        SuppressReason::CreditBlock
    );
    assert_eq!(
        classify("API error (status 402 Payment Required): Grok Build usage balance exhausted"),
        SuppressReason::CreditBlock
    );
    assert_eq!(
        classify("Grok Build usage limit reached"),
        SuppressReason::CreditBlock
    );
    assert_eq!(
        classify("This model's maximum prompt length is 500000"),
        SuppressReason::Size
    );
    assert_eq!(
        classify("compact failed: The prompt is too long for this model's context window."),
        SuppressReason::Size
    );
    assert_eq!(
        classify("provider error: context_length_exceeded"),
        SuppressReason::Size
    );
    assert_eq!(
        classify("API error (status 401 Unauthorized)"),
        SuppressReason::Auth
    );
    assert_eq!(
        classify("provider returned invalid_request_error: messages.3"),
        SuppressReason::Schema
    );
    assert_eq!(
        classify("upstream 500 internal error"),
        SuppressReason::Other
    );
}
/// `SuppressReason::as_str` is the stable telemetry wire value: BQ/OTLP and dashboards key off these exact strings.
/// Lock them so a rename can't break monitoring.
#[test]
fn suppress_reason_as_str_is_stable() {
    assert_eq!(SuppressReason::CreditBlock.as_ref(), "credit_block");
    assert_eq!(SuppressReason::Size.as_ref(), "size");
    assert_eq!(SuppressReason::Auth.as_ref(), "auth");
    assert_eq!(SuppressReason::Schema.as_ref(), "schema");
    assert_eq!(SuppressReason::Other.as_ref(), "other");
}
mod preserve_prefix {
    use super::super::preserve_inherited_prefix;
    use super::super::project_preserved_reseed_tokens;
    use super::at;
    use xai_grok_sampling_types::conversation::ConversationItem;
    #[test]
    fn splices_inherited_with_compacted_suffix() {
        let conversation = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("parent q1"),
            ConversationItem::assistant("parent a1"),
            ConversationItem::user("child q1"),
        ];
        let compacted = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("summary"),
        ];
        let items = preserve_inherited_prefix(&conversation, compacted, 3).expect("Ok");
        assert_eq!(items.len(), 4);
        assert!(matches!(at(&items, 0), ConversationItem::System(_)));
    }
    /// Invariant: a head-only prefix lets compaction shrink the conversation; a whole-transcript prefix does not.
    /// That pinned floor is what causes the compaction loop.
    #[test]
    fn head_only_shrinks_full_transcript_does_not() {
        let mut conversation = vec![ConversationItem::system("sys")];
        for i in 0..8 {
            conversation.push(ConversationItem::user(format!("u{i}")));
            conversation.push(ConversationItem::assistant(format!("a{i}")));
        }
        let compacted = vec![
            ConversationItem::system("sys"),
            ConversationItem::assistant("summary"),
        ];
        let fixed = preserve_inherited_prefix(&conversation, compacted.clone(), 1).expect("Ok");
        assert!(fixed.len() < conversation.len(), "head-only shrinks");
        let buggy =
            preserve_inherited_prefix(&conversation, compacted, conversation.len()).expect("Ok");
        assert!(
            buggy.len() >= conversation.len(),
            "full prefix never shrinks"
        );
    }
    /// The reseed projection calibrates the bytes/4 estimate to real tokens (ratio != 1) and caps at the pre-compaction total.
    /// The release decision then reflects what the trigger applies next turn.
    #[test]
    fn project_preserved_reseed_tokens_calibrates_and_caps() {
        assert_eq!(
            project_preserved_reseed_tokens(30_000, 100_000, 50_000),
            60_000
        );
        assert_eq!(
            project_preserved_reseed_tokens(40_000, 70_000, 35_000),
            70_000
        );
        assert_eq!(
            project_preserved_reseed_tokens(20_000, 40_000, 40_000),
            20_000
        );
        assert_eq!(project_preserved_reseed_tokens(10, 5, 0), 5);
    }
    /// Both prefix and re-injected suffix may carry AGENTS.md; the splice must leave exactly one (else the model sees project instructions twice).
    #[test]
    fn does_not_duplicate_agents_md() {
        let conversation = vec![
            ConversationItem::system("sys"),
            ConversationItem::project_instructions("AGENTS.md"),
            ConversationItem::user("work"),
        ];
        let compacted = vec![
            ConversationItem::system("sys"),
            ConversationItem::project_instructions("AGENTS.md"),
            ConversationItem::user("summary"),
        ];
        let items = preserve_inherited_prefix(&conversation, compacted, 2).expect("Ok");
        let pi = items
            .iter()
            .filter(|i| super::super::is_project_instructions(i))
            .count();
        assert_eq!(pi, 1, "exactly one project-instructions item, not two");
    }
    #[test]
    fn keeps_reinjected_agents_md_when_prefix_lacks_it() {
        let conversation = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("work"),
        ];
        let compacted = vec![
            ConversationItem::system("sys"),
            ConversationItem::project_instructions("AGENTS.md"),
            ConversationItem::user("summary"),
        ];
        let items = preserve_inherited_prefix(&conversation, compacted, 1).expect("Ok");
        let pi = items
            .iter()
            .filter(|i| super::super::is_project_instructions(i))
            .count();
        assert_eq!(
            pi, 1,
            "re-injected AGENTS.md preserved when prefix lacks one"
        );
    }
}
fn api_error_with_context_window(context_window: u64) -> xai_grok_sampler::SamplingErrorInfo {
    xai_grok_sampler::SamplingErrorInfo {
        kind: xai_grok_sampler::SamplingErrorKind::Api,
        status_code: Some(400),
        message: "prompt is too long".to_string(),
        is_retryable: false,
        retry_after_secs: None,
        should_retry: None,
        error_code: None,
        model_metadata: Some(crate::sampling::ResponseModelMetadata {
            context_window: Some(context_window),
            max_completion_tokens: None,
            models_etag: None,
        }),
        empty_response_context: None,
        doom_loop_triggers: None,
        doom_loop_aborted_at_chunk: None,
        credential: xai_grok_sampling_types::SentCredential::Unknown,
    }
}
/// Pre-sampling check uses estimated tokens (includes tool-result delta).
#[tokio::test(flavor = "current_thread")]
async fn test_pre_sampling_uses_estimated_tokens() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _) = mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(80_000, 100_000, 85, gateway_tx, persistence_tx).await;
            let result = actor.check_auto_compact_needed().await;
            assert!(result.is_none(), "80% should not trigger at 85% threshold");
            actor.chat_state_handle.record_token_usage(90_000);
            let result = actor.check_auto_compact_needed().await;
            assert!(result.is_some(), "90% should trigger");
            assert_eq!(result.unwrap().percentage, 90);
        })
        .await;
}
/// Model-switch compaction fires when switching to a smaller context window.
#[tokio::test(flavor = "current_thread")]
async fn test_model_switch_compaction_triggers_on_downgrade() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _) = mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(86_000, 100_000, 85, gateway_tx, persistence_tx).await;
            actor.compaction.previous_model.set(Some(
                crate::session::compaction_config::PreviousModelInfo {
                    model_slug: "large-model".to_string(),
                    context_window: 200_000,
                },
            ));
            let prev = actor.compaction.previous_model.take();
            assert!(prev.is_some());
            let prev = prev.unwrap();
            assert_eq!(prev.context_window, 200_000);
            let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            assert!(prev.context_window > cfg.context_window.get());
            let total = actor.chat_state_handle.get_estimated_total_tokens().await;
            let trigger = actor.should_auto_compact(total, cfg.context_window);
            assert!(trigger.is_some(), "86% > 85% threshold, should trigger");
            actor.compaction.previous_model.set(Some(
                crate::session::compaction_config::PreviousModelInfo {
                    model_slug: "small-model".to_string(),
                    context_window: 50_000,
                },
            ));
            let prev = actor.compaction.previous_model.take().unwrap();
            assert!(prev.context_window <= cfg.context_window.get());
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn get_transcript_path_returns_some_when_file_exists() {
    let home = tempfile::tempdir().unwrap();
    let _guard = crate::session::persistence::TestGrokHomeGuard::set(home.path());
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
            let mut actor =
                create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await;
            actor.compaction.compaction_mode = xai_chat_state::CompactionMode::Transcript;
            actor.session_info.id =
                acp::SessionId::new(format!("transcript-{}", uuid::Uuid::new_v4()));
            let session_dir = crate::session::persistence::session_dir(&actor.session_info);
            use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
            let adapter = JsonlStorageAdapter::with_root(home.path().to_owned());
            adapter
                .init_session(
                    &actor.session_info,
                    crate::session::persistence::default_model_id(),
                )
                .await
                .unwrap();
            assert!(actor.transcript_hint().await.is_none());
            let prompt = acp::SessionNotification::new(
                actor.session_info.id.clone(),
                acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(
                    acp::ContentBlock::Text(acp::TextContent::new("question".to_owned())),
                )),
            );
            let update = crate::session::storage::SessionUpdate::Acp(Box::new(prompt));
            adapter
                .append_update(&actor.session_info, &update)
                .await
                .unwrap();
            let view = adapter.sync_and_pin(&actor.session_info).await.unwrap();
            let path = view.active_segment().expect("published journal");
            let result = actor.get_transcript_path().expect("active transcript");
            assert_eq!(std::path::Path::new(&result), path);
            assert!(path.is_file());
            let hint = actor
                .transcript_hint()
                .await
                .expect("transcript hint present");
            assert!(hint.contains("x.ai/session/updates"));
            assert!(hint.contains(&actor.session_info.id.to_string()));
            assert!(hint.contains("\"cwd\""));
            assert!(!hint.contains(&result));
            actor.compaction.compaction_mode = xai_chat_state::CompactionMode::Summary;
            assert!(actor.transcript_hint().await.is_none());
            assert!(path.starts_with(&session_dir));
        })
        .await;
}

/// Provider prose cannot identify an opaque block or authorize a destructive retry.
#[tokio::test(flavor = "current_thread")]
async fn compact_unstructured_400_preserves_source_without_retry() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let (base_url, requests) = spawn_capturing_status_body_server(
                400,
                r#"{"error":{"type":"invalid_request_error","message":"Could not decrypt the provided encrypted_content"}}"#,
            )
            .await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
                ConversationItem::Reasoning(xai_grok_sampling_types::rs::ReasoningItem {
                    id: Some("tco_xw_orphan_0".to_string()),
                    summary: vec![xai_grok_sampling_types::rs::SummaryPart::SummaryText(
                        xai_grok_sampling_types::rs::SummaryTextContent {
                            text: "xw_orphan_model_bound_reasoning".to_string(),
                        },
                    )],
                    content: None,
                    encrypted_content: Some("encitem_xw_orphan".to_string()),
                    status: None,
                }.into()),
                ConversationItem::assistant("done"),
                ConversationItem::user("compact me"),
            ]);
            actor.chat_state_handle.record_token_usage(180_000);
            let result = actor
                .run_compact_only(
                    AutoCompactTriggerInfo {
                        tokens_used: 180_000,
                        context_window: 200_000,
                        percentage: 90,
                        reason_override: None,
                    },
                    false,
                )
                .await;
            assert!(
                result.is_err(),
                "the deterministic model-bound 400 still fails the compact (the mock never recovers)"
            );
            let bodies = requests.lock().unwrap().clone();
            assert_eq!(bodies.len(), 1);
            assert!(!bodies[0].contains("encitem_xw_orphan"));
            let source = actor.chat_state_handle.get_conversation().await;
            assert!(serde_json::to_string(&source).unwrap().contains("encitem_xw_orphan"));
        })
        .await;
}

// ============================================================================
// apex-ayl.89 (COMPACT-N3-1) — C1-lite RED phase
// ============================================================================

#[tokio::test(flavor = "current_thread")]
async fn responses_compaction_installs_a_150k_estimate_item() {
    tokio::task::LocalSet::new().run_until(async {
        let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
        let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
        let actor = Arc::new(create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await);
        let server = xai_grok_test_support::MockInferenceServer::start().await.unwrap();
        let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
        cfg.base_url = server.url();
        cfg.api_backend = xai_grok_sampling_types::ApiBackend::Responses;
        actor.chat_state_handle.update_sampling_config(cfg);
        server.set_response("s".repeat(600));
        let query = format!("large-real-query {}", "q".repeat(150_000 * 4));
        actor.chat_state_handle.replace_conversation(vec![
            ConversationItem::system("sys"), ConversationItem::user(query.clone()),
            ConversationItem::assistant("ok"),
        ]);
        actor.run_compact_only(AutoCompactTriggerInfo {
            tokens_used: 180_000, context_window: 200_000, percentage: 90, reason_override: None,
        }, false).await.expect("a large item below the request body cap must install after Responses compaction");
        let history = actor.chat_state_handle.get_conversation().await;
        assert!(history.iter().any(|item| item.text_content().contains(&query)));
        assert!(history.iter().any(|item| item.text_content().contains("<recent-state-anchor>")));
        assert!(!std::iter::from_fn(|| persistence_rx.try_recv().ok())
            .any(|message| matches!(message, PersistenceMsg::CompactionCheckpoint(_))),
            "there is no separate checkpoint write after the owner receipt");
    }).await;
}

fn compaction_over_body_limit_text(slack: usize) -> String {
    "x".repeat(
        xai_grok_sampling_types::request_validation::MAX_ENCODED_MESSAGES_REQUEST_BYTES as usize
            + 1
            + slack,
    )
}

/// apex-ayl.89 (RED 3/6 shared): drive AUTO compaction through the rig
/// and assert the C1-lite loud-fail contract — `run_compact_inner`
/// returns Err, the conversation is NOT replaced, NO checkpoint is
/// persisted (Site A fires before persistence), AUTO is suppressed
/// stickily, and — auto trigger — the `AutoCompactFailed` notification
/// WAS emitted with the actionable cap message (fix-pass 1 M1 ordering:
/// the notification goes out BEFORE the sticky store, else the
/// run_compact_only Err arm's `!is_suppressed()` gate silences it).
async fn compaction_assert_limits_loud_fail(
    actor: &Arc<SessionActor>,
    persistence_rx: &mut mpsc::UnboundedReceiver<PersistenceMsg>,
    seed_len: usize,
) {
    let _err = actor
        .run_compact_only(
            AutoCompactTriggerInfo {
                tokens_used: 180_000,
                context_window: 200_000,
                percentage: 90,
                reason_override: None,
            },
            false,
        )
        .await
        .expect_err(
            "an over-cap candidate history must fail LOUD at install (C1-lite); \
             a silent install bricks the session (apex-ayl.89)",
        );

    // The conversation must NOT be replaced.
    let conversation = actor.chat_state_handle.get_conversation().await;
    assert_eq!(
        conversation.len(),
        seed_len,
        "nothing may be installed when the caps fail: the live conversation stays untouched"
    );

    // Sticky suppression (stops the auto re-loop).
    assert_eq!(
        actor.compaction.auto_compact_suppressed.load(Relaxed),
        crate::session::compaction_config::SUPPRESS_STICKY,
        "a caps failure must suppress AUTO stickily"
    );

    use crate::extensions::notification::SessionUpdate as XaiSessionUpdate;
    use crate::session::storage::SessionUpdate;
    let mut saw_checkpoint = false;
    let mut saw_auto_failed = false;
    while let Ok(msg) = persistence_rx.try_recv() {
        match &msg {
            PersistenceMsg::CompactionCheckpoint(_) => saw_checkpoint = true,
            PersistenceMsg::Update(SessionUpdate::Xai(notif)) => {
                if let XaiSessionUpdate::AutoCompactFailed { error } = &notif.update {
                    assert!(
                        error.contains("violates the wire request limits"),
                        "the notification must carry the actionable cap message: {error}"
                    );
                    assert!(
                        error.contains("session not compacted"),
                        "the notification must state the session continues uncompacted: {error}"
                    );
                    saw_auto_failed = true;
                }
            }
            _ => {}
        }
    }
    assert!(
        !saw_checkpoint,
        "Site A fires before the checkpoint persistence — nothing may be persisted"
    );
    assert!(
        saw_auto_failed,
        "the AUTO trigger must emit AutoCompactFailed (fix-pass 1 M1 ordering)"
    );
}

/// An oversized protected query is rejected before replacement/checkpoint persistence.
#[tokio::test(flavor = "current_thread")]
async fn compaction_over_body_limit_real_item_loud_fail() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock inference server");
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = server.url();
            actor.chat_state_handle.update_sampling_config(cfg);
            // Small, non-degenerate summary; the over-cap item is the REAL query.
            server.set_response("s".repeat(600));
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user(compaction_over_body_limit_text(4)),
                ConversationItem::assistant("ok"),
            ]);
            compaction_assert_limits_loud_fail(&actor, &mut persistence_rx, 3).await;
        })
        .await;
}

/// Same-class summary metadata exceeding the body limit must not be installed.
#[tokio::test(flavor = "current_thread")]
async fn compaction_over_body_limit_same_class_cm_loud_fail() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock inference server");
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = server.url();
            cfg.api_backend = crate::sampling::ApiBackend::Responses;
            actor.chat_state_handle.update_sampling_config(cfg);
            // Keep the two input notes valid so only the final merge exceeds the wire cap.
            for text in ["older ".repeat(100), "recent ".repeat(100)] {
                server.enqueue_response(
                    "/v1/responses",
                    xai_grok_test_support::ScriptedResponse::sse(
                        xai_grok_test_support::sse::responses_api_script_exact(&text, "test"),
                    ),
                );
            }
            server.set_response(compaction_over_body_limit_text(4));
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::system_reminder("reminder"),
            ]);
            compaction_assert_limits_loud_fail(&actor, &mut persistence_rx, 2).await;
        })
        .await;
}

/// The projected install guard rejects a single item exceeding the body limit.
#[tokio::test(flavor = "current_thread")]
async fn compaction_over_body_limit_projected_guard_rejects_real_item() {
    use xai_grok_sampling_types::request_validation::RequestValidationError;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(10_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let err = actor
                .projected_caps_ok(&[ConversationItem::user(compaction_over_body_limit_text(4))])
                .await
                .expect_err(
                    "a single over-cap real item must fail the projected caps check \
                     (C3c never truncates or splits real items)",
                );
            assert!(
                matches!(err, RequestValidationError::EncodedBodyTooLarge { .. }),
                "the failure must be the encoded-body limit: {err}"
            );
        })
        .await;
}

/// Coalescing same-class metadata cannot bypass the encoded-body limit.
#[tokio::test(flavor = "current_thread")]
async fn compaction_over_body_limit_same_class_cm_merge() {
    use xai_grok_sampling_types::request_validation::RequestValidationError;
    use xai_grok_sampling_types::{ConversationRequest, build_messages_request};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(10_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let piece =
                (xai_grok_sampling_types::request_validation::MAX_ENCODED_MESSAGES_REQUEST_BYTES
                    / 2
                    + 1) as usize;
            let items = vec![
                ConversationItem::system("sys"),
                ConversationItem::user_meta("m".repeat(piece)),
                ConversationItem::user_meta("n".repeat(piece)),
            ];
            // Same class ⇒ one merged user message (C3c keeps same-class
            // merging); the merged estimate is over the encoded-body limit.
            let projected = build_messages_request(&ConversationRequest {
                items: items.clone(),
                model: Some("claude-sonnet-5".to_string()),
                ..Default::default()
            });
            let user_count = projected
                .messages()
                .iter()
                .filter(|m| m.role == xai_grok_sampling_types::messages::MessageRole::User)
                .count();
            assert_eq!(
                user_count, 1,
                "same-class CM items must project as ONE merged user message"
            );
            let err = actor.projected_caps_ok(&items).await.expect_err(
                "the coalesced same-class CM run exceeds the encoded-body limit — \
                     the install must be rejected (C1-lite)",
            );
            assert!(
                matches!(err, RequestValidationError::EncodedBodyTooLarge { .. }),
                "the failure must be the encoded-body limit: {err}"
            );
        })
        .await;
}
/// The legacy "call `search_tool` first … NEVER guess parameter names …" sentence has a second,
/// independent render site. `run_compact_inner` builds the `McpToolNames` value (the
/// `let mcp_tool_names: Option<McpToolNames>` gate in `session/compaction.rs`) that
/// `to_system_reminder` formats into the
/// `## Connected MCP Servers` section (`session/helpers/compaction_context.rs:244`). `5411b8fa`
/// gated only the turn path (`acp_session_impl/mcp.rs:722`), so an admitted row got the
/// local-tool-search instruction back after the first `/compress`.
///
/// The two arms live in ONE test because a lone assert-absent test is vacuous at this site: the
/// `else` branch discards unresolved `${{ tools.by_kind.* }}` placeholders (its
/// `.filter(|s| !s.is_empty() && !s.contains("by_kind"))` guards), so an
/// actor with no registered `TemplateRenderer` yields `mcp_tool_names == None` in BOTH arms and the
/// negative arm would pass on unfixed code. Arm A asserts the span is PRESENT — the fixture proving
/// the render path is live — before arm B may be believed for lacking it. Both arms must still carry
/// the server list, which `session/helpers/compaction_context.rs:237` gates separately, so closing
/// the hint cannot regress the MCP-tool visibility closed under apex-ckqr.
#[tokio::test(flavor = "current_thread")]
async fn compaction_legacy_mcp_hint_gated_on_supports_search_tool() {
    use std::collections::HashMap;
    use xai_grok_test_support::MockInferenceServer;
    use xai_grok_tools::types::template_renderer::TemplateRenderer;
    use xai_grok_tools::types::tool::ToolKind;
    /// What `ab_config.v1.json` pins as `legacy_reminder_pin`: 199 chars / 201 UTF-8 bytes once
    /// `${{ tools.by_kind.* }}` has resolved to the two names the renderer below supplies.
    const LEGACY_HINT: &str = "To use MCP tools, you MUST call `search_tool` first to retrieve the tool's input schema before calling `use_tool`. NEVER guess parameter names — always use the exact schema returned by `search_tool`.";
    const SERVER_SECTION: &str = "## Connected MCP Servers";
    const SERVER_LINE: &str = "- demo (2 tools)";
    /// Compact a session whose live model is the catalog row `model`, and return the
    /// `SyntheticReason::SystemReminder` item the compacted history installs.
    async fn compact_over_row(model: &str, row_admits_search: bool) -> String {
        let (manager, _tmp) = manager_with_entries();
        manager.insert_test_entry("hts-legacy", entry_with_search_flag("hts-legacy", false));
        manager.insert_test_entry("hts-native", entry_with_search_flag("hts-native", true));
        assert_eq!(
            manager.model_supports_search_tool(model),
            row_admits_search,
            "the catalog row `{model}` does not answer the flag this arm needs"
        );
        let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
        let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
        let mut actor = create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await;
        actor.models_manager = manager;
        let server = MockInferenceServer::start().await.expect("mock server");
        server.set_response("Summary of prior work. ".repeat(30));
        let mut cfg = actor
            .chat_state_handle
            .get_sampling_config()
            .await
            .expect("the test actor carries a sampling config");
        cfg.base_url = server.url();
        cfg.model = model.to_owned();
        cfg.supports_search_tool = actor
            .models_manager
            .model_supports_search_tool(cfg.model.as_str());
        actor.chat_state_handle.update_sampling_config(cfg);
        // Two tools on one server. `connected_server_summaries()` reads this snapshot, and a
        // non-empty result is what both the `else` branch and the server section need.
        {
            let mut snapshot = actor.tool_metadata_snapshot.lock().unwrap();
            snapshot.tools = vec![
                crate::session::tool_index::ToolMetadata {
                    qualified_name: "demo__echo".to_string(),
                    server_name: "demo".to_string(),
                    tool_name: "echo".to_string(),
                    description: "echo".to_string(),
                    parameters: vec![],
                    input_schema: serde_json::json!({ "type": "object" }),
                },
                crate::session::tool_index::ToolMetadata {
                    qualified_name: "demo__ping".to_string(),
                    server_name: "demo".to_string(),
                    tool_name: "ping".to_string(),
                    description: "ping".to_string(),
                    parameters: vec![],
                    input_schema: serde_json::json!({ "type": "object" }),
                },
            ];
            snapshot.servers = vec![crate::session::tool_index::ServerMetadata {
                name: "demo".to_string(),
                description: None,
            }];
            snapshot.mcp_initialized = true;
        }
        // The anti-vacuity half of the fixture: resolve the two placeholders so the `else` branch
        // can actually produce names. Without it every arm is `None` for an unrelated reason.
        let renderer = TemplateRenderer::new(
            HashMap::from([
                (ToolKind::SearchTool, "search_tool".to_owned()),
                (ToolKind::UseTool, "use_tool".to_owned()),
            ]),
            HashMap::new(),
        );
        actor.tool_bridge_handle().update_resource(renderer).await;
        let filler = "x".repeat(8_000);
        actor.chat_state_handle.replace_conversation(vec![
            ConversationItem::system("sys"),
            ConversationItem::user(format!("u0 {filler}")),
            ConversationItem::assistant(format!("a0 {filler}")),
            ConversationItem::user("final query"),
        ]);
        let actor = Arc::new(actor);
        let result = actor.run_compact().await;
        assert!(result.is_ok(), "compaction should succeed: {result:?}");
        actor
            .chat_state_handle
            .get_conversation()
            .await
            .iter()
            .find(|item| {
                matches!(
                    item,
                    ConversationItem::User(user)
                        if user.synthetic_reason == SyntheticReason::SystemReminder
                )
            })
            .map(ConversationItem::text_content)
            .expect("compaction must install a system-reminder item")
    }
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let arm_a = compact_over_row("hts-legacy", false).await;
            let arm_b = compact_over_row("hts-native", true).await;
            assert!(
                arm_a.contains(SERVER_SECTION) && arm_a.contains(SERVER_LINE),
                "arm A must carry the connected-server list:\n{arm_a}"
            );
            assert!(
                arm_a.contains(LEGACY_HINT),
                "arm A (row without `supports_search_tool`) MUST still deliver the legacy hint — \
                 if it is absent the fixture is dead, not the code fixed:\n{arm_a}"
            );
            assert!(
                !arm_b.contains(LEGACY_HINT),
                "arm B (row with `supports_search_tool`) must NOT deliver the legacy hint \
                 post-compaction:\n{arm_b}"
            );
            assert!(
                arm_b.contains(SERVER_SECTION) && arm_b.contains(SERVER_LINE),
                "arm B must keep the connected-server list — the hint is gated, the list is not:\n{arm_b}"
            );
            assert_eq!(
                arm_b,
                arm_a.replace(&format!("\n{LEGACY_HINT}"), ""),
                "the gated sentence must be the ONLY difference between the two arms"
            );
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn shake_commits_with_no_request_and_keeps_canonical_bytes_on_replay() {
    tokio::task::LocalSet::new()
        .run_until(async {
            use xai_grok_sampling_types::{HistoryProjector, ReplayPlan};
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let mut actor =
                create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await;
            let (_root, _store, chat, dir) =
                crate::session::persistence::store_actor::tests::test_store().await;
            chat.update_sampling_config(
                actor.chat_state_handle.get_sampling_config().await.unwrap(),
            );
            actor.chat_state_handle = chat;
            let actor = Arc::new(actor);
            let server = route_compaction_to_mock_server(&actor, "unused".to_owned()).await;
            let mut assistant = ConversationItem::assistant("look up both files");
            if let ConversationItem::Assistant(a) = &mut assistant {
                a.tool_calls = ["first", "second"]
                    .map(|id| {
                        serde_json::from_value(serde_json::json!({
                            "id":id,"name":"read","arguments":"{}"
                        }))
                        .unwrap()
                    })
                    .into();
            }
            let mut items = vec![
                ConversationItem::system("system"),
                ConversationItem::user("inspect files"),
                assistant,
                ConversationItem::tool_result("second", "x".repeat(4000)),
                ConversationItem::tool_result("first", "y".repeat(5000)),
            ];
            items.extend((0..8).map(|i| ConversationItem::user(format!("tail {i}"))));
            assert!(
                actor
                    .chat_state_handle
                    .replace_conversation_guarded_acked(items.clone())
                    .await
            );
            let previous = crate::session::SessionTranscriptReader::open(&dir).unwrap();
            let window = actor
                .chat_state_handle
                .get_sampling_config()
                .await
                .unwrap()
                .context_window;
            let trigger = actor.should_auto_compact(window.get(), window).unwrap();
            actor.run_compact_only(trigger, false).await.unwrap();
            assert!(server.requests().is_empty());
            let reader = crate::session::SessionTranscriptReader::open(&dir).unwrap();
            assert_ne!(previous.accepted_cut(), reader.accepted_cut());
            let mut replay = reader.chat_history().unwrap();
            assert_eq!(replay[3].text_content(), items[3].text_content());
            assert_eq!(replay[4].text_content(), items[4].text_content());
            assert_eq!(ReplayPlan::capture(&replay).watermark(), 1);
            HistoryProjector::project_shake(&mut replay);
            assert!(replay[3].text_content().len() < 100 && replay[4].text_content().len() < 100);
            assert_eq!(replay.last().unwrap().text_content(), "tail 7");
            assert!(
                !reader
                    .files()
                    .any(|(name, _)| name.starts_with("compaction_checkpoints/"))
            );
        })
        .await;
}

async fn compact_after_shake(rewrites: u64, auto: bool, over_threshold: bool) {
    use xai_grok_sampling_types::ReplayPlan;
    let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
    let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
    let mut actor = create_test_actor(0, 200_000, 85, gateway_tx, persistence_tx).await;
    let (_root, _store, chat, dir) =
        crate::session::persistence::store_actor::tests::test_store().await;
    chat.update_sampling_config(actor.chat_state_handle.get_sampling_config().await.unwrap());
    actor.chat_state_handle = chat;
    let actor = Arc::new(actor);
    let server =
        route_compaction_to_mock_server(&actor, "Summary of prior work. ".repeat(30)).await;
    let mut call = ConversationItem::assistant("read");
    if let ConversationItem::Assistant(a) = &mut call {
        a.tool_calls.push(
            serde_json::from_value(serde_json::json!({
                "id": "old", "name": "read", "arguments": "{}"
            }))
            .unwrap(),
        );
    }
    let mut items = vec![
        ConversationItem::system("original"),
        ConversationItem::user("inspect"),
        call,
        ConversationItem::tool_result("old", "x".repeat(2048)),
    ];
    for i in 0..8 {
        items.push(ConversationItem::user(format!("request {i}")));
        items.push(ConversationItem::assistant("details ".repeat(2000)));
    }
    items.push(ConversationItem::user("last turn"));
    let chat = &actor.chat_state_handle;
    assert!(chat.replace_conversation_guarded_acked(items).await);
    for i in 0..rewrites {
        assert_eq!(
            chat.replace_system_head_guarded(&format!("replacement {i}"))
                .await,
            Some(true)
        );
    }
    let disk = crate::session::SessionTranscriptReader::open(&dir).unwrap();
    assert_eq!(
        ReplayPlan::capture(&disk.chat_history().unwrap()).watermark(),
        0
    );
    let (_, history) = actor.capture_turn_history().await.unwrap();
    assert_eq!(ReplayPlan::capture(&history).watermark(), rewrites);
    if over_threshold {
        let mut config = chat.get_sampling_config().await.unwrap();
        let tokens = xai_chat_state::estimate_conversation_tokens(&history);
        config.context_window = std::num::NonZeroU64::new(tokens * 100 / 90).unwrap();
        chat.update_sampling_config(config);
    }
    if auto {
        let window = actor
            .chat_state_handle
            .get_sampling_config()
            .await
            .unwrap()
            .context_window;
        let trigger = actor.should_auto_compact(window.get(), window).unwrap();
        actor.run_compact_only(trigger, false).await.unwrap();
    } else {
        actor.run_compact().await.unwrap();
    }
    let reader = crate::session::SessionTranscriptReader::open(&dir).unwrap();
    let replay = reader.chat_history().unwrap();
    if auto && !over_threshold {
        assert!(server.requests().is_empty());
        assert_eq!(ReplayPlan::capture(&replay).watermark(), rewrites + 1);
        assert_eq!(at(&replay, 3).text_content().len(), 2048);
    } else {
        assert!(!server.requests().is_empty(), "shake skipped summarization");
        assert_eq!(actor.compaction.count.load(Relaxed), 1);
        assert!(
            replay
                .iter()
                .any(|item| item.text_content().contains("Summary of prior work."))
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn shake_after_one_and_two_system_rewrites_on_manual_and_auto_compaction() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for rewrites in [1, 2] {
                compact_after_shake(rewrites, false, false).await;
                compact_after_shake(rewrites, true, false).await;
            }
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn manual_compaction_summarizes_even_when_shake_fits() {
    tokio::task::LocalSet::new()
        .run_until(compact_after_shake(0, false, false))
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn auto_compaction_summarizes_when_shake_stays_above_85_percent() {
    tokio::task::LocalSet::new()
        .run_until(compact_after_shake(0, true, true))
        .await;
}
