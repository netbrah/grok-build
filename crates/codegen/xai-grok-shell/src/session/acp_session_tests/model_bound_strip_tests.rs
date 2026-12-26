//! Retry notices never rewrite the canonical conversation.

use super::support::*;
use super::*;
use xai_grok_sampler::{InferenceLatencyStats, RequestId, SamplingEvent};
use xai_grok_sampling_types::{
    BackendToolCallItem, BackendToolKind, ConversationItem, ConversationResponse,
};

fn model_bound_history() -> Vec<ConversationItem> {
    use xai_grok_sampling_types as t;
    let web_search: t::rs::WebSearchToolCall = serde_json::from_value(serde_json::json!({
        "action": {"type": "search", "query": "opaque state"},
        "id": "ws_mbs",
        "status": "completed"
    }))
    .expect("valid web search fixture");
    vec![
        ConversationItem::user("question for source model"),
        ConversationItem::Reasoning(t::rs::ReasoningItem {
            id: Some("rs_mbs".to_string()),
            summary: vec![t::rs::SummaryPart::SummaryText(t::rs::SummaryTextContent {
                text: "private continuation".to_string(),
            })],
            content: None,
            encrypted_content: Some("provider-signature".to_string()),
            status: None,
        }.into()),
        ConversationItem::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::WebSearch(web_search),
        }),
        ConversationItem::assistant("portable answer"),
    ]
}

fn has_model_bound_items(conv: &[ConversationItem]) -> bool {
    conv.iter()
        .any(|item| matches!(item, ConversationItem::Reasoning(_) | ConversationItem::BackendToolCall(_)))
}

async fn seed(actor: &SessionActor, items: Vec<ConversationItem>) {
    actor.chat_state_handle.replace_conversation(items);
    let conv = actor.chat_state_handle.get_conversation().await;
    assert!(has_model_bound_items(&conv), "precondition: model-bound items seeded");
}

/// The deferred apply runs inline in the ordered drainer; yield for a bounded settle.
async fn settle() {
    let _ = tokio::time::timeout(std::time::Duration::from_millis(100), async {
        loop {
            tokio::task::yield_now().await;
        }
    })
    .await;
}

async fn wait_for_conversation(
    actor: &SessionActor,
    cond: impl Fn(&[ConversationItem]) -> bool,
) -> Vec<ConversationItem> {
    let poll = async {
        loop {
            let conv = actor.chat_state_handle.get_conversation().await;
            if cond(&conv) {
                return conv;
            }
            tokio::task::yield_now().await;
        }
    };
    match tokio::time::timeout(std::time::Duration::from_secs(5), poll).await {
        Ok(conv) => conv,
        Err(_) => actor.chat_state_handle.get_conversation().await,
    }
}

fn own_request(actor: &SessionActor, request_id: &RequestId) {
    let (tx, _rx) = tokio::sync::oneshot::channel();
    actor.turn_stream_drained.lock().insert(
        request_id.clone(),
        crate::session::acp_session::StreamOwnership::with_waiter(Some(tx)),
    );
}

fn completed_event(request_id: &RequestId) -> SamplingEvent {
    SamplingEvent::Completed {
        request_id: request_id.clone(),
        response: Box::new(ConversationResponse {
            items: vec![ConversationItem::assistant("recovered")],
            stop_reason: None,
            usage: None,
            cost_usd_ticks: None,
            message_chunks_emitted: 1,
            doom_loop_signals: Vec::new(),
            stop_message: None,
            message_id: None,
            raw_stop_reason: None,
            stop_sequence: None,
        }),
        metrics: InferenceLatencyStats::default(),
    }
}

fn failed_event(request_id: &RequestId) -> SamplingEvent {
    SamplingEvent::Failed {
        request_id: request_id.clone(),
        error: xai_grok_sampler::SamplingErrorInfo {
            kind: xai_grok_sampler::SamplingErrorKind::Api,
            message: "503 Service Unavailable".to_string(),
            status_code: Some(503),
            is_retryable: false,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            model_metadata: None,
            empty_response_context: None,
            doom_loop_triggers: None,
            doom_loop_aborted_at_chunk: None,
            credential: xai_grok_sampling_types::SentCredential::Unknown,
        },
    }
}

