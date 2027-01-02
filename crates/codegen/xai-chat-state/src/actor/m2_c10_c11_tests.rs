//! M2 C10/C11 & native execution acceptance tests (#16, #17, #18, #19, #20, #23, #26, #29, #30).

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc;
use xai_grok_sampling_types::conversation::native_search_history::{
    NativeHistoryExecution, NativeHistoryRequirement, NativeProjectionOwner,
};
use xai_grok_sampling_types::conversation::projection::{NativeReplayDialect, NativeReplayDomain};
use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;
use xai_grok_sampling_types::{
    ApiBackend, ContentPart, ConversationItem, DanglingToolCallReason, ResponsesReplayDialect,
    SamplingConfig, SyntheticReason, ToolExposure, ToolSearchMode, ToolSpec, UserItem,
};

use crate::commands::ChatStateCommand;
use super::{ChatStateActor, NativeTimeouts};
use crate::actor::state::ChatState;
use crate::events::ChatStateEvent;
use crate::persistence::MockChatPersistence;
use crate::PruningConfig;

fn user_text(u: &UserItem) -> String {
    u.content
        .iter()
        .filter_map(|p| match p {
            ContentPart::Text { text } => Some(text.as_ref()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn m2_messages_config(tool_search: ToolSearchMode) -> SamplingConfig {
    SamplingConfig {
        base_url: "https://api.example.com".to_string(),
        model: "claude-m2-test".to_string(),
        api_backend: ApiBackend::Messages,
        supports_search_tool: tool_search.legacy_admission_bit(ApiBackend::Messages),
        tool_search,
        context_window: NonZeroU64::new(128_000).expect("non-zero"),
        ..Default::default()
    }
}

fn responses_config() -> SamplingConfig {
    SamplingConfig {
        base_url: "https://api.example.com".to_string(),
        model: "gpt-5.6-codex".to_string(),
        api_backend: ApiBackend::Responses,
        supports_search_tool: true,
        tool_search: ToolSearchMode::Client,
        responses_dialect: Some(ResponsesReplayDialect::Codex),
        context_window: NonZeroU64::new(128_000).expect("non-zero"),
        ..Default::default()
    }
}

fn m2_call(call_id: &str) -> ConversationItem {
    ConversationItem::Discovery {
        item: ToolSearchItem::client_call(
            call_id,
            json!({ "query": "lookup_shipping_eta", "max_results": 5 }),
        ),
    }
}

fn m2_output(call_id: &str, hits: &[&str]) -> ConversationItem {
    let tools: Vec<serde_json::Value> = hits
        .iter()
        .map(|name| {
            json!({
                "type": "function",
                "name": name,
                "description": format!("{name} desc"),
                "parameters": { "type": "object", "properties": {} }
            })
        })
        .collect();
    ConversationItem::Discovery {
        item: ToolSearchItem::client_answer(call_id, tools),
    }
}

fn spawn_actor(
    items: Vec<ConversationItem>,
    config: SamplingConfig,
) -> (
    crate::handle::ChatStateHandle,
    mpsc::UnboundedReceiver<ChatStateEvent>,
    tokio_util::sync::CancellationToken,
) {
    let (mock, _persistence_rx) = MockChatPersistence::new();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let handle = ChatStateActor::spawn(items, config, Box::new(mock), event_tx, token.clone());
    (handle, event_rx, token)
}

/// Acceptance #16: C10 defers user pushes while the client Call answer_window is open,
/// does not run repair in the window, and flushes all deferred pushes in FIFO order after
/// the answer Output lands.
#[tokio::test]
async fn c10_pushes_deferred_until_answer_output() {
    let (handle, _events, _token) = spawn_actor(
        vec![ConversationItem::user("initial prompt")],
        m2_messages_config(ToolSearchMode::Client),
    );

    // Commit client Call + Assistant — opens answer_window for "toolu_c10_1".
    handle.push_model_output(m2_call("toolu_c10_1"));
    handle.push_assistant_response(ConversationItem::assistant("searching"));

    // Send user pushes during the window: plain push, reminder, repair-reason push, ack'd push.
    handle.push_user_message(ConversationItem::user("deferred-1-plain"));
    handle.push_user_message(ConversationItem::system_reminder("deferred-2-reminder"));
    handle.push_user_message_with_repair_reason(
        ConversationItem::user("deferred-3-reason"),
        DanglingToolCallReason::UserCancelled,
    );
    let ack_handle = handle.clone();
    let ack_task = tokio::spawn(async move {
        ack_handle
            .push_user_message_and_ack(ConversationItem::user("deferred-4-ack"))
            .await
    });

    // While window is open: query returns immediately, none of the deferred pushes landed yet,
    // no zero-hit Output was inserted, and the ack has not fired yet.
    let mid_conv = handle.get_conversation().await;
    assert_eq!(
        mid_conv.len(),
        3,
        "only [initial, Call, Assistant] before Output: {mid_conv:#?}"
    );
    assert!(
        !ack_task.is_finished(),
        "acked push must stay pending until answer_window closes"
    );

    // Close the window by pushing the real-hit answer Output.
    handle.push_unreported_model_output(m2_output("toolu_c10_1", &["lookup_shipping_eta"]));

    tokio::time::timeout(Duration::from_secs(2), ack_task)
        .await
        .expect("ack must fire on flush")
        .expect("ack task ok");

    let final_conv = handle.get_conversation().await;
    assert_eq!(
        final_conv.len(),
        8,
        "initial + Call + A + Output + 4 deferred: {final_conv:#?}"
    );
    match &final_conv[3] {
        ConversationItem::Discovery { item } => {
            assert!(item.is_client_output());
            assert_eq!(item.call_id(), Some("toolu_c10_1"));
            assert_eq!(item.tools().len(), 1, "real hits must survive (AnswerNotLost)");
        }
        other => panic!("index 3 must be real-hit Output, got {other:?}"),
    }
    let trailing_texts: Vec<String> = final_conv[4..]
        .iter()
        .map(|item| match item {
            ConversationItem::User(u) => user_text(u),
            other => panic!("expected deferred user item, got {other:?}"),
        })
        .collect();
    assert_eq!(
        trailing_texts,
        vec![
            "deferred-1-plain",
            "deferred-2-reminder",
            "deferred-3-reason",
            "deferred-4-ack",
        ],
        "deferred pushes must flush in exact FIFO order after Output"
    );
}

/// Acceptance #17: with C10 on, inject-then-answer keeps real hits and never hits the backstop;
/// a direct duplicate Discovery Output for an already-answered call_id is caught by the backstop
/// (debug_assert in debug, dropped without appending a second Output).
#[tokio::test]
async fn answer_arm_skip_drops_second_output() {
    // Part 1: C10 prevents the inject-then-answer sequence from reaching the backstop at all.
    let (handle, _events, _token) = spawn_actor(
        vec![ConversationItem::user("prompt")],
        m2_messages_config(ToolSearchMode::Client),
    );
    handle.push_model_output(m2_call("toolu_17"));
    handle.push_assistant_response(ConversationItem::assistant(""));
    handle.push_user_message(ConversationItem::user("mid-window interjection"));
    handle.push_unreported_model_output(m2_output("toolu_17", &["lookup_shipping_eta"]));

    let conv = handle.get_conversation().await;
    let outputs: Vec<_> = conv
        .iter()
        .filter_map(ConversationItem::discovery)
        .filter(|d| d.is_client_output())
        .collect();
    assert_eq!(outputs.len(), 1, "exactly one Output");
    assert_eq!(
        outputs[0].tools().len(),
        1,
        "real hits survived because C10 deferred the user push (AnswerNotLost)"
    );

    // Part 2: Backstop check directly on ChatStateActor for a duplicate Output.
    let (mock, _rx) = MockChatPersistence::new();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let mut actor = ChatStateActor {
        state: ChatState::new(
            vec![
                ConversationItem::user("prompt"),
                m2_call("toolu_dup"),
                ConversationItem::assistant(""),
                m2_output("toolu_dup", &[]),
            ],
            m2_messages_config(ToolSearchMode::Client),
        ),
        pruning_config: PruningConfig::default(),
        persistence: Box::new(mock),
        cmd_rx,
        event_tx,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        native_build_sequence: 0,
        hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
        actor_nonce: 1,
        native_timeouts: NativeTimeouts::PRODUCTION,
    };
    let dup = m2_output("toolu_dup", &["lookup_shipping_eta"]);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        actor.push_unreported_model_output(dup);
    }));
    if cfg!(debug_assertions) {
        assert!(
            outcome.is_err(),
            "backstop must fire debug_assert! in debug builds"
        );
    } else {
        assert!(outcome.is_ok(), "backstop skips cleanly in release builds");
    }
    let dup_outputs = actor
        .state
        .conversation
        .iter()
        .filter_map(ConversationItem::discovery)
        .filter(|d| d.is_client_output() && d.call_id() == Some("toolu_dup"))
        .count();
    assert_eq!(dup_outputs, 1, "second Output must never be appended");
}

/// Acceptance #18: C11 cancel repair inserts one zero-hit Output per dangling client Call.
#[tokio::test]
async fn c11_cancel_repairs_dangling_client_call() {
    let (handle, _events, _token) = spawn_actor(
        vec![ConversationItem::user("search")],
        m2_messages_config(ToolSearchMode::Client),
    );
    handle.push_model_output(m2_call("toolu_cancel_1"));
    handle.push_model_output(m2_call("toolu_cancel_2"));
    handle.push_assistant_response(ConversationItem::assistant(""));
    handle.repair_dangling_after_harness_halt("user_cancel", HashMap::new());

    let conv = handle.get_conversation().await;
    let output_ids: Vec<&str> = conv
        .iter()
        .filter_map(ConversationItem::discovery)
        .filter(|d| d.is_client_output() && d.tools().is_empty())
        .filter_map(|d| d.call_id())
        .collect();
    assert_eq!(output_ids, vec!["toolu_cancel_1", "toolu_cancel_2"]);
}

/// Acceptance #19: C11 load repair (`ChatState::new`) on history ending `U, C, A` inserts Output.
#[test]
fn c11_load_repairs_dangling_client_call() {
    let state = ChatState::new(
        vec![
            ConversationItem::user("search"),
            m2_call("toolu_load_1"),
            ConversationItem::assistant(""),
        ],
        m2_messages_config(ToolSearchMode::Client),
    );
    assert_eq!(state.conversation.len(), 4, "load must repair dangling Call");
    assert!(
        matches!(
            state.conversation.last(),
            Some(ConversationItem::Discovery { item })
                if item.is_client_output()
                    && item.call_id() == Some("toolu_load_1")
                    && item.tools().is_empty()
        ),
        "expected zero-hit Output at tail: {:#?}",
        state.conversation
    );
}

/// Acceptance #20: C11 repairs dangling client Call before building a Responses request so no lone
/// `tool_search_call` reaches the wire.
#[tokio::test]
async fn c11_request_build_repairs_before_send() {
    let (handle, _events, _token) =
        spawn_actor(vec![ConversationItem::user("search")], responses_config());
    handle.push_model_output(m2_call("toolu_reqbuild_1"));
    handle.push_assistant_response(ConversationItem::assistant(""));

    let req = handle
        .build_request(vec![], None, false, None, "conv-1".into(), "req-1".into())
        .await
        .expect("request built");
    let replacements = req.raw_responses_input_replacements(ResponsesReplayDialect::Codex);
    let types: Vec<&str> = replacements
        .iter()
        .filter_map(|r| r.value.get("type").and_then(serde_json::Value::as_str))
        .collect();
    assert_eq!(
        types,
        vec!["tool_search_call", "tool_search_output"],
        "Responses body must carry paired call + output, never a lone tool_search_call"
    );
}

/// Acceptance #23: C11 placement after kill+load + NoteInterruptedTurn — Output sits before reminder.
#[tokio::test]
async fn c11_not_after_interrupted_reminder() {
    let (handle, _events, _token) = spawn_actor(
        vec![
            ConversationItem::user("search"),
            m2_call("toolu_kill_1"),
            ConversationItem::assistant(""),
        ],
        m2_messages_config(ToolSearchMode::Client),
    );
    handle.push_user_message(ConversationItem::system_reminder(
        "The previous turn was interrupted.",
    ));

    let conv = handle.get_conversation().await;
    assert_eq!(conv.len(), 5, "U, C, A, O, interrupted-reminder: {conv:#?}");
    assert!(
        matches!(
            &conv[3],
            ConversationItem::Discovery { item }
                if item.is_client_output() && item.call_id() == Some("toolu_kill_1")
        ),
        "Output must sit at index 3, before the interrupted reminder: {conv:#?}"
    );
    assert!(
        matches!(
            &conv[4],
            ConversationItem::User(u)
                if u.synthetic_reason == SyntheticReason::SystemReminder
                    && user_text(u).contains("interrupted")
        ),
        "interrupted reminder must sit after Output: {conv:#?}"
    );
}

/// Acceptance #26: native-history execution mode selects Client on Messages+Client,
/// Server on Messages+Server.
#[tokio::test]
async fn m2_native_execution_client_on_messages_client_row() {
    let spec = ToolSpec {
        name: "read_file".to_owned(),
        description: Some("Read file".to_owned()),
        parameters: json!({"type": "object"}),
        exposure: ToolExposure::Deferred,
        namespace: None,
    };

    for (mode, expected) in [
        (ToolSearchMode::Client, NativeHistoryExecution::Client),
        (ToolSearchMode::Server, NativeHistoryExecution::Server),
    ] {
        let mut config = m2_messages_config(mode);
        config.supports_search_tool = true;
        let (handle, _events, _token) =
            spawn_actor(vec![ConversationItem::user("hi")], config.clone());
        let active = Arc::new(AtomicBool::new(true));
        let domain = NativeReplayDomain {
            backend: config.api_backend.clone(),
            dialect: NativeReplayDialect::Messages,
            model: config.model.clone(),
            row: config.model.clone(),
            provider: "offline".into(),
            deployment: "unit".into(),
            deployment_revision: "1".into(),
            endpoint: format!("{}/messages", config.base_url),
            principal: "nonsecret-unit".into(),
        };
        let guard = handle
            .register_native_history_owner(
                "mock".into(),
                format!("owner-{mode:?}"),
                domain,
                NativeProjectionOwner::OwningPrimary,
                active,
            )
            .await
            .expect("register native owner");
        let entry = crate::NativeHistoryEntry::captured(
            NativeHistoryRequirement::Selected,
            crate::NativeHistoryEntryIntent::OwningPrimary(guard.token()),
        );
        let candidates = crate::NativeToolCandidates::builtins_only(vec![spec.clone()])
            .with_history_entry(entry)
            .expect("history entry");
        let (request, _binding) = handle
            .build_request_with_binding(
                candidates,
                None,
                false,
                None,
                "mock".into(),
                format!("req-{mode:?}"),
            )
            .await
            .expect("bound build succeeded");
        let prep = request
            .native_bound_preparation
            .expect("Selected build produced NativeBoundPreparation");
        let capture = prep
            .seal()
            .expect("Selected build has seal")
            .capture()
            .expect("OwningPrimary produces capture");
        assert_eq!(
            capture.execution, expected,
            "Messages + {mode:?} must select {expected:?}"
        );
    }
}

/// Acceptance #29 (chat-state half): every exit path closes answer_window and flushes deferred items
/// after any C11 Outputs: cancel repair, rewind truncate, ReleaseAnswerWindow, and request build.
#[tokio::test]
async fn c10_window_released_on_every_exit() {
    // 1. Cancel repair
    {
        let (handle, _events, _token) = spawn_actor(
            vec![ConversationItem::user("p1")],
            m2_messages_config(ToolSearchMode::Client),
        );
        handle.push_model_output(m2_call("toolu_rel_cancel"));
        handle.push_assistant_response(ConversationItem::assistant(""));
        handle.push_user_message(ConversationItem::user("after-cancel"));
        handle.repair_dangling_after_harness_halt("user_cancel", HashMap::new());
        let conv = handle.get_conversation().await;
        assert!(matches!(&conv[3], ConversationItem::Discovery { item } if item.is_client_output()));
        assert!(matches!(&conv[4], ConversationItem::User(u) if user_text(u) == "after-cancel"));
    }

    // 2. Rewind (`TruncateToPromptIndex`): flushes deferred items first (acking them), then truncates.
    {
        let (handle, _events, _token) = spawn_actor(
            vec![ConversationItem::user("p1")],
            m2_messages_config(ToolSearchMode::Client),
        );
        handle.increment_prompt_index();
        handle.push_model_output(m2_call("toolu_rel_rewind"));
        handle.push_assistant_response(ConversationItem::assistant(""));
        let ack_h = handle.clone();
        let ack_task = tokio::spawn(async move {
            ack_h
                .push_user_message_and_ack(ConversationItem::user("deferred-before-rewind"))
                .await
        });
        let _ = handle.get_conversation().await;
        assert!(!ack_task.is_finished(), "deferred until rewind flushes");
        handle.truncate_to_prompt_index(0).await;
        tokio::time::timeout(Duration::from_secs(2), ack_task)
            .await
            .expect("rewind flush must ack deferred push")
            .expect("ack ok");
        let conv = handle.get_conversation().await;
        assert!(
            conv.is_empty(),
            "truncate to prompt 0 clears flushed items too: {conv:#?}"
        );
    }

    // 3. `ReleaseAnswerWindow` (sent by turn drop guard)
    {
        let (handle, _events, _token) = spawn_actor(
            vec![ConversationItem::user("p1")],
            m2_messages_config(ToolSearchMode::Client),
        );
        handle.push_model_output(m2_call("toolu_rel_drop"));
        handle.push_assistant_response(ConversationItem::assistant(""));
        handle.push_user_message(ConversationItem::user("after-drop"));
        handle.release_answer_window(vec!["toolu_rel_drop".to_owned()]);
        let conv = handle.get_conversation().await;
        assert_eq!(conv.len(), 5, "U, C, A, O, after-drop: {conv:#?}");
        assert!(matches!(&conv[3], ConversationItem::Discovery { item } if item.is_client_output()));
        assert!(matches!(&conv[4], ConversationItem::User(u) if user_text(u) == "after-drop"));
    }

    // 4. Request build (`BuildConversationRequest` and `BuildConversationRequestWithBinding`)
    {
        let (handle, _events, _token) = spawn_actor(
            vec![ConversationItem::user("p1")],
            m2_messages_config(ToolSearchMode::Client),
        );
        handle.push_model_output(m2_call("toolu_rel_build"));
        handle.push_assistant_response(ConversationItem::assistant(""));
        handle.push_user_message(ConversationItem::user("after-build-flush"));
        let req = handle
            .build_request(vec![], None, false, None, "conv".into(), "req".into())
            .await
            .expect("request built");
        assert_eq!(
            req.items.len(),
            5,
            "C11 Output + flushed user item in built request"
        );
        assert!(matches!(&req.items[3], ConversationItem::Discovery { item } if item.is_client_output()));
        assert!(matches!(&req.items[4], ConversationItem::User(u) if user_text(u) == "after-build-flush"));
    }
    {
        let (handle, _events, _token) = spawn_actor(
            vec![ConversationItem::user("p1")],
            m2_messages_config(ToolSearchMode::Client),
        );
        handle.push_model_output(m2_call("toolu_rel_bound"));
        handle.push_assistant_response(ConversationItem::assistant(""));
        handle.push_user_message(ConversationItem::user("after-bound-flush"));
        let candidates = crate::NativeToolCandidates::builtins_only(vec![])
            .with_history_entry(crate::NativeHistoryEntry::captured(
                NativeHistoryRequirement::Inactive,
                crate::NativeHistoryEntryIntent::SendOnly,
            ))
            .expect("history entry");
        let (req, _binding) = handle
            .build_request_with_binding(
                candidates,
                None,
                false,
                None,
                "conv".into(),
                "req".into(),
            )
            .await
            .expect("bound request built");
        assert_eq!(req.items.len(), 5);
        assert!(matches!(&req.items[3], ConversationItem::Discovery { item } if item.is_client_output()));
        assert!(matches!(&req.items[4], ConversationItem::User(u) if user_text(u) == "after-bound-flush"));
    }
}

/// Acceptance #30: control commands, queries, repairs, TruncateToPromptIndex, the turn's own pushes,
/// and the empty batch-ack fence are NEVER deferred while answer_window is open.
#[tokio::test]
async fn c10_control_commands_not_deferred() {
    let (handle, _events, _token) = spawn_actor(
        vec![ConversationItem::user("p1")],
        m2_messages_config(ToolSearchMode::Client),
    );
    handle.push_model_output(m2_call("toolu_scope_1"));

    // Queue a real user push so we can prove it stays deferred while control commands run.
    let deferred_h = handle.clone();
    let deferred_ack = tokio::spawn(async move {
        deferred_h
            .push_user_message_and_ack(ConversationItem::user("must-wait"))
            .await
    });

    // Turn's own push (`PushAssistantResponse`) is served immediately.
    handle.push_assistant_response(ConversationItem::assistant("still in window"));

    // Queries are served immediately.
    let conv = tokio::time::timeout(Duration::from_secs(2), handle.get_conversation())
        .await
        .expect("query must not block");
    assert_eq!(
        conv.len(),
        3,
        "Call + Assistant committed; deferred push still held"
    );

    let _snap = tokio::time::timeout(Duration::from_secs(2), handle.snapshot())
        .await
        .expect("snapshot must not block");

    // Empty batch-ack fence (`interjection.rs:1406`) MUST ack immediately even while window is open.
    let fence = tokio::time::timeout(
        Duration::from_secs(2),
        handle.push_user_messages_batch_and_ack(Vec::new()),
    )
    .await
    .expect("empty batch-ack fence must never be deferred");
    assert!(fence.is_some());

    // RepairHistory (dry_run) is served immediately.
    let repair_res = tokio::time::timeout(Duration::from_secs(2), handle.repair_history(true, None))
        .await
        .expect("RepairHistory must not block");
    assert!(repair_res.is_some());

    // The deferred real user push is STILL waiting until Output closes the window.
    assert!(!deferred_ack.is_finished(), "real push still deferred");

    // Close window -> deferred push now flushes and acks.
    handle.push_unreported_model_output(m2_output("toolu_scope_1", &[]));
    tokio::time::timeout(Duration::from_secs(2), deferred_ack)
        .await
        .expect("deferred push acks on close")
        .expect("ack ok");
}

/// Acceptance #31 (F1, formal r3b, REQUIRED): abort turn A, start turn B with a live client Call,
/// deliver turn A's late `ReleaseAnswerWindow { call_ids: [call_A] }`, and assert that turn B's
/// window stays open (deferred pushes remain held) and turn B's real hits survive; also assert
/// a Release for already-closed ids is a no-op.
#[tokio::test]
async fn c10_release_scoped_to_own_window() {
    let (handle, _events, _token) = spawn_actor(
        vec![ConversationItem::user("turn A prompt")],
        m2_messages_config(ToolSearchMode::Client),
    );
    // Turn A commits a client discovery Call, then is cancelled via cancel repair
    // (before Turn A's aborted future drops asynchronously).
    handle.push_model_output(m2_call("toolu_turn_a"));
    handle.push_assistant_response(ConversationItem::assistant(""));
    handle.repair_dangling_after_harness_halt("user_cancel", HashMap::new());

    // Turn B starts, commits its own live client discovery Call, and a user push arrives mid-window.
    handle
        .push_user_message_and_ack(ConversationItem::user("turn B prompt"))
        .await;
    handle.push_model_output(m2_call("toolu_turn_b"));
    handle.push_assistant_response(ConversationItem::assistant(""));

    let ack_h = handle.clone();
    let deferred_b = tokio::spawn(async move {
        ack_h
            .push_user_message_and_ack(ConversationItem::user("deferred-during-turn-b"))
            .await
    });
    let _ = handle.get_conversation().await;
    assert!(
        !deferred_b.is_finished(),
        "user push must be deferred while Turn B's window is open"
    );

    // Turn A's aborted future finally drops and sends its late scoped ReleaseAnswerWindow.
    handle.release_answer_window(vec!["toolu_turn_a".to_owned()]);
    let mid_conv = handle.get_conversation().await;
    assert!(
        !deferred_b.is_finished(),
        "Turn A's late ReleaseAnswerWindow must NOT flush Turn B's deferred push"
    );
    assert!(
        !mid_conv.iter().any(|i| i
            .discovery()
            .is_some_and(|d| d.is_client_output() && d.call_id() == Some("toolu_turn_b"))),
        "Turn A's late ReleaseAnswerWindow must NOT insert a zero-hit Output for Turn B: {mid_conv:#?}"
    );

    // Turn B's answer arm now pushes its real hits; they must survive and unblock deferred_b.
    handle.push_unreported_model_output(m2_output("toolu_turn_b", &["lookup_shipping_eta"]));
    tokio::time::timeout(Duration::from_secs(2), deferred_b)
        .await
        .expect("Turn B's real answer Output closes Turn B's window and flushes deferred push")
        .expect("ack ok");

    let final_conv = handle.get_conversation().await;
    let b_outputs: Vec<_> = final_conv
        .iter()
        .filter_map(ConversationItem::discovery)
        .filter(|d| d.is_client_output() && d.call_id() == Some("toolu_turn_b"))
        .collect();
    assert_eq!(b_outputs.len(), 1, "exactly one Output for Turn B");
    assert_eq!(
        b_outputs[0].tools().len(),
        1,
        "Turn B's real hits must survive Turn A's late ReleaseAnswerWindow"
    );
    let out_pos = final_conv
        .iter()
        .position(|i| {
            i.discovery()
                .is_some_and(|d| d.is_client_output() && d.call_id() == Some("toolu_turn_b"))
        })
        .expect("Turn B Output present");
    let def_pos = final_conv
        .iter()
        .position(|i| {
            matches!(i, ConversationItem::User(u) if user_text(u) == "deferred-during-turn-b")
        })
        .expect("deferred push flushed");
    assert!(
        out_pos < def_pos,
        "Turn B's real Output must land before the flushed deferred push"
    );

    // A Release for already-closed ids is a complete no-op.
    handle.release_answer_window(vec!["toolu_turn_a".to_owned(), "toolu_turn_b".to_owned()]);
    let after_noop = handle.get_conversation().await;
    assert_eq!(
        after_noop.len(),
        final_conv.len(),
        "ReleaseAnswerWindow for already-closed ids must be a no-op"
    );
}

/// F1 (formal r3b): a dropped turn releases its window via `ReleaseAnswerWindow { call_ids }`,
/// so the next turn's acked prompt push never hangs (guarded with a timeout).
#[tokio::test]
async fn c10_f1_dropped_turn_releases_window_so_next_prompt_does_not_hang() {
    let (handle, _events, _token) = spawn_actor(
        vec![ConversationItem::user("turn 1")],
        m2_messages_config(ToolSearchMode::Client),
    );
    handle.push_model_output(m2_call("toolu_dropped_turn"));
    handle.push_assistant_response(ConversationItem::assistant(""));

    // Next turn's acked prompt push arrives while the window is open.
    let next_h = handle.clone();
    let next_prompt = tokio::spawn(async move {
        next_h
            .push_user_message_and_ack(ConversationItem::user("turn 2 prompt"))
            .await
    });
    let _ = handle.get_conversation().await;
    assert!(
        !next_prompt.is_finished(),
        "next prompt waits while dropped turn's window is still open"
    );

    // Dropped turn's drop guard fires scoped ReleaseAnswerWindow.
    handle.release_answer_window(vec!["toolu_dropped_turn".to_owned()]);
    tokio::time::timeout(Duration::from_secs(2), next_prompt)
        .await
        .expect("dropped turn release must unblock next turn's acked prompt without hanging")
        .expect("ack ok");

    let conv = handle.get_conversation().await;
    let out_pos = conv
        .iter()
        .position(|i| {
            i.discovery()
                .is_some_and(|d| d.is_client_output() && d.call_id() == Some("toolu_dropped_turn"))
        })
        .expect("C11 zero-hit Output inserted");
    let next_pos = conv
        .iter()
        .position(|i| matches!(i, ConversationItem::User(u) if user_text(u) == "turn 2 prompt"))
        .expect("turn 2 prompt flushed");
    assert!(out_pos < next_pos);
}

/// C11 batch integrity: `[Call, User]` in a single user-messages batch still repairs the
/// dangling Call before the User item, while `[Call, Output]` stays paired without a spurious
/// zero-hit Output.
#[tokio::test]
async fn c11_user_messages_batch_repairs_intra_batch_call_before_user() {
    let (handle, _events, _token) = spawn_actor(
        vec![ConversationItem::user("seed")],
        m2_messages_config(ToolSearchMode::Client),
    );
    // Paired batch [Call, Output] must NOT get a spurious zero-hit inserted between them.
    handle
        .push_user_messages_batch_and_ack(vec![
            m2_call("toolu_batch_pair"),
            m2_output("toolu_batch_pair", &["lookup_shipping_eta"]),
        ])
        .await;
    let conv = handle.get_conversation().await;
    let pair_outputs: Vec<_> = conv
        .iter()
        .filter_map(ConversationItem::discovery)
        .filter(|d| d.is_client_output() && d.call_id() == Some("toolu_batch_pair"))
        .collect();
    assert_eq!(pair_outputs.len(), 1);
    assert_eq!(pair_outputs[0].tools().len(), 1);

    // Unpaired intra-batch [Call, User] MUST repair the Call before the User item lands.
    handle
        .push_user_messages_batch_and_ack(vec![
            m2_call("toolu_batch_dangling"),
            ConversationItem::user("after-dangling"),
        ])
        .await;
    let conv = handle.get_conversation().await;
    let out_pos = conv
        .iter()
        .position(|i| {
            i.discovery().is_some_and(|d| {
                d.is_client_output() && d.call_id() == Some("toolu_batch_dangling")
            })
        })
        .expect("intra-batch dangling Call must be repaired before User item");
    let user_pos = conv
        .iter()
        .position(|i| matches!(i, ConversationItem::User(u) if user_text(u) == "after-dangling"))
        .expect("User item present");
    assert!(
        out_pos < user_pos,
        "repaired zero-hit Output must precede the trailing User item in the batch"
    );
}

/// M1 fix: every whole-history replacement path (`replace_conversation_guarded`,
/// `replace_conversation_guarded_acked`, `restore_snapshot`, `replace_conversation`,
/// `install_compaction` on matching prefix, and non-dry-run `repair_history`) releases
/// `answer_window` through the shared `replace_history_releasing_answer_window` helper.
///
/// Chosen semantics (matching `TruncateToPromptIndex`): flush & ack deferred pushes onto
/// the pre-replacement history first, then apply the replacement so deferred pushes can
/// never land in a history they were not queued against, and close `answer_window` so
/// subsequent pushes do not block and late `ReleaseAnswerWindow` calls are no-ops.
#[tokio::test]
async fn c10_m1_whole_history_replacements_release_window_and_do_not_leak_deferred_pushes() {
    // 1. `replace_conversation_guarded` (production rewind path #1)
    {
        let (handle, _events, _token) = spawn_actor(
            vec![
                ConversationItem::system("SYS"),
                ConversationItem::user("prompt-0"),
                ConversationItem::assistant("reply-0"),
                ConversationItem::user("prompt-1"),
            ],
            m2_messages_config(ToolSearchMode::Client),
        );
        handle.push_model_output(m2_call("toolu_m1_guarded"));
        handle.push_assistant_response(ConversationItem::assistant(""));

        let h1 = handle.clone();
        let deferred_1 = tokio::spawn(async move {
            h1.push_user_message_and_ack(ConversationItem::user("deferred-1"))
                .await
        });
        let h2 = handle.clone();
        let deferred_2 = tokio::spawn(async move {
            h2.push_user_messages_batch_and_ack(vec![ConversationItem::user("deferred-2")])
                .await
        });
        let _ = handle.get_conversation().await;
        assert!(!deferred_1.is_finished(), "push 1 deferred while window open");
        assert!(!deferred_2.is_finished(), "push 2 deferred while window open");

        let rewound = vec![
            ConversationItem::system("SYS"),
            ConversationItem::user("prompt-0"),
            ConversationItem::assistant("reply-0"),
        ];
        handle.replace_conversation_guarded(rewound.clone());

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), deferred_1)
                .await
                .expect("deferred push 1 must ack on guarded replace")
                .expect("join ok"),
            Some(()),
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), deferred_2)
                .await
                .expect("deferred push 2 must ack on guarded replace")
                .expect("join ok"),
            Some(()),
        );

        let conv = handle.get_conversation().await;
        assert_eq!(
            conv.len(),
            rewound.len(),
            "deferred pushes must not leak into rewound history: {conv:#?}"
        );
        assert!(
            !conv
                .iter()
                .any(|i| matches!(i, ConversationItem::User(u) if user_text(u).starts_with("deferred-"))),
            "deferred pushes must not appear in rewound conversation: {conv:#?}"
        );

        // Late ReleaseAnswerWindow from an aborted turn must be a no-op.
        handle.release_answer_window(vec!["toolu_m1_guarded".to_owned()]);
        // Window is closed: a fresh push against the rewound history completes immediately.
        let after = tokio::time::timeout(
            Duration::from_secs(2),
            handle.push_user_message_and_ack(ConversationItem::user("post-rewind")),
        )
        .await
        .expect("window must be closed after replace_conversation_guarded");
        assert_eq!(after, Some(()));
        let conv_after = handle.get_conversation().await;
        assert_eq!(conv_after.len(), rewound.len() + 1);
        assert!(matches!(
            conv_after.last(),
            Some(ConversationItem::User(u)) if user_text(u) == "post-rewind"
        ));
    }

    // 2. `replace_conversation_guarded_acked`
    {
        let (handle, _events, _token) = spawn_actor(
            vec![ConversationItem::user("p0")],
            m2_messages_config(ToolSearchMode::Client),
        );
        handle.push_model_output(m2_call("toolu_m1_guarded_acked"));
        handle.push_assistant_response(ConversationItem::assistant(""));
        let h = handle.clone();
        let deferred = tokio::spawn(async move {
            h.push_user_message_and_ack(ConversationItem::user("deferred-acked"))
                .await
        });
        let _ = handle.get_conversation().await;
        assert!(!deferred.is_finished());

        let installed = handle
            .replace_conversation_guarded_acked(vec![ConversationItem::user("fresh")])
            .await;
        assert!(installed);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), deferred)
                .await
                .expect("deferred push acks on guarded_acked replace")
                .expect("join ok"),
            Some(()),
        );
        let conv = handle.get_conversation().await;
        assert_eq!(conv.len(), 1);
        assert!(matches!(&conv[0], ConversationItem::User(u) if user_text(u) == "fresh"));
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                handle.push_user_message_and_ack(ConversationItem::user("after-acked")),
            )
            .await
            .expect("window closed after guarded_acked replace"),
            Some(()),
        );
    }

    // 3. `restore_snapshot` (production rewind path #2 & finish_rewound_cancel)
    {
        let (handle, _events, _token) = spawn_actor(
            vec![
                ConversationItem::system("SYS"),
                ConversationItem::user("p0"),
                ConversationItem::assistant("r0"),
            ],
            m2_messages_config(ToolSearchMode::Client),
        );
        let pre_turn_snap = handle.snapshot().await.expect("snapshot available");

        handle.push_user_message(ConversationItem::user("p1"));
        handle.push_model_output(m2_call("toolu_m1_restore"));
        handle.push_assistant_response(ConversationItem::assistant(""));

        let h1 = handle.clone();
        let deferred_1 = tokio::spawn(async move {
            h1.push_user_message_and_ack(ConversationItem::user("deferred-before-restore-1"))
                .await
        });
        let h2 = handle.clone();
        let deferred_2 = tokio::spawn(async move {
            h2.push_user_messages_batch_and_ack(vec![ConversationItem::user(
                "deferred-before-restore-2",
            )])
            .await
        });
        let _ = handle.get_conversation().await;
        assert!(!deferred_1.is_finished());
        assert!(!deferred_2.is_finished());

        handle.restore_snapshot(pre_turn_snap.clone());

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), deferred_1)
                .await
                .expect("deferred push 1 acks on restore_snapshot")
                .expect("join ok"),
            Some(()),
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), deferred_2)
                .await
                .expect("deferred push 2 acks on restore_snapshot")
                .expect("join ok"),
            Some(()),
        );

        let conv = handle.get_conversation().await;
        assert_eq!(
            conv.len(),
            pre_turn_snap.conversation.len(),
            "restored conversation must contain only snapshot items: {conv:#?}"
        );
        assert!(
            !conv.iter().any(|i| matches!(
                i,
                ConversationItem::User(u) if user_text(u).starts_with("deferred-before-restore-")
            )),
            "deferred pushes must not leak into restored snapshot: {conv:#?}"
        );

        // Late ReleaseAnswerWindow is a no-op; window is closed so next push completes immediately.
        handle.release_answer_window(vec!["toolu_m1_restore".to_owned()]);
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                handle.push_user_message_and_ack(ConversationItem::user("after-restore")),
            )
            .await
            .expect("window must be closed after restore_snapshot"),
            Some(()),
        );
        let conv_after = handle.get_conversation().await;
        assert_eq!(conv_after.len(), pre_turn_snap.conversation.len() + 1);
        assert!(matches!(
            conv_after.last(),
            Some(ConversationItem::User(u)) if user_text(u) == "after-restore"
        ));
    }

    // 4. Plain `replace_conversation`
    {
        let (handle, _events, _token) = spawn_actor(
            vec![ConversationItem::user("old")],
            m2_messages_config(ToolSearchMode::Client),
        );
        handle.push_model_output(m2_call("toolu_m1_plain"));
        let h = handle.clone();
        let deferred = tokio::spawn(async move {
            h.push_user_message_and_ack(ConversationItem::user("deferred-plain"))
                .await
        });
        let _ = handle.get_conversation().await;
        assert!(!deferred.is_finished());

        handle.replace_conversation(vec![ConversationItem::user("replaced")]);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), deferred)
                .await
                .expect("deferred push acks on replace_conversation")
                .expect("join ok"),
            Some(()),
        );
        let conv = handle.get_conversation().await;
        assert_eq!(conv.len(), 1);
        assert!(matches!(&conv[0], ConversationItem::User(u) if user_text(u) == "replaced"));
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                handle.push_user_message_and_ack(ConversationItem::user("after-plain")),
            )
            .await
            .expect("window closed after replace_conversation"),
            Some(()),
        );
    }

    // 5. `install_compaction` (`ReplaceConversationForCompactionAcked`):
    //    - `PrefixChanged` leaves the window untouched;
    //    - Matching snapshot BEFORE Call (with deferred push): repairs Call (C11 Output),
    //      acks & carries deferred push into compacted image, closes window;
    //    - Matching snapshot BEFORE Call (with NO deferred pushes): repairs Call so no
    //      dangling Call is ever left in compacted history with window closed;
    //    - Matching snapshot INCLUDING Call (summarized away): drops orphaned Output,
    //      carries acked deferred push, closes window.
    {
        // 5a: PrefixChanged no-op + snapshot before Call with deferred push
        let base = vec![
            ConversationItem::system("SYS"),
            ConversationItem::user("p0"),
        ];
        let (handle, _events, _token) =
            spawn_actor(base.clone(), m2_messages_config(ToolSearchMode::Client));
        let matching_snap = crate::CompactionSnapshot::of(&base);
        let stale_snap = crate::CompactionSnapshot::of(&[
            ConversationItem::system("DIFFERENT"),
            ConversationItem::user("p0"),
        ]);

        handle.push_model_output(m2_call("toolu_m1_compact"));
        let h = handle.clone();
        let deferred = tokio::spawn(async move {
            h.push_user_message_and_ack(ConversationItem::user("deferred-compact"))
                .await
        });
        let _ = handle.get_conversation().await;
        assert!(!deferred.is_finished());

        let stale_outcome = handle
            .install_compaction(vec![ConversationItem::user("summary")], stale_snap)
            .await;
        assert_eq!(stale_outcome, crate::CompactionInstall::PrefixChanged);
        assert!(
            !deferred.is_finished(),
            "PrefixChanged did not replace history and must not prematurely close answer_window"
        );

        let installed_outcome = handle
            .install_compaction(
                vec![
                    ConversationItem::system("SYS"),
                    ConversationItem::user("summary"),
                ],
                matching_snap,
            )
            .await;
        assert_eq!(installed_outcome, crate::CompactionInstall::Installed);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), deferred)
                .await
                .expect("deferred push acks on compaction install")
                .expect("join ok"),
            Some(()),
        );
        let conv = handle.get_conversation().await;
        let has_call = conv.iter().any(|i| {
            i.discovery().is_some_and(|d| {
                d.kind() == xai_grok_sampling_types::conversation::tool_search::ToolSearchKind::Call
                    && d.call_id() == Some("toolu_m1_compact")
            })
        });
        let has_output = conv.iter().any(|i| {
            i.discovery().is_some_and(|d| {
                d.kind()
                    == xai_grok_sampling_types::conversation::tool_search::ToolSearchKind::Output
                    && d.call_id() == Some("toolu_m1_compact")
            })
        });
        assert!(
            has_call && has_output,
            "carried Call after snapshot must be paired with C11 Output (never dangling with window closed): {conv:#?}"
        );
        assert!(
            conv.iter().any(|i| matches!(
                i,
                ConversationItem::User(u) if user_text(u) == "deferred-compact"
            )),
            "acked post-snapshot deferred push must be carried into compacted history (kp-compact-window): {conv:#?}"
        );
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                handle.push_user_message_and_ack(ConversationItem::user("after-compact")),
            )
            .await
            .expect("window closed after compaction install"),
            Some(()),
        );

        // 5b: Snapshot before Call with NO deferred pushes still pairs carried Call with C11 Output.
        let base_b = vec![
            ConversationItem::system("SYS"),
            ConversationItem::user("p0"),
        ];
        let (handle_b, _events_b, _token_b) =
            spawn_actor(base_b.clone(), m2_messages_config(ToolSearchMode::Client));
        let snap_b = crate::CompactionSnapshot::of(&base_b);
        handle_b.push_model_output(m2_call("toolu_m1_compact_nodp"));
        let outcome_b = handle_b
            .install_compaction(
                vec![
                    ConversationItem::system("SYS"),
                    ConversationItem::user("summary-b"),
                ],
                snap_b,
            )
            .await;
        assert_eq!(outcome_b, crate::CompactionInstall::Installed);
        let conv_b = handle_b.get_conversation().await;
        assert!(
            conv_b.iter().any(|i| {
                i.discovery().is_some_and(|d| {
                    d.kind()
                        == xai_grok_sampling_types::conversation::tool_search::ToolSearchKind::Output
                        && d.call_id() == Some("toolu_m1_compact_nodp")
                })
            }),
            "carried Call must receive C11 Output even when deferred_pushes is empty: {conv_b:#?}"
        );

        // 5c: Snapshot INCLUDES Call (compaction summarizes Call away) + deferred push:
        //     C11 Output must NOT be carried as an orphan; deferred push IS carried.
        let (handle_c, _events_c, _token_c) = spawn_actor(
            vec![ConversationItem::system("SYS"), ConversationItem::user("p0")],
            m2_messages_config(ToolSearchMode::Client),
        );
        handle_c.push_model_output(m2_call("toolu_m1_compact_summarized"));
        let conv_with_call = handle_c.get_conversation().await;
        let snap_with_call = crate::CompactionSnapshot::of(&conv_with_call);
        let hc = handle_c.clone();
        let deferred_c = tokio::spawn(async move {
            hc.push_user_message_and_ack(ConversationItem::user("deferred-after-summarized-call"))
                .await
        });
        let _ = handle_c.get_conversation().await;
        assert!(!deferred_c.is_finished());

        let outcome_c = handle_c
            .install_compaction(
                vec![
                    ConversationItem::system("SYS"),
                    ConversationItem::user("summary-c"),
                ],
                snap_with_call,
            )
            .await;
        assert_eq!(outcome_c, crate::CompactionInstall::Installed);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), deferred_c)
                .await
                .expect("deferred push acks")
                .expect("join ok"),
            Some(()),
        );
        let conv_c = handle_c.get_conversation().await;
        assert!(
            !conv_c.iter().any(|i| i.discovery().is_some()),
            "Output for a Call summarized away by compaction must not be carried as an orphan: {conv_c:#?}"
        );
        assert!(
            conv_c.iter().any(|i| matches!(
                i,
                ConversationItem::User(u) if user_text(u) == "deferred-after-summarized-call"
            )),
            "post-snapshot deferred push must survive compaction: {conv_c:#?}"
        );
    }

    // 6. Non-dry-run `repair_history` releases window and repairs the live history;
    //    head-only `replace_system_head` / `replace_system_head_guarded` do NOT close an open window.
    {
        let (handle, _events, _token) = spawn_actor(
            vec![ConversationItem::system("SYS-1"), ConversationItem::user("p0")],
            m2_messages_config(ToolSearchMode::Client),
        );
        handle.push_model_output(m2_call("toolu_m1_sys_and_repair"));
        handle.push_assistant_response(ConversationItem::assistant(""));
        let h = handle.clone();
        let deferred = tokio::spawn(async move {
            h.push_user_message_and_ack(ConversationItem::user("deferred-for-repair"))
                .await
        });
        let _ = handle.get_conversation().await;
        assert!(!deferred.is_finished());

        // Mid-turn system-head swaps preserve active turns and must leave answer_window open.
        assert_eq!(handle.replace_system_head("SYS-2").await, Some(true));
        assert_eq!(handle.replace_system_head_guarded("SYS-3").await, Some(true));
        assert!(
            !deferred.is_finished(),
            "system-head swap must not prematurely close answer_window"
        );

        // Non-dry-run repair_history releases the window and flushes deferred pushes.
        let report = handle.repair_history(false, None).await;
        assert!(report.is_some());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), deferred)
                .await
                .expect("deferred push acks on non-dry-run repair_history")
                .expect("join ok"),
            Some(()),
        );
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                handle.push_user_message_and_ack(ConversationItem::user("after-repair")),
            )
            .await
            .expect("window closed after non-dry-run repair_history"),
            Some(()),
        );
    }
}

