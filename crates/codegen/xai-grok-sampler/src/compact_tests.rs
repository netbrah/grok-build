use super::*;
use axum::{
    Json, Router,
    body::Bytes,
    http::StatusCode,
    response::{
        IntoResponse,
        sse::{Event, Sse},
    },
    routing::post,
};
use futures_util::stream;
use serde_json::{Value, json};
use std::sync::Mutex;
use tokio::net::TcpListener;
use xai_grok_sampling_types::{
    AnthropicBeta, ConversationItem, HistoryProjector, ModelFamily, PrefixPurpose, SamplingConfig,
    ToolSpec, WireCapabilities,
};
use xai_grok_test_support::sse;

async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, server)
}

fn compiled(backend: ApiBackend, purpose: PrefixPurpose) -> ConversationRequest {
    HistoryProjector::compile_prefix(
        &SamplingConfig {
            model: "fixture".into(),
            api_backend: backend,
            max_completion_tokens: Some(512),
            ..Default::default()
        },
        ConversationRequest {
            items: vec![
                ConversationItem::system("base"),
                ConversationItem::user("first"),
            ],
            x_grok_conv_id: Some("conversation".into()),
            x_grok_session_id: Some("lineage".into()),
            tools: ["read", "list"]
                .into_iter()
                .map(|name| ToolSpec {
                    name: name.into(),
                    description: Some("declaration".into()),
                    parameters: json!({"type":"object","properties":{}}),
                    namespace: None,
                    exposure: Default::default(),
                })
                .collect(),
            ..Default::default()
        },
        purpose,
    )
}

fn client_config(url: &str, api_backend: ApiBackend) -> SamplerConfig {
    SamplerConfig {
        base_url: url.into(),
        model: "fixture".into(),
        api_backend,
        max_completion_tokens: Some(512),
        ..Default::default()
    }
}

#[tokio::test]
async fn compaction_install_limit_includes_the_complete_tool_declarations() {
    use xai_grok_sampling_types::request_validation::{
        MAX_ENCODED_MESSAGES_REQUEST_BYTES, RequestValidationError,
    };
    let client =
        SamplingClient::new(client_config("http://127.0.0.1:1", ApiBackend::Messages)).unwrap();
    let mut request = compiled(ApiBackend::Messages, PrefixPurpose::Main);
    client
        .check_compacted_messages_caps(request.clone())
        .unwrap();
    request.tools[0].description = Some("x".repeat(MAX_ENCODED_MESSAGES_REQUEST_BYTES as usize));
    assert!(matches!(
        client.check_compacted_messages_caps(request),
        Err(RequestValidationError::EncodedBodyTooLarge { .. })
    ));
}