fn model_bound_stripped(request_id: &RequestId, stripped: usize) -> SamplingEvent {
    SamplingEvent::ModelBoundStateStripped {
        request_id: request_id.clone(),
        stripped,
    }
}

/// Completion consumes the retry notice and keeps the native record.
#[tokio::test(flavor = "current_thread")]
async fn model_bound_strip_preserves_history_on_completed_terminal() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
            let actor =
                Arc::new(create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await);
            seed(&actor, model_bound_history()).await;
            let rid = RequestId::from("req-mbs-completed");
            own_request(&actor, &rid);

            actor
                .handle_sampling_event(model_bound_stripped(&rid, 2))
                .await;
            settle().await;
            let buffered = actor.chat_state_handle.get_conversation().await;
            assert!(
                has_model_bound_items(&buffered),
                "the strip must be buffered, not persisted, on the event: {buffered:?}"
            );
            assert!(
                actor.pending_model_bound_strip.lock().contains_key(&rid),
                "a pending model-bound strip entry must exist after the event"
            );

            actor.handle_sampling_event(completed_event(&rid)).await;
            let conv = wait_for_conversation(&actor, |c| actor.pending_model_bound_strip.lock().is_empty() && has_model_bound_items(c)).await;
            assert_eq!(conv.len(), model_bound_history().len());
            assert!(
                actor.pending_model_bound_strip.lock().is_empty(),
                "the pending entry must be cleared after the terminal"
            );
        })
        .await;
}

/// A failed attempt has no accepted overlay.
#[tokio::test(flavor = "current_thread")]
async fn model_bound_strip_preserves_history_on_failed_terminal() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
            let actor =
                Arc::new(create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await);
            seed(&actor, model_bound_history()).await;
            let rid = RequestId::from("req-mbs-failed");
            own_request(&actor, &rid);

            actor
                .handle_sampling_event(model_bound_stripped(&rid, 2))
                .await;
            settle().await;

            actor.handle_sampling_event(failed_event(&rid)).await;
            let conv = wait_for_conversation(&actor, |c| actor.pending_model_bound_strip.lock().is_empty() && has_model_bound_items(c)).await;
            assert_eq!(conv.len(), model_bound_history().len());
            assert!(
                actor.pending_model_bound_strip.lock().is_empty(),
                "the pending entry must be cleared after the terminal"
            );
        })
        .await;
}

/// Without a `ModelBoundStateStripped` event the terminal must not touch stored history.
#[tokio::test(flavor = "current_thread")]
async fn no_model_bound_strip_event_means_no_persist() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
            let actor =
                Arc::new(create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await);
            seed(&actor, model_bound_history()).await;
            let rid = RequestId::from("req-mbs-none");
            own_request(&actor, &rid);

            actor.handle_sampling_event(completed_event(&rid)).await;
            settle().await;

            let conv = actor.chat_state_handle.get_conversation().await;
            assert!(
                has_model_bound_items(&conv),
                "no strip event must mean stored history is untouched: {conv:?}"
            );
        })
        .await;
}