/// M1 regression guard: `TruncateToPromptIndex` retains its exact release semantics
/// (flush & ack deferred pushes in FIFO order first, then truncate so flushed pre-rewind
/// items are removed and `answer_window` stays closed).
#[tokio::test]
async fn c10_m1_truncate_to_prompt_index_behaviour_unchanged() {
    let (handle, _events, _token) = spawn_actor(
        vec![
            ConversationItem::user("prompt-0"),
            ConversationItem::assistant("reply-0"),
            ConversationItem::user("prompt-1"),
        ],
        m2_messages_config(ToolSearchMode::Client),
    );
    handle.increment_prompt_index();
    handle.increment_prompt_index();
    handle.push_model_output(m2_call("toolu_m1_trunc"));
    handle.push_assistant_response(ConversationItem::assistant(""));

    let h1 = handle.clone();
    let d1 = tokio::spawn(async move {
        h1.push_user_message_and_ack(ConversationItem::user("deferred-trunc-1"))
            .await
    });
    let h2 = handle.clone();
    let d2 = tokio::spawn(async move {
        h2.push_user_messages_batch_and_ack(vec![ConversationItem::user("deferred-trunc-2")])
            .await
    });
    let _ = handle.get_conversation().await;
    assert!(!d1.is_finished());
    assert!(!d2.is_finished());

    // Truncate to prompt 1 keeps only prompt-0 + reply-0.
    handle.truncate_to_prompt_index(1).await;

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), d1)
            .await
            .expect("deferred push 1 acks on truncate")
            .expect("join ok"),
        Some(()),
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), d2)
            .await
            .expect("deferred push 2 acks on truncate")
            .expect("join ok"),
        Some(()),
    );

    let conv = handle.get_conversation().await;
    assert_eq!(conv.len(), 2, "only prompt-0 + reply-0 survive: {conv:#?}");
    assert!(matches!(&conv[0], ConversationItem::User(u) if user_text(u) == "prompt-0"));
    assert!(matches!(&conv[1], ConversationItem::Assistant(_)));

    // Late ReleaseAnswerWindow is a no-op; subsequent push is not blocked.
    handle.release_answer_window(vec!["toolu_m1_trunc".to_owned()]);
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(2),
            handle.push_user_message_and_ack(ConversationItem::user("after-trunc")),
        )
        .await
        .expect("window closed after truncate_to_prompt_index"),
        Some(()),
    );
    let conv_after = handle.get_conversation().await;
    assert_eq!(conv_after.len(), 3);
    assert!(matches!(
        &conv_after[2],
        ConversationItem::User(u) if user_text(u) == "after-trunc"
    ));
}