#[tokio::test]
async fn codex_compact_unary_path_body_and_no_second_request() {
    for status in [
        StatusCode::OK,
        StatusCode::UNAUTHORIZED,
        StatusCode::UNPROCESSABLE_ENTITY,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::SERVICE_UNAVAILABLE,
    ] {
        let received = Arc::new(Mutex::new(Vec::new()));
        let capture = received.clone();
        let app = Router::new().fallback(post(move |uri: axum::http::Uri, headers: HeaderMap, body: Bytes| {
            let capture = capture.clone();
            async move {
                let body: Value = serde_json::from_slice(&body).unwrap();
                capture.lock().unwrap().push((uri, headers, body));
                let reply = if status.is_success() {
                    json!({
                        "id":"response-1", "object":"response.compaction",
                        "output":[
                            {"type":"message","role":"user","content":[{"type":"input_text","text":"retained request"}]},
                            {"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"  summary\n"}]},
                            {"type":"compaction","encrypted_content":"opaque"}
                        ],
                        "usage":{"input_tokens":123,"output_tokens":5}
                    })
                } else {
                    json!({"error":{"message":"unavailable"}})
                };
                (status,Json(reply))
            }
        }));
        let (url, server) = serve(app).await;
        let mut cfg = client_config(&url, ApiBackend::Responses);
        cfg.model_family = Some(ModelFamily::Codex);
        let request = compiled(ApiBackend::Responses, PrefixPurpose::Compact);
        let unsupported = SamplingClient::new(cfg.clone()).unwrap();
        assert!(!unsupported.supports_codex_compaction());
        assert!(
            unsupported
                .compact_codex_conversation(request.clone(), "base")
                .await
                .is_err()
        );
        wire_tests::bind_route(
            &mut cfg,
            WireCapabilities {
                supports_remote_compaction: true,
                ..Default::default()
            },
        );
        let mut tiny = cfg.clone();
        tiny.max_request_bytes = std::num::NonZeroU64::new(1);
        let capped = SamplingClient::new(tiny).unwrap();
        assert!(matches!(
            capped
                .compact_codex_conversation(request.clone(), "base")
                .await,
            Err(SamplingError::RequestValidation(
                RequestValidationError::EncodedBodyTooLarge { .. }
            ))
        ));
        let client = SamplingClient::new(cfg).unwrap();
        assert!(client.supports_codex_compaction());
        let stale = client
            .clone()
            .with_compaction_check(Arc::new(|| Box::pin(async { false })));
        assert!(
            stale
                .compact_codex_conversation(request.clone(), "base")
                .await
                .is_err()
        );
        assert!(received.lock().unwrap().is_empty());
        let result = client.compact_codex_conversation(request, "base").await;
        server.abort();
        if status == StatusCode::OK {
            let result = result.unwrap();
            assert_eq!(result.summary.as_deref(), Some("  summary\n"));
            assert_eq!(result.response_id, "response-1");
            assert_eq!(result.usage.unwrap().total_tokens, 128);
            let replay = ConversationRequest::from_items(vec![result.compaction_item])
                .raw_responses_input_replacements(
                    xai_grok_sampling_types::ResponsesReplayDialect::Codex,
                );
            assert_eq!(
                replay.first().unwrap().value.get("encrypted_content"),
                Some(&json!("opaque"))
            );
        } else {
            assert!(result.is_err());
        }
        let calls = received.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (uri, headers, body) = calls.first().unwrap();
        assert_eq!(uri.path(), "/v1/responses/compact");
        assert_eq!(headers.get(ACCEPT).unwrap(), "application/json");
        assert!(!headers.contains_key("x-codex-beta-features"));
        assert_eq!(body.get("model"), Some(&json!("fixture")));
        assert_eq!(body.get("instructions"), Some(&json!("base")));
        assert_eq!(body.get("prompt_cache_key"), Some(&json!("lineage")));
        assert_eq!(body.get("input").unwrap().as_array().unwrap().len(), 1);
        assert_eq!(body.pointer("/input/0/role"), Some(&json!("user")));
        assert_eq!(body.pointer("/tools/0/name"), Some(&json!("read")));
        for key in [
            "stream",
            "store",
            "include",
            "max_output_tokens",
            "tool_choice",
            "previous_response_id",
        ] {
            assert!(body.get(key).is_none(), "{key}");
        }
    }
}

#[tokio::test]
async fn compact_context_management_downgrade_reprojects_cached_bytes_on_next_call() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let capture = received.clone();
    let beta = AnthropicBeta::ContextManagement;
    let app = Router::new().route(
        "/v1/messages",
        post(move |headers: HeaderMap, body: Bytes| {
            let capture = capture.clone();
            async move {
                let value: Value = serde_json::from_slice(&body).unwrap();
                capture.lock().unwrap().push((headers, value));
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":{"unsupported_beta":beta}})),
                )
            }
        }),
    );
    let (url, server) = serve(app).await;
    let mut cfg = client_config(&url, ApiBackend::Messages);
    let mut wire = WireCapabilities {
        thinking: true,
        anthropic_betas: vec![beta],
        ..Default::default()
    };
    wire.context_management.clear_thinking_20251015 = true;
    wire.context_management.clear_tool_uses_20250919 = true;
    wire_tests::bind_route(&mut cfg, wire);
    let client = SamplingClient::new(cfg.clone()).unwrap();
    let mut request = compiled(ApiBackend::Messages, PrefixPurpose::Compact);
    request.reasoning_effort = Some(ReasoningEffort::Medium);
    request.encoded = Some(client.encode_conversation_messages(&request).unwrap());
    let original = serde_json::to_value(&request.items).unwrap();
    assert!(client.conversation_collect(request.clone()).await.is_err());
    assert_eq!(received.lock().unwrap().len(), 1);
    assert!(
        SamplingClient::new(cfg)
            .unwrap()
            .conversation_collect(request.clone())
            .await
            .is_err()
    );
    assert_eq!(serde_json::to_value(&request.items).unwrap(), original);
    server.abort();
    let calls = received.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let (headers, body) = calls.first().unwrap();
    assert_eq!(headers.get("anthropic-beta").unwrap(), beta.as_str());
    assert_eq!(
        body.pointer("/context_management/edits"),
        Some(&json!([
            {"type":"clear_thinking_20251015"},{"type":"clear_tool_uses_20250919"}
        ]))
    );
    let (headers, reprojected) = calls.last().unwrap();
    assert!(!headers.contains_key("anthropic-beta"));
    assert!(reprojected.get("context_management").is_none());
    assert_eq!(body.get("messages"), reprojected.get("messages"));
    assert_eq!(body.get("thinking"), reprojected.get("thinking"));
}