/// The stored conversation may have been replaced (e.g. by a rewind) after the strip event
/// was buffered: the terminal must leave the new history intact.
#[tokio::test(flavor = "current_thread")]
async fn model_bound_strip_on_already_portable_history_is_no_match() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
            let actor =
                Arc::new(create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await);
            seed(&actor, model_bound_history()).await;
            let rid = RequestId::from("req-mbs-nomatch");
            own_request(&actor, &rid);

            actor
                .handle_sampling_event(model_bound_stripped(&rid, 2))
                .await;
            settle().await;
            // Rewind-shaped replacement: stored history is now portable-only.
            actor
                .chat_state_handle
                .replace_conversation(vec![
                    ConversationItem::user("rewound question"),
                    ConversationItem::assistant("rewound answer"),
                ]);
            let _ = actor.chat_state_handle.get_conversation().await; // sync point

            actor.handle_sampling_event(completed_event(&rid)).await;
            settle().await;

            let conv = actor.chat_state_handle.get_conversation().await;
            assert_eq!(conv.len(), 2, "the replaced history must be intact");
            assert!(
                !has_model_bound_items(&conv),
                "the replaced history was already portable"
            );
            assert!(
                actor.pending_model_bound_strip.lock().is_empty(),
                "the pending entry must be cleared even on NoMatch"
            );
        })
        .await;
}

/// Rewind claims the history: queued model-bound strip work is invalidated synchronously
/// (mirror of the image-strip `cancel_pending_image_strips_for_rewind` wiring — the
/// concordance MINOR on XSWITCH-1). The strip must not apply against the post-rewind
/// state; a session that needs it again re-pays the 503 + strip cycle (the accepted
/// CROSSWIRE-1 baseline), which is the conservative, barrier-safe direction.
#[tokio::test(flavor = "current_thread")]
async fn rewind_cancels_queued_model_bound_strip() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
            let actor =
                Arc::new(create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await);
            seed(&actor, model_bound_history()).await;

            let rid = RequestId::from("req-mbs-rewind-queued");
            own_request(&actor, &rid);
            actor
                .handle_sampling_event(model_bound_stripped(&rid, 2))
                .await;
            assert!(
                actor.pending_model_bound_strip.lock().contains_key(&rid),
                "precondition: strip queued until terminal"
            );

            // Give the seeded turn a tracked prompt so the rewind target is valid
            // (handle_rewind early-returns success:false for target >= current index).
            let mut snapshot = actor
                .chat_state_handle
                .snapshot()
                .await
                .expect("snapshot available");
            if let ConversationItem::User(first) = &mut snapshot.conversation[0] {
                first.prompt_index = Some(0);
            }
            snapshot.prompt_index = 1;
            snapshot.prompt_texts = vec!["switch turn".into()];
            actor.chat_state_handle.restore_snapshot(snapshot);
            let _ = actor.chat_state_handle.get_conversation().await;

            let response = actor
                .handle_rewind(RewindRequest {
                    target_prompt_index: 0,
                    force: true,
                    mode: RewindMode::ConversationOnly,
                })
                .await
                .expect("rewind call completes");
            assert!(
                response.success,
                "rewind must succeed, not early-return: {:?}",
                response.error
            );

            assert!(
                actor.pending_model_bound_strip.lock().is_empty(),
                "rewind must cancel queued model-bound strip work (mirror of the image-strip rewind cancel)"
            );

            // A terminal arriving after the rewind is a no-op: the entry is gone, so
            // nothing persists against the post-rewind state.
            actor.handle_sampling_event(completed_event(&rid)).await;
            settle().await;
            assert!(
                actor.pending_model_bound_strip.lock().is_empty(),
                "a post-rewind terminal must not resurrect the cancelled strip"
            );
        })
        .await;
}

/// Replay the captured order diagnostic with a structured rejection code.
const ORDER_400_BODY: &str = include_str!(
    "../../../../xai-grok-sampling-types/testdata/order_400/bk_bucketed_opus55_body.json"
);