/// M1 follow-up: `ProjectSwitchHistory` while `answer_window` is open (even on a cross-family
/// target that drops lone/client discovery items) must close `answer_window`, flush & ack
/// deferred pushes, and never wedge `answer_window` open after the Call is projected away.
#[tokio::test]
async fn c10_m1_project_switch_history_releases_open_window_and_acks_deferred_pushes() {
    use xai_grok_sampling_types::SearchAdmission;
    use xai_grok_sampling_types::conversation::projection::{Boundary, TargetRoute};

    let (handle, _events, _token) = spawn_actor(
        vec![ConversationItem::system("SYS"), ConversationItem::user("p0")],
        m2_messages_config(ToolSearchMode::Client),
    );
    handle.push_model_output(m2_call("toolu_m1_proj_switch"));
    handle.push_assistant_response(ConversationItem::assistant(""));

    let h = handle.clone();
    let deferred = tokio::spawn(async move {
        h.push_user_message_and_ack(ConversationItem::user("deferred-before-switch"))
            .await
    });
    let _ = handle.get_conversation().await;
    assert!(!deferred.is_finished());

    // Target Gemini Interactions: drops Messages/Responses client discovery items.
    let interactions_route = TargetRoute::new(
        ApiBackend::Interactions,
        Boundary::VLLenient,
        SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        },
    );
    let outcome = handle
        .project_switch_history("gemini-3.5-pro", None, &interactions_route)
        .await;
    assert!(
        matches!(outcome, crate::StripOutcome::Applied { .. }),
        "expected switch projection to drop cross-family discovery pair: {outcome:?}"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), deferred)
            .await
            .expect("deferred push must ack on project_switch_history")
            .expect("join ok"),
        Some(()),
    );
    let conv = handle.get_conversation().await;
    assert!(
        !conv.iter().any(|i| i.discovery().is_some()),
        "cross-family discovery items must be projected away on Interactions target: {conv:#?}"
    );
    assert!(
        conv.iter().any(|i| matches!(
            i,
            ConversationItem::User(u) if user_text(u) == "deferred-before-switch"
        )),
        "acked user push must survive in-place switch projection: {conv:#?}"
    );
    // Window is closed: subsequent push completes immediately.
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(2),
            handle.push_user_message_and_ack(ConversationItem::user("after-switch")),
        )
        .await
        .expect("window must be closed after project_switch_history"),
        Some(()),
    );
}