fn as_sse(events: Vec<Event>) -> axum::response::Response {
    Sse::new(stream::iter(
        events.into_iter().map(Ok::<_, std::convert::Infallible>),
    ))
    .into_response()
}

fn reusable(p: PrefixComparison<'_>) -> bool {
    p.cached == p.candidate
        && p.cached_tools == p.tools
        && !p.vertex
        && p.remaining > std::time::Duration::from_secs(60)
}

#[tokio::test]
async fn prefix_reuse_keeps_the_accepted_responses_developer_position() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let capture = received.clone();
    let app = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            async move {
                capture.lock().unwrap().push(body);
                as_sse(sse::responses_api_events_exact("summary", "fixture"))
            }
        }),
    );
    let (url, server) = serve(app).await;
    let mut cfg = client_config(&url, ApiBackend::Responses);
    let mut wire = WireCapabilities::default();
    wire.multi_agent.supports_multi_agent_mode_tag = true;
    wire_tests::bind_route(&mut cfg, wire);
    let client = SamplingClient::new(cfg).unwrap();
    let build = |purpose| {
        let mut request = compiled(ApiBackend::Responses, purpose);
        request.tools.first_mut().unwrap().name = "task".into();
        request
    };
    client
        .conversation_collect(build(PrefixPurpose::Main))
        .await
        .unwrap();
    let mut compact = build(PrefixPurpose::Compact);
    compact.items.extend([
        ConversationItem::assistant("current"),
        ConversationItem::user("summarize"),
    ]);
    client
        .with_prefix_reuse(0, reusable)
        .conversation_collect(compact)
        .await
        .unwrap();
    server.abort();
    let calls = received.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let main = calls
        .first()
        .unwrap()
        .get("input")
        .unwrap()
        .as_array()
        .unwrap();
    let warm = calls
        .last()
        .unwrap()
        .get("input")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(main.last().unwrap().get("role"), Some(&json!("developer")));
    assert_eq!(warm.get(..main.len()), Some(main.as_slice()));
    assert!(warm.len() > main.len());
}