fn order_400_store_items() -> Vec<ConversationItem> {
    use xai_grok_sampling_types as t;
    let mut reasoning = t::synthesized_reasoning_item("OLD_ORDER_THINKING");
    reasoning.encrypted_content = Some("sig-order-400".to_string());
    let mut assistant = t::AssistantItem {
        replay: None,
        content: "portable answer".into(),
        tool_calls: Vec::new(),
        model_id: None,
        model_fingerprint: None,
        reasoning_effort: None,
    };
    assistant.add_tool_call(t::ToolCall {
        namespace: None,
        id: "toolu_order".into(),
        name: "void_invoice".into(),
        arguments: "{}".into(),
    });
    let discovery = |raw: serde_json::Value| ConversationItem::Discovery {
        item: t::conversation::tool_search::ToolSearchItem::from_wire(raw)
            .expect("discovery fixture"),
    };
    vec![
        ConversationItem::user("question for source model"),
        ConversationItem::Reasoning(reasoning.into()),
        ConversationItem::Assistant(assistant),
        ConversationItem::tool_result("toolu_order", "voided"),
        ConversationItem::user("follow up"),
        discovery(serde_json::json!({
            "type": "tool_search_call",
            "id": "tsc_02005a6c7856d15c016ab6aa70e9208194bc939a9b4707c556",
            "call_id": "call_AOphypzlL1KKckJugyBS2PYn",
            "status": "completed",
            "execution": "client",
            "arguments": { "query": "crm order management", "limit": 8 }
        })),
        discovery(serde_json::json!({
            "type": "tool_search_output",
            "id": "tso_01a0d978-6771-7420-8b21-567a1f96b61c",
            "call_id": "call_AOphypzlL1KKckJugyBS2PYn",
            "status": "completed",
            "execution": "client",
            "tools": [{
                "type": "namespace",
                "name": "mcp__ratchet_fixture",
                "tools": [{ "type": "function", "name": "crm_fixture_tool_00" }]
            }]
        })),
    ]
}

fn order_400_refusal() -> xai_grok_test_support::ScriptedResponse {
    xai_grok_test_support::ScriptedResponse::json(
        400,
        {
            let mut body: serde_json::Value = serde_json::from_str(ORDER_400_BODY).unwrap();
            body["error"]["code"] = "invalid_signature".into();
            body
        },
    )
}

fn order_400_success() -> xai_grok_test_support::ScriptedResponse {
    let frames = vec![
        serde_json::json!({"type":"message_start","message":{"id":"msg_order","type":"message","role":"assistant","model":"test","content":[],"stop_reason":null,
            "usage":{"input_tokens":10,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":3,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":0}}}}),
        serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"NEW_TURN_REASONING"}}),
        serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-new-turn"}}),
        serde_json::json!({"type":"content_block_stop","index":0}),
        serde_json::json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"recovered"}}),
        serde_json::json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":""}}),
        serde_json::json!({"type":"content_block_stop","index":1}),
        serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
            "usage":{"input_tokens":10,"output_tokens":5,"thinking_tokens":4,"cache_read_input_tokens":3}}),
        serde_json::json!({"type":"message_stop"}),
    ];
    xai_grok_test_support::ScriptedResponse::sse(
        frames
            .into_iter()
            .map(|frame| xai_grok_test_support::SseEvent::data(frame.to_string()))
            .collect(),
    )
}

fn thinking_texts(req: &xai_grok_sampling_types::messages::MessagesRequest) -> Vec<String> {
    use xai_grok_sampling_types::messages::{ContentBlock, MessageContent};
    let mut texts = Vec::new();
    for message in req.messages() {
        let MessageContent::Blocks(blocks) = &message.content else {
            continue;
        };
        for block in blocks {
            if let ContentBlock::Thinking { thinking, .. } = block {
                texts.push(thinking.clone());
            }
        }
    }
    texts
}