/// M1 follow-up: if an un-aborted turn's answer arm pushes a client `Discovery(Output)`
/// after a mid-turn rewind (`replace_conversation_guarded` / `restore_snapshot`) already
/// removed its matching `Call`, `push_unreported_model_output` must drop the orphaned
/// Output cleanly instead of corrupting the rewound conversation.
#[tokio::test]
async fn c10_m1_orphan_client_discovery_output_after_rewind_is_dropped() {
    let (handle, _events, _token) = spawn_actor(
        vec![
            ConversationItem::system("SYS"),
            ConversationItem::user("prompt-0"),
            ConversationItem::assistant("reply-0"),
            ConversationItem::user("prompt-1"),
        ],
        m2_messages_config(ToolSearchMode::Client),
    );
    handle.push_model_output(m2_call("toolu_m1_orphan_after_rewind"));
    handle.push_assistant_response(ConversationItem::assistant(""));

    let rewound = vec![
        ConversationItem::system("SYS"),
        ConversationItem::user("prompt-0"),
        ConversationItem::assistant("reply-0"),
    ];
    handle.replace_conversation_guarded(rewound.clone());

    // Simulate a still-running turn's answer arm emitting the Output for the removed Call.
    handle.push_unreported_model_output(m2_output(
        "toolu_m1_orphan_after_rewind",
        &["lookup_shipping_eta"],
    ));

    let conv = handle.get_conversation().await;
    assert_eq!(
        conv.len(),
        rewound.len(),
        "orphaned client Discovery Output after rewind must be dropped: {conv:#?}"
    );
    assert!(
        !conv.iter().any(|i| i.discovery().is_some()),
        "rewound conversation must contain no orphaned Discovery Output: {conv:#?}"
    );
}