#[tokio::test]
async fn prefix_reuse_requires_accepted_final_bytes_lineage_and_unchanged_tools() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let capture = received.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move |body: Bytes| {
            let capture = capture.clone();
            async move {
                let value: Value = serde_json::from_slice(&body).unwrap();
                capture.lock().unwrap().push(value);
                as_sse(sse::messages_api_events("summary", "fixture", "end_turn"))
            }
        }),
    );
    let (url, server) = serve(app).await;
    let cfg = client_config(&url, ApiBackend::Messages);
    let client = SamplingClient::new(cfg.clone()).unwrap();
    let main = compiled(ApiBackend::Messages, PrefixPurpose::Main);
    let mut request = compiled(ApiBackend::Messages, PrefixPurpose::Compact);
    request.items.extend([
        ConversationItem::assistant("current"),
        ConversationItem::user("summarize"),
    ]);
    let warm = SamplingClient::new(cfg)
        .unwrap()
        .with_prefix_reuse(0, reusable);
    assert!(warm.conversation_collect(request.clone()).await.is_err());
    client.conversation_collect(main).await.unwrap();
    assert_eq!(received.lock().unwrap().len(), 1);
    let mut changed = request.clone();
    changed.tools.reverse();
    assert!(warm.conversation_collect(changed).await.is_err());
    let mut changed = request.clone();
    changed
        .items
        .splice(1..2, [ConversationItem::user("shaken")]);
    assert!(warm.conversation_collect(changed).await.is_err());
    let mut changed = request.clone();
    changed.prompt_cache_key = Some("different".into());
    assert!(warm.conversation_collect(changed).await.is_err());
    let mut changed = request.clone();
    changed.x_grok_conv_id = Some("different".into());
    assert!(warm.conversation_collect(changed).await.is_err());
    let mut changed = request.clone();
    changed.cache_ttl = Some("1h".into());
    assert!(warm.conversation_collect(changed).await.is_err());
    let mut changed = request.clone();
    changed.reasoning_effort = Some(ReasoningEffort::High);
    assert!(warm.conversation_collect(changed).await.is_err());
    let stale = warm
        .clone()
        .with_compaction_check(Arc::new(|| Box::pin(async { false })));
    assert!(stale.conversation_collect(request.clone()).await.is_err());
    let rewritten = client.with_prefix_reuse(1, reusable);
    assert!(
        rewritten
            .conversation_collect(request.clone())
            .await
            .is_err()
    );
    assert_eq!(received.lock().unwrap().len(), 1);
    let response = warm.conversation_collect(request.clone()).await.unwrap();
    assert_eq!(response.completed_text(), Some("summary"));
    let slot = warm.betas.session.prefix.clone();
    let stopped = warm.with_compaction_check(Arc::new(move || {
        let slot = slot.clone();
        Box::pin(async move {
            slot.invalidate();
            true
        })
    }));
    assert!(stopped.conversation_collect(request).await.is_err());
    assert!(!stopped.has_compaction_prefix());
    server.abort();
    let calls = received.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let first = calls.first().unwrap();
    let last = calls.last().unwrap();
    for key in ["/system", "/messages/0", "/tools"] {
        assert_eq!(first.pointer(key), last.pointer(key));
    }
}