#[tokio::test(flavor = "current_thread")]
#[serial_test::serial]
async fn order_400_commits_overlay_only_on_accepted_response() {
    let _retry_env = xai_grok_test_support::EnvGuard::unset("GROK_MAX_RETRIES");
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
            let (chat_persistence, mut persist_rx) = xai_chat_state::MockChatPersistence::new();
            let actor = Arc::new(
                create_test_actor_with_chat_persistence(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence_tx,
                    Box::new(chat_persistence),
                )
                .await
                .0,
            );


            let server = xai_grok_test_support::MockInferenceServer::start()
                .await
                .expect("mock inference server");
            server.enqueue_response("/v1/messages", order_400_refusal());
            server.enqueue_response("/v1/messages", order_400_success());
            let config = xai_grok_sampler::SamplerConfig {
                base_url: server.url(),
                model: "test".into(),
                api_key: Some("test-key".into()),
                api_backend: xai_grok_sampler::ApiBackend::Messages,
                max_retries: Some(5),
                max_completion_tokens: Some(4096),
                ..Default::default()
            };
            let binding = config.replay_affinity(&Default::default());
            let mut canonical = order_400_store_items();
            xai_grok_sampling_types::HistoryProjector::stamp(&mut canonical, &binding, 0, &Default::default());
            seed(&actor, canonical.clone()).await;
            let _ = persist_rx.drain();
            let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
            let sampler = xai_grok_sampler::SamplerActor::spawn(
                config.clone(),
                xai_grok_sampler::RetryPolicy {
                    max_retries: 5,
                    ..Default::default()
                },
                event_tx,
            );
            let rid = RequestId::from("order-400-persist");
            own_request(&actor, &rid);
            let request = {
                let mut items = canonical;
                // Discovery stays in the store. The sampler request is the
                // open tool loop, so the first body carries one signed thinking
                // block and the strip has something to remove.
                items.retain(|item| item.discovery().is_none());
                xai_grok_sampling_types::ConversationRequest {
                    items,
                    ..Default::default()
                }
            };
            let collected = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                sampler.submit_and_collect_with_config(rid.clone(), request, config),
            )
            .await
            .expect("order-400 request finished");

            let mut strips = 0usize;
            let mut saw_terminal = false;
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                while let Ok(event) = event_rx.try_recv() {
                    if matches!(event, SamplingEvent::ModelBoundStateStripped { .. }) {
                        strips += 1;
                        actor.handle_sampling_event(event).await;
                    } else if matches!(
                        event,
                        SamplingEvent::Completed { .. } | SamplingEvent::Failed { .. }
                    ) {
                        saw_terminal = true;
                        actor.handle_sampling_event(event).await;
                    }
                }
                if saw_terminal || tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::task::yield_now().await;
            }
            assert!(
                collected.result.is_ok(),
                "the stripped retry succeeds: {:?}",
                collected.result.as_ref().err()
            );

            assert_eq!(strips, 1, "one surgical retry");
            let stripped = actor.chat_state_handle.get_conversation().await;
            assert!(
                stripped
                    .iter()
                    .any(|item| matches!(item, ConversationItem::Reasoning(_))),
                "the stored conversation retains reasoning: {stripped:?}"
            );
            assert_eq!(
                stripped
                    .iter()
                    .filter(|item| item.discovery().is_some())
                    .count(),
                2,
                "the discovery pair is kept: {stripped:?}"
            );

            assert!(!persist_rx.drain().into_iter().any(|record| matches!(
                record, xai_chat_state::PersistenceRecord::ReplaceHistoryForStrip(_)
            )));
            let (response, _) = collected.result.expect("checked ok");
            actor
                .record_response_items(response.items, response.usage.is_some())
                .await;
            actor
                .chat_state_handle
                .push_user_message(ConversationItem::user("what did you do"));
            let stored = actor.chat_state_handle.get_conversation().await;
            let mut request = xai_grok_sampling_types::ConversationRequest::from_items(stored)
                .with_model("test");
            xai_grok_sampling_types::HistoryProjector::project(&mut request, &binding, &Default::default());
            let next = xai_grok_sampling_types::build_messages_request(&request);
            let texts = thinking_texts(&next);
            assert!(
                texts.iter().all(|text| text != "OLD_ORDER_THINKING"),
                "the next request must not carry the rejected signature: {texts:?}"
            );
            assert!(
                texts.iter().any(|text| text == "NEW_TURN_REASONING"),
                "the next request carries the retried turn's reasoning: {texts:?}"
            );
        })
        .await;
}