/// Apex r1 item 2: dropping an orphaned client `Discovery(Output)` in
/// `push_unreported_model_output` must also remove that `call_id` from `answer_window`,
/// and flush `deferred_pushes` when the window becomes empty (without flushing prematurely
/// while another `call_id` remains open).
#[tokio::test]
async fn c10_orphan_output_drop_removes_call_id_and_flushes_when_empty() {
    let make_actor = |conversation: Vec<ConversationItem>| {
        let (mock, _rx) = MockChatPersistence::new();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        ChatStateActor {
            state: ChatState::new(conversation, m2_messages_config(ToolSearchMode::Client)),
            pruning_config: PruningConfig::default(),
            persistence: Box::new(mock),
            cmd_rx,
            event_tx,
            cancellation_token: tokio_util::sync::CancellationToken::new(),
            native_build_sequence: 0,
            hosted_mcp_drop_ledger: crate::HostedMcpDropLedger::default(),
            actor_nonce: 1,
            native_timeouts: NativeTimeouts::PRODUCTION,
        }
    };

    // Part 1: two open ids (`toolu_orphan` absent from history, `toolu_live` present).
    // Dropping the orphan Output removes ONLY `toolu_orphan` and does NOT flush while
    // `toolu_live` is still open.
    let mut actor = make_actor(vec![
        ConversationItem::user("prompt"),
        m2_call("toolu_live"),
        ConversationItem::assistant(""),
    ]);
    actor.state.answer_window.insert("toolu_orphan".to_owned());
    actor.state.answer_window.insert("toolu_live".to_owned());
    let (ack1_tx, mut ack1_rx) = tokio::sync::oneshot::channel();
    actor
        .handle_command(ChatStateCommand::PushUserMessageAndAck {
            item: ConversationItem::user("deferred-while-live-open"),
            reply: ack1_tx,
        })
        .await;
    assert_eq!(actor.state.deferred_pushes.len(), 1);
    assert!(ack1_rx.try_recv().is_err());

    actor
        .handle_command(ChatStateCommand::PushUnreportedModelOutput {
            item: m2_output("toolu_orphan", &["ghost_tool"]),
        })
        .await;
    assert!(
        !actor.state.answer_window.contains("toolu_orphan"),
        "orphan Output drop must remove its call_id from answer_window"
    );
    assert!(
        actor.state.answer_window.contains("toolu_live"),
        "other live call_id must stay in answer_window"
    );
    assert!(
        ack1_rx.try_recv().is_err(),
        "deferred push must remain held while another call_id is still open"
    );
    assert!(
        !actor
            .state
            .conversation
            .iter()
            .any(|i| i.discovery().is_some_and(|d| d.call_id() == Some("toolu_orphan"))),
        "orphaned Output must not be appended to conversation"
    );

    // Part 2: `toolu_orphan_last` is the ONLY open id in `answer_window` (no matching Call in
    // history). Dropping its orphan Output empties `answer_window` and flushes all deferred
    // pushes in FIFO order.
    let mut actor = make_actor(vec![ConversationItem::user("prompt-2")]);
    actor
        .state
        .answer_window
        .insert("toolu_orphan_last".to_owned());
    actor
        .handle_command(ChatStateCommand::PushUserMessage {
            item: ConversationItem::user("deferred-first"),
        })
        .await;
    let (ack2_tx, mut ack2_rx) = tokio::sync::oneshot::channel();
    actor
        .handle_command(ChatStateCommand::PushUserMessageAndAck {
            item: ConversationItem::user("deferred-second"),
            reply: ack2_tx,
        })
        .await;
    assert_eq!(actor.state.deferred_pushes.len(), 2);
    assert!(ack2_rx.try_recv().is_err());

    actor
        .handle_command(ChatStateCommand::PushUnreportedModelOutput {
            item: m2_output("toolu_orphan_last", &["ghost_tool"]),
        })
        .await;
    assert!(
        actor.state.answer_window.is_empty(),
        "answer_window must be empty after last orphan Output drop"
    );
    assert!(
        actor.state.deferred_pushes.is_empty(),
        "deferred_pushes must be flushed when orphan Output drop empties answer_window"
    );
    assert!(
        ack2_rx.try_recv().is_ok(),
        "deferred acked push must be acknowledged on flush"
    );
    assert!(
        !actor
            .state
            .conversation
            .iter()
            .any(|i| i.discovery().is_some()),
        "orphaned Output must not be appended to conversation"
    );
    let user_texts: Vec<String> = actor
        .state
        .conversation
        .iter()
        .filter_map(|i| match i {
            ConversationItem::User(u) => Some(user_text(u)),
            _ => None,
        })
        .collect();
    assert_eq!(
        user_texts,
        vec![
            "prompt-2".to_owned(),
            "deferred-first".to_owned(),
            "deferred-second".to_owned(),
        ],
        "deferred pushes must flush in FIFO order after orphan Output empties answer_window"
    );
}