fn summary_frames(backend: &ApiBackend, mixed: bool) -> Vec<Event> {
    let frame = |value: Value| Event::default().data(value.to_string());
    match backend {
        ApiBackend::ChatCompletions => {
            let delta = if mixed {
                json!({"role":"assistant","content":"summary","tool_calls":[
                    {"index":0,"id":"call","type":"function","function":{"name":"read","arguments":"{}"}}
                ]})
            } else {
                json!({"role":"assistant","content":"summary"})
            };
            vec![
                frame(json!({
                    "id":"reply","model":"fixture","created":1234,"object":"chat.completion.chunk",
                    "choices":[{"index":0,"delta":delta,"finish_reason":"stop"}]
                })),
                Event::default().data("[DONE]"),
            ]
        }
        ApiBackend::Responses => {
            let mut events = sse::responses_api_events_exact("summary", "fixture");
            if mixed {
                // No output item ever follows this arguments delta.
                events.insert(
                    1,
                    frame(json!({
                        "type":"response.function_call_arguments.delta","sequence_number":1,
                        "item_id":"fc_1", "output_index":1, "delta":"{}"
                    })),
                );
            }
            events
        }
        ApiBackend::Messages => {
            let mut events = sse::messages_api_events("summary", "fixture", "end_turn");
            if mixed {
                events.insert(
                    4,
                    frame(json!({"type":"content_block_start","index":1,
                        "content_block":{"type":"tool_use","id":"call","name":"read","input":{}}
                    })),
                );
                events.insert(5, frame(json!({"type":"content_block_stop","index":1})));
            }
            events
        }
        ApiBackend::GenerateContent => {
            let mut parts = vec![json!({"text":"summary"})];
            if mixed {
                parts.push(json!({"functionCall":{"name":"read","args":{}}}));
            }
            vec![frame(
                json!({"candidates":[{"content":{"role":"model","parts":parts},"finishReason":"STOP"}]}),
            )]
        }
        ApiBackend::Interactions => {
            let mut events = vec![frame(json!({"event_type":"step.start","index":0,
                "step":{"type":"model_output","content":[{"type":"text","text":"summary"}]}}))];
            events.push(frame(json!({"event_type":"step.stop","index":0})));
            if mixed {
                events.push(frame(json!({"event_type":"step.start","index":1,
                    "step":{"type":"function_call","id":"call","name":"read","arguments":{}}})));
                events.push(frame(json!({"event_type":"step.stop","index":1})));
            }
            events.push(frame(json!({"event_type":"interaction.completed",
                "interaction":{"id":"i_1","status":"completed"}})));
            events
        }
    }
}

#[tokio::test]
async fn compact_five_wires_require_complete_text_without_tool_frames() {
    for backend in [
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
        ApiBackend::Messages,
        ApiBackend::GenerateContent,
        ApiBackend::Interactions,
    ] {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let wire = backend.clone();
        let app = Router::new().fallback(move || {
            let frames = summary_frames(&wire, counter.fetch_add(1, Ordering::Relaxed) > 0);
            async move { as_sse(frames) }
        });
        let (url, server) = serve(app).await;
        let cfg = client_config(&url, backend.clone());
        let client = SamplingClient::new(cfg.clone()).unwrap();
        let mut tiny = cfg;
        tiny.max_request_bytes = std::num::NonZeroU64::new(1);
        let capped = SamplingClient::new(tiny).unwrap();
        let request = compiled(backend.clone(), PrefixPurpose::Compact);
        assert!(
            matches!(
                capped.conversation_collect(request.clone()).await,
                Err(SamplingError::RequestValidation(
                    RequestValidationError::EncodedBodyTooLarge { .. }
                ))
            ),
            "{backend:?} did not enforce the final input cap"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let clean = client
            .conversation_collect(request.clone())
            .await
            .unwrap_or_else(|e| panic!("{backend:?} rejected clean summary: {e:?}"));
        assert_eq!(clean.completed_text(), Some("summary"), "{backend:?}");
        let mixed = client.conversation_collect(request).await;
        assert!(mixed.is_err(), "{backend:?} accepted a tool-bearing reply");
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        server.abort();
    }
}

#[tokio::test]
async fn compact_rejects_unusable_text_and_keeps_refusal_terminal() {
    use xai_grok_sampling_types::StopReason;
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = count.clone();
    let app = Router::new().fallback(move || {
        let frames = match calls.fetch_add(1, Ordering::Relaxed) {
            0 => sse::messages_api_events(" \n\t ", "fixture", "end_turn"),
            1 => sse::messages_api_events("partial", "fixture", "max_tokens"),
            2 => {
                let mut frames = sse::messages_api_events("partial", "fixture", "end_turn");
                frames.truncate(4);
                frames
            }
            3 => {
                let mut frames = summary_frames(&ApiBackend::Messages, true);
                frames.truncate(6);
                frames.extend(
                    sse::messages_api_events("", "fixture", "refusal")
                        .into_iter()
                        .skip(4),
                );
                frames
            }
            _ => sse::messages_api_events("  raw note\n", "fixture", "end_turn"),
        };
        async move { as_sse(frames) }
    });
    let (url, server) = serve(app).await;
    let client = SamplingClient::new(client_config(&url, ApiBackend::Messages)).unwrap();
    let request = compiled(ApiBackend::Messages, PrefixPurpose::Compact);
    for _ in 0..3 {
        assert!(client.conversation_collect(request.clone()).await.is_err());
    }
    let refused = client.conversation_collect(request.clone()).await;
    match refused {
        Err(error) => assert!(error.is_policy_refusal()),
        Ok(reply) => assert_eq!(reply.stop_reason, Some(StopReason::ContentFilter)),
    }
    let reply = client.conversation_collect(request).await.unwrap();
    assert_eq!(reply.completed_text(), Some("  raw note\n"));
    assert_eq!(count.load(Ordering::Relaxed), 5);
    server.abort();
}

#[tokio::test]
async fn compact_never_resumes_a_generate_content_continuation() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = calls.clone();
    let app = Router::new().fallback(move || {
        counter.fetch_add(1, Ordering::Relaxed);
        async move {
            as_sse(vec![
                Event::default().data(
                    json!({"candidates":[{
                        "content":{"role":"model","parts":[{"text":"partial"}]},
                        "finishReason":"CONTINUATION","continuationToken":"next"
                    }]})
                    .to_string(),
                ),
            ])
        }
    });
    let (url, server) = serve(app).await;
    let client = SamplingClient::new(client_config(&url, ApiBackend::GenerateContent)).unwrap();
    let result = client
        .conversation_collect(compiled(
            ApiBackend::GenerateContent,
            PrefixPurpose::Compact,
        ))
        .await;
    assert!(result.is_err());
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    server.abort();
}