/// Apex r1 item 3 (chat-state half): `bound_build` and `project_native_switch_history` share
/// `ChatStateActor::native_history_execution_for_row`, picking `Client` on Messages + `Client`
/// (and all non-Messages backends) and `Server` only on Messages + non-`Client`.
#[test]
fn m2_native_execution_predicate_shared_across_build_and_switch() {
    assert_eq!(
        ChatStateActor::native_history_execution_for_row(
            &ApiBackend::Messages,
            ToolSearchMode::Client,
        ),
        NativeHistoryExecution::Client
    );
    assert_eq!(
        ChatStateActor::native_history_execution_for_row(
            &ApiBackend::Messages,
            ToolSearchMode::Server,
        ),
        NativeHistoryExecution::Server
    );
    assert_eq!(
        ChatStateActor::native_history_execution_for_row(
            &ApiBackend::Messages,
            ToolSearchMode::Off,
        ),
        NativeHistoryExecution::Server
    );
    assert_eq!(
        ChatStateActor::native_history_execution_for_row(
            &ApiBackend::Responses,
            ToolSearchMode::Client,
        ),
        NativeHistoryExecution::Client
    );
    assert_eq!(
        ChatStateActor::native_history_execution_for_row(
            &ApiBackend::Responses,
            ToolSearchMode::Server,
        ),
        NativeHistoryExecution::Client
    );
    assert_eq!(
        ChatStateActor::native_history_execution_for_row(
            &ApiBackend::Interactions,
            ToolSearchMode::Client,
        ),
        NativeHistoryExecution::Client
    );
}

/// Steering `steer-m2-atomic-clear.md` #3 (actor side, test (ii)):
/// on an M2 (`Messages` + `ToolSearchMode::Client`) row, attempting to store a native switch
/// projection via `project_native_switch_history` is refused before
/// `commit_native_prepared_projection`, and `pending_projection` stays `None`.
#[tokio::test]
async fn m2_native_switch_store_refused_and_pending_stays_none() {
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    use xai_grok_sampling_types::conversation::projection::{Boundary, TargetRoute};

    let mut config = m2_messages_config(ToolSearchMode::Client);
    config.supports_search_tool = true;
    let (handle, _events, _token) = spawn_actor(vec![ConversationItem::user("hi")], config.clone());
    let active = Arc::new(AtomicBool::new(false));
    let domain = NativeReplayDomain {
        backend: config.api_backend.clone(),
        dialect: NativeReplayDialect::Messages,
        model: config.model.clone(),
        row: config.model.clone(),
        provider: "offline".into(),
        deployment: "unit".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", config.base_url),
        principal: "nonsecret-unit".into(),
    };
    let guard = handle
        .register_native_history_owner(
            "mock".into(),
            "switch:m2-client".into(),
            domain,
            NativeProjectionOwner::SwitchStore,
            active,
        )
        .await
        .expect("register SwitchStore owner");
    let spec = ToolSpec {
        name: "lookup_shipping_eta".to_owned(),
        description: Some("Lookup shipping ETA".to_owned()),
        parameters: json!({"type": "object"}),
        exposure: ToolExposure::Deferred,
        namespace: None,
    };
    let admission = xai_grok_sampling_types::SearchAdmission::for_row(true, &[spec.clone()]);
    let route = TargetRoute::new(ApiBackend::Messages, Boundary::Vertex, admission);
    let entry = crate::NativeHistoryEntry::captured(
        NativeHistoryRequirement::Selected,
        crate::NativeHistoryEntryIntent::SwitchStore(guard.token()),
    );
    let candidates = crate::NativeToolCandidates::builtins_only(vec![spec])
        .with_history_entry(entry)
        .expect("history entry");

    let err = handle
        .project_native_switch_history(candidates, config.model.clone(), None, route)
        .await
        .expect_err("M2 Messages + Client row must refuse native switch store");
    assert_eq!(err, NativeUnavailable::StaleHistory);
    assert_eq!(
        handle.native_projection_pending().await,
        Some(false),
        "pending_projection must remain None when M2 native switch store is refused"
    );
}

/// Variant of `m2_native_switch_store_refused_and_pending_stays_none` starting from a leftover
/// `pending_projection = Some(...)`: installing the `Messages` + `ToolSearchMode::Client` row
/// clears `pending_projection` atomically, a subsequent native switch store attempt via
/// `project_native_switch_history` is refused with `StaleHistory` without issuing any projection
/// write, and `pending_projection` stays `None`.
#[tokio::test]
async fn m2_native_switch_store_refused_after_leftover_pending_clear_and_pending_stays_none() {
    use std::sync::atomic::Ordering;
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    use xai_grok_sampling_types::conversation::projection::{Boundary, TargetRoute};

    let (handle, projection_calls, token, _server_config) =
        spawn_with_leftover_pending_projection().await;
    assert_eq!(
        handle.native_projection_pending().await,
        Some(true),
        "test must start from a leftover pending_projection = Some"
    );
    let calls_before = projection_calls.load(Ordering::SeqCst);

    let m2_config = m2_client_row_config();
    handle
        .install_transport_binding(crate::RequestTransportBinding {
            config: m2_config.clone(),
            credentials: crate::Credentials::default(),
        })
        .await;
    assert_eq!(
        handle.native_projection_pending().await,
        Some(false),
        "installing Messages + Client row must clear leftover pending_projection atomically"
    );

    let active = Arc::new(AtomicBool::new(false));
    let domain = NativeReplayDomain {
        backend: m2_config.api_backend.clone(),
        dialect: NativeReplayDialect::Messages,
        model: m2_config.model.clone(),
        row: m2_config.model.clone(),
        provider: "offline".into(),
        deployment: "unit".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", m2_config.base_url),
        principal: "nonsecret-unit".into(),
    };
    let guard = handle
        .register_native_history_owner(
            "mock".into(),
            "switch:m2-client-after-leftover".into(),
            domain,
            NativeProjectionOwner::SwitchStore,
            active,
        )
        .await
        .expect("register SwitchStore owner after atomic clear");
    let spec = ToolSpec {
        name: "lookup_shipping_eta".to_owned(),
        description: Some("Lookup shipping ETA".to_owned()),
        parameters: json!({"type": "object"}),
        exposure: ToolExposure::Deferred,
        namespace: None,
    };
    let admission = xai_grok_sampling_types::SearchAdmission::for_row(true, &[spec.clone()]);
    let route = TargetRoute::new(ApiBackend::Messages, Boundary::Vertex, admission);
    let entry = crate::NativeHistoryEntry::captured(
        NativeHistoryRequirement::Selected,
        crate::NativeHistoryEntryIntent::SwitchStore(guard.token()),
    );
    let candidates = crate::NativeToolCandidates::builtins_only(vec![spec])
        .with_history_entry(entry)
        .expect("history entry");

    let err = handle
        .project_native_switch_history(candidates, m2_config.model.clone(), None, route)
        .await
        .expect_err("M2 Messages + Client row must refuse native switch store after leftover clear");
    assert_eq!(err, NativeUnavailable::StaleHistory);
    assert_eq!(
        handle.native_projection_pending().await,
        Some(false),
        "pending_projection must stay None when M2 native switch store is refused after leftover clear"
    );
    assert_eq!(
        projection_calls.load(Ordering::SeqCst),
        calls_before,
        "neither SwitchStore registration nor refused M2 switch store may issue a projection write"
    );

    drop(guard);
    token.cancel();
}

struct HeldProjectionPersistence {
    inner: MockChatPersistence,
    hold_projection: Arc<AtomicBool>,
    projection_calls: Arc<std::sync::atomic::AtomicUsize>,
    held_acks: Arc<
        std::sync::Mutex<
            Vec<
                tokio::sync::oneshot::Sender<
                    Result<
                        xai_grok_sampling_types::conversation::native_search_history::NativeCompoundAck,
                        xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
                    >,
                >,
            >,
        >,
    >,
}

impl crate::ChatPersistence for HeldProjectionPersistence {
    fn persist_message(&mut self, item: &ConversationItem) {
        self.inner.persist_message(item);
    }
    fn persist_working_directory_switch_and_ack(
        &mut self,
        item: &ConversationItem,
    ) -> tokio::sync::oneshot::Receiver<Result<crate::StrictAppendAck, crate::StrictAppendError>>
    {
        self.inner.persist_working_directory_switch_and_ack(item)
    }
    fn replace_history(&mut self, items: &[ConversationItem]) {
        self.inner.replace_history(items);
    }
    fn replace_history_for_strip_and_ack(
        &mut self,
        items: &[ConversationItem],
    ) -> tokio::sync::oneshot::Receiver<std::io::Result<()>> {
        self.inner.replace_history_for_strip_and_ack(items)
    }
    fn flush(&mut self) {
        self.inner.flush();
    }
    fn read_native_history(
        &mut self,
    ) -> tokio::sync::oneshot::Receiver<
        Result<
            crate::persistence::native::NativeRead,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        self.inner.read_native_history()
    }
    fn persist_native_generation_and_ack(
        &mut self,
        write: crate::persistence::native::NativeWrite,
    ) -> tokio::sync::oneshot::Receiver<
        Result<
            crate::persistence::native::NativeAppendAck,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        self.inner.persist_native_generation_and_ack(write)
    }
    fn persist_native_projection_and_ack(
        &mut self,
        write: crate::persistence::native::NativeProjectionWrite,
    ) -> tokio::sync::oneshot::Receiver<
        Result<
            xai_grok_sampling_types::conversation::native_search_history::NativeCompoundAck,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        self.projection_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.hold_projection.load(std::sync::atomic::Ordering::SeqCst) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.held_acks.lock().unwrap().push(tx);
            return rx;
        }
        self.inner.persist_native_projection_and_ack(write)
    }
    fn persist_native_checkpoint_and_ack(
        &mut self,
        write: crate::persistence::native::NativeWrite,
        pending: crate::persistence::native::NativePendingProtection,
    ) -> tokio::sync::oneshot::Receiver<
        Result<
            crate::persistence::native::NativeAppendAck,
            xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable,
        >,
    > {
        self.inner.persist_native_checkpoint_and_ack(write, pending)
    }
}

fn m2_client_row_config() -> SamplingConfig {
    let mut cfg = m2_messages_config(ToolSearchMode::Client);
    cfg.model = "claude-m2-client".to_owned();
    cfg.supports_search_tool = true;
    cfg
}

async fn spawn_with_leftover_pending_projection() -> (
    crate::handle::ChatStateHandle,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio_util::sync::CancellationToken,
    SamplingConfig,
) {
    use xai_grok_sampling_types::conversation::native_search_history::NativeUnavailable;
    use xai_grok_sampling_types::conversation::projection::{Boundary, TargetRoute};

    let mut server_config = m2_messages_config(ToolSearchMode::Server);
    server_config.model = "claude-server-selected".to_owned();
    server_config.supports_search_tool = true;
    let hold_projection = Arc::new(AtomicBool::new(true));
    let projection_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let held_acks = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (mock, _rx) = MockChatPersistence::new();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    let short = Duration::from_millis(20);
    let timeouts = NativeTimeouts {
        reconcile_ack: short,
        reconcile_moved_read: short,
        reconcile_moved_disk_read: short,
        projection_ack: short,
        projection_retry_ack: short,
        ..NativeTimeouts::PRODUCTION
    };
    let handle = ChatStateActor::spawn_with_native_timeouts(
        vec![ConversationItem::user("seed prompt")],
        server_config.clone(),
        PruningConfig::default(),
        Box::new(HeldProjectionPersistence {
            inner: mock,
            hold_projection,
            projection_calls: Arc::clone(&projection_calls),
            held_acks,
        }),
        event_tx,
        token.clone(),
        timeouts,
    );
    let active = Arc::new(AtomicBool::new(true));
    let domain = NativeReplayDomain {
        backend: ApiBackend::Messages,
        dialect: NativeReplayDialect::Messages,
        model: server_config.model.clone(),
        row: server_config.model.clone(),
        provider: "offline".into(),
        deployment: "unit".into(),
        deployment_revision: "1".into(),
        endpoint: format!("{}/messages", server_config.base_url),
        principal: "nonsecret-unit".into(),
    };
    let guard = handle
        .register_native_history_owner(
            "mock".into(),
            "owner-selected".into(),
            domain,
            NativeProjectionOwner::OwningPrimary,
            active,
        )
        .await
        .expect("register OwningPrimary");
    let spec = ToolSpec {
        name: "lookup_shipping_eta".to_owned(),
        description: Some("Lookup shipping ETA".to_owned()),
        parameters: json!({"type": "object"}),
        exposure: ToolExposure::Deferred,
        namespace: None,
    };
    let entry = crate::NativeHistoryEntry::captured(
        NativeHistoryRequirement::Selected,
        crate::NativeHistoryEntryIntent::OwningPrimary(guard.token()),
    );
    let candidates = crate::NativeToolCandidates::builtins_only(vec![spec.clone()])
        .with_history_entry(entry)
        .expect("history entry");
    let (request, _binding) = handle
        .build_request_with_binding(
            candidates,
            None,
            false,
            None,
            "mock".into(),
            "req-selected".into(),
        )
        .await
        .expect("bound build");
    let preparation = request
        .native_bound_preparation
        .clone()
        .expect("Selected build produced NativeBoundPreparation");
    let admission = xai_grok_sampling_types::SearchAdmission::for_row(true, &[spec]);
    let route = TargetRoute::new(ApiBackend::Messages, Boundary::Vertex, admission);
    let err = handle
        .commit_native_history_projection(preparation, request, route)
        .await
        .expect_err("held projection ack times out as Indeterminate");
    assert_eq!(err, NativeUnavailable::Indeterminate);
    drop(guard);
    assert_eq!(
        handle.native_projection_pending().await,
        Some(true),
        "setup: timed-out Selected commit must leave pending_projection = Some"
    );
    (handle, projection_calls, token, server_config)
}