#[tokio::test]
async fn prefix_reuse_stop_fences_queued_requests_and_late_cache_writes() {
    use crate::{RequestId, RetryPolicy, SamplerActor};
    use tokio::sync::{Notify, mpsc};
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let on_start = started.clone();
    let unblock = release.clone();
    let calls = seen.clone();
    let app = Router::new().route(
        "/v1/messages",
        post(move || {
            let on_start = on_start.clone();
            let unblock = unblock.clone();
            let first = calls.fetch_add(1, Ordering::Relaxed) == 0;
            async move {
                if first {
                    on_start.notify_one();
                    unblock.notified().await;
                }
                as_sse(sse::messages_api_events("summary", "fixture", "end_turn"))
            }
        }),
    );
    let (url, server) = serve(app).await;
    let mut cfg = client_config(&url, ApiBackend::Messages);
    let (tx, _rx) = mpsc::unbounded_channel();
    let handle = SamplerActor::spawn(cfg.clone(), RetryPolicy::default(), tx);
    cfg.session_betas = handle.session_betas();
    let client = SamplingClient::new(cfg).unwrap();
    let main = compiled(ApiBackend::Messages, PrefixPurpose::Main);
    let mut queued = Box::pin(handle.submit_and_collect(RequestId::random(), main.clone()));
    assert!(futures_util::poll!(queued.as_mut()).is_pending());
    handle.invalidate_prefix();
    assert!(queued.await.is_err());
    assert_eq!(seen.load(Ordering::Relaxed), 0);

    let direct = client.clone();
    let request = main.clone();
    let late = tokio::spawn(async move { direct.conversation_collect(request).await });
    started.notified().await;
    handle.invalidate_prefix();
    release.notify_one();
    late.await.unwrap().unwrap();
    assert!(!client.has_compaction_prefix());
    handle
        .submit_and_collect(RequestId::random(), main)
        .await
        .unwrap();
    assert!(client.has_compaction_prefix());
    handle.invalidate_prefix();
    assert!(!client.has_compaction_prefix());
    server.abort();
}