/// Steering `steer-m2-atomic-clear.md` #1/#2 (test (i), `InstallTransportBinding`):
/// an earlier `Selected` non-M2 (`Messages` + `Server`) row leaves `pending_projection = Some(...)`
/// after a timed-out projection write; installing a `Messages` + `ToolSearchMode::Client` row via
/// `InstallTransportBinding` clears `pending_projection` atomically inside that single command,
/// and an immediate `ReconcileNativeHistoryProjection` (as issued by mid-turn `CompactSession`)
/// returns early without swapping conversation or disturbing an open M2 `answer_window`.
#[tokio::test]
async fn m2_row_install_atomically_clears_leftover_pending_projection() {
    use std::sync::atomic::Ordering;

    let m2_config = m2_client_row_config();
    let (handle, projection_calls, token, mut other_server) =
        spawn_with_leftover_pending_projection().await;
    other_server.model = "claude-server-2".to_owned();
    handle
        .install_transport_binding(crate::RequestTransportBinding {
            config: other_server,
            credentials: crate::Credentials::default(),
        })
        .await;
    assert_eq!(
        handle.native_projection_pending().await,
        Some(true),
        "switching to another Messages + Server row must preserve pending_projection"
    );

    handle
        .install_transport_binding(crate::RequestTransportBinding {
            config: m2_config,
            credentials: crate::Credentials::default(),
        })
        .await;
    assert_eq!(
        handle.native_projection_pending().await,
        Some(false),
        "InstallTransportBinding to Messages + Client must clear pending_projection atomically"
    );

    // Open an M2 answer window and queue a deferred user push.
    handle.push_model_output(m2_call("toolu_m2_live"));
    handle.push_assistant_response(ConversationItem::assistant(""));
    let ack_h = handle.clone();
    let deferred = tokio::spawn(async move {
        ack_h
            .push_user_message_and_ack(ConversationItem::user("deferred-during-m2-compact"))
            .await
    });
    let _ = handle.get_conversation().await;
    assert!(
        !deferred.is_finished(),
        "user push must remain deferred while M2 answer_window is open"
    );

    // Mid-window CompactSession reconcile returns early (no persistence call, no swap,
    // no synthetic zero-hit Output).
    let calls_before = projection_calls.load(Ordering::SeqCst);
    handle
        .reconcile_native_history_projection()
        .await
        .expect("reconcile returns Ok(()) early when pending_projection is None");
    assert_eq!(
        projection_calls.load(Ordering::SeqCst),
        calls_before,
        "reconcile must return early without issuing any persistence write"
    );
    assert!(
        !deferred.is_finished(),
        "early reconcile must leave M2 answer_window open (no premature flush)"
    );

    // Real M2 answer arrives intact (`AnswerNotLost`) and flushes deferred push after it.
    handle.push_unreported_model_output(m2_output("toolu_m2_live", &["lookup_shipping_eta"]));
    tokio::time::timeout(Duration::from_secs(2), deferred)
        .await
        .expect("deferred push flushes after real M2 Output")
        .expect("deferred push join ok");
    let conv = handle.get_conversation().await;
    let out_pos = conv
        .iter()
        .position(|i| {
            i.discovery()
                .is_some_and(|d| d.is_client_output() && d.call_id() == Some("toolu_m2_live"))
        })
        .expect("real M2 Output present");
    let out_tools = conv[out_pos].discovery().unwrap().tools().len();
    assert_eq!(out_tools, 1, "real M2 hits must survive intact (AnswerNotLost)");
    let def_pos = conv
        .iter()
        .position(|i| matches!(i, ConversationItem::User(u) if user_text(u) == "deferred-during-m2-compact"))
        .expect("deferred user push flushed");
    assert!(
        def_pos > out_pos,
        "deferred user push must land strictly after real M2 Output"
    );
    token.cancel();
}

/// Steering `steer-m2-atomic-clear.md` sibling test for `ReplaceExpectedTransportBinding`:
/// applied M2 install clears a leftover `pending_projection` atomically inside that single command,
/// while an unapplied (mismatched expected binding) call leaves `pending_projection` untouched.
#[tokio::test]
async fn m2_replace_expected_transport_binding_atomically_clears_leftover_pending_projection() {
    use std::sync::atomic::Ordering;

    // Applied case: single command transitions leftover pending_projection -> None.
    {
        let (handle, projection_calls, token, server_config) =
            spawn_with_leftover_pending_projection().await;
        let calls_before = projection_calls.load(Ordering::SeqCst);
        let applied = handle
            .replace_expected_transport_binding(
                crate::RequestTransportBinding {
                    config: server_config,
                    credentials: crate::Credentials::default(),
                },
                crate::RequestTransportBinding {
                    config: m2_client_row_config(),
                    credentials: crate::Credentials::default(),
                },
            )
            .await;
        assert_eq!(applied, Some(true), "expected transport binding must match");
        assert_eq!(
            handle.native_projection_pending().await,
            Some(false),
            "ReplaceExpectedTransportBinding (applied) to Messages + Client must clear pending_projection atomically"
        );
        handle
            .reconcile_native_history_projection()
            .await
            .expect("reconcile returns Ok(()) early after atomic clear");
        assert_eq!(
            projection_calls.load(Ordering::SeqCst),
            calls_before,
            "reconcile must not issue any persistence write after atomic clear"
        );
        token.cancel();
    }

    // Unapplied case: mismatched expected binding does not install M2 and preserves pending_projection.
    {
        let (handle, _projection_calls, token, mut wrong_expected) =
            spawn_with_leftover_pending_projection().await;
        wrong_expected.model = "claude-different-model".to_owned();
        let applied = handle
            .replace_expected_transport_binding(
                crate::RequestTransportBinding {
                    config: wrong_expected,
                    credentials: crate::Credentials::default(),
                },
                crate::RequestTransportBinding {
                    config: m2_client_row_config(),
                    credentials: crate::Credentials::default(),
                },
            )
            .await;
        assert_eq!(
            applied,
            Some(false),
            "mismatched expected transport binding must not apply"
        );
        assert_eq!(
            handle.native_projection_pending().await,
            Some(true),
            "unapplied ReplaceExpectedTransportBinding must preserve leftover pending_projection"
        );
        token.cancel();
    }
}

/// Steering `steer-m2-atomic-clear.md` sibling test for `UpdateSamplingConfig`:
/// installing a `Messages` + `ToolSearchMode::Client` config clears a leftover
/// `pending_projection` atomically inside that single command, while a non-M2 config preserves it.
#[tokio::test]
async fn m2_update_sampling_config_atomically_clears_leftover_pending_projection() {
    use std::sync::atomic::Ordering;

    // M2 case: single UpdateSamplingConfig clears leftover pending_projection immediately.
    {
        let (handle, projection_calls, token, _server) =
            spawn_with_leftover_pending_projection().await;
        let calls_before = projection_calls.load(Ordering::SeqCst);
        handle.update_sampling_config(m2_client_row_config());
        assert_eq!(
            handle.native_projection_pending().await,
            Some(false),
            "UpdateSamplingConfig to Messages + Client must clear pending_projection atomically"
        );
        handle
            .reconcile_native_history_projection()
            .await
            .expect("reconcile returns Ok(()) early after atomic clear");
        assert_eq!(
            projection_calls.load(Ordering::SeqCst),
            calls_before,
            "reconcile must not issue any persistence write after atomic clear"
        );
        token.cancel();
    }

    // Non-M2 case: updating to another Messages + Server row preserves pending_projection.
    {
        let (handle, _projection_calls, token, mut other_server) =
            spawn_with_leftover_pending_projection().await;
        other_server.model = "claude-server-2".to_owned();
        handle.update_sampling_config(other_server);
        assert_eq!(
            handle.native_projection_pending().await,
            Some(true),
            "UpdateSamplingConfig to Messages + Server must preserve leftover pending_projection"
        );
        token.cancel();
    }
}

/// Steering `steer-m2-atomic-clear.md` sibling test for `RestoreSnapshot` (`restore_snapshot`):
/// restoring a snapshot whose `sampling_config` is `Messages` + `ToolSearchMode::Client` clears a
/// leftover `pending_projection` atomically inside that single command, while restoring a non-M2
/// snapshot preserves it.
#[tokio::test]
async fn m2_restore_snapshot_atomically_clears_leftover_pending_projection() {
    use std::sync::atomic::Ordering;

    // M2 case: single restore_snapshot clears leftover pending_projection immediately.
    {
        let (handle, projection_calls, token, _server) =
            spawn_with_leftover_pending_projection().await;
        let mut snap = handle.snapshot().await.expect("snapshot");
        assert_eq!(
            handle.native_projection_pending().await,
            Some(true),
            "snapshot query must leave pending_projection = Some before restore_snapshot"
        );
        snap.sampling_config = m2_client_row_config();
        let calls_before = projection_calls.load(Ordering::SeqCst);
        handle.restore_snapshot(snap);
        assert_eq!(
            handle.native_projection_pending().await,
            Some(false),
            "RestoreSnapshot to Messages + Client must clear pending_projection atomically"
        );
        handle
            .reconcile_native_history_projection()
            .await
            .expect("reconcile returns Ok(()) early after atomic clear");
        assert_eq!(
            projection_calls.load(Ordering::SeqCst),
            calls_before,
            "reconcile must not issue any persistence write after atomic clear"
        );
        token.cancel();
    }

    // Non-M2 case: restoring a Messages + Server snapshot preserves leftover pending_projection.
    {
        let (handle, _projection_calls, token, mut other_server) =
            spawn_with_leftover_pending_projection().await;
        let mut snap = handle.snapshot().await.expect("snapshot");
        other_server.model = "claude-server-2".to_owned();
        snap.sampling_config = other_server;
        handle.restore_snapshot(snap);
        assert_eq!(
            handle.native_projection_pending().await,
            Some(true),
            "RestoreSnapshot to Messages + Server must preserve leftover pending_projection"
        );
        token.cancel();
    }
}

/// R2b (formal xcheck point 5, lab 03811e6): the atomic clear covers every row that cannot be
/// Selected. A leftover pending projection from a Selected row is cleared on a switch to a
/// Responses + Client row too, not only Messages + Client.
#[tokio::test]
async fn r2b_update_sampling_config_to_responses_client_clears_leftover_pending_projection() {
    let (handle, _projection_calls, token, _server) = spawn_with_leftover_pending_projection().await;
    handle.update_sampling_config(responses_config());
    assert_eq!(
        handle.native_projection_pending().await,
        Some(false),
        "UpdateSamplingConfig to Responses + Client must clear pending_projection atomically"
    );
    token.cancel();
}
