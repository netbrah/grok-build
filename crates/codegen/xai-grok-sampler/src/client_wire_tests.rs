use super::*;
use axum::{Router, body::Bytes, routing::post};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::net::TcpListener;
use xai_grok_sampling_types::{
    AnthropicBeta, ConversationItem, ConversationToolChoice, WireCapabilities,
    messages::{Message, MessageContent, MessageRole, ThinkingConfig, ToolChoiceParam},
    request_builder::{DraftMessageSequence, MessagesRequestBuilder},
    request_validation::validate_and_encode_messages_request,
};
use xai_grok_shell_base::provider::{AuthMethod, ModelBinding, ProviderConfig, ProviderSelection};

fn config(url: &str) -> SamplerConfig {
    let mut cfg = SamplerConfig {
        base_url: url.into(),
        api_backend: ApiBackend::Messages,
        model: "wire-test".into(),
        ..Default::default()
    };
    bind_route(
        &mut cfg,
        WireCapabilities {
            max_output_tokens: std::num::NonZeroU32::new(32),
            anthropic_betas: vec![AnthropicBeta::ClaudeCode, AnthropicBeta::Effort],
            ..Default::default()
        },
    );
    cfg
}

pub(super) fn bind_route(cfg: &mut SamplerConfig, wire_capabilities: WireCapabilities) {
    let provider = ProviderConfig::resolve(
        &ProviderSelection::default(),
        &cfg.base_url,
        None,
        AuthMethod::ApiKey,
        cfg.auth_scheme,
    );
    cfg.route = Some(Arc::new(ModelBinding {
        provider,
        wire_capabilities,
        helper_scope: None,
        model_family: None,
        compression: None,
        strict_responses_input: false,
        normalize_content_types: false,
    }));
}

fn request() -> ConversationRequest {
    ConversationRequest::from_items(vec![ConversationItem::user("hello")])
}

fn builder(max: u32) -> MessagesRequestBuilder {
    let mut sequence = DraftMessageSequence::new();
    sequence
        .push_message(Message {
            role: MessageRole::User,
            content: MessageContent::Text("hello".into()),
        })
        .unwrap();
    MessagesRequestBuilder::new()
        .model("wire-test".into())
        .message_sequence(sequence)
        .max_tokens(max)
}

type Received = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

async fn rejecting_endpoint() -> (SamplerConfig, Received, tokio::task::JoinHandle<()>) {
    let received = Received::default();
    let capture = received.clone();
    let app = Router::new().route("/messages", post(move |headers: HeaderMap, body: Bytes| {
        let capture = capture.clone();
        async move {
            let mut calls = capture.lock().unwrap();
            calls.push((headers, serde_json::from_slice(&body).unwrap()));
            let error = match calls.len() {
                1 => json!({"type":"unsupported_beta","beta":AnthropicBeta::ClaudeCode}),
                2 => json!({"type":"invalid_request_error","message":"Unsupported beta: effort-2025-11-24"}),
                _ => json!({"type":"invalid_request_error","message":"generic error"}),
            };
            (reqwest::StatusCode::BAD_REQUEST, axum::Json(json!({"error":error})))
        }
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = config(&format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (cfg, received, server)
}

#[tokio::test]
async fn request_validation_rejects_the_actual_fresh_and_cached_body_before_http() {
    let (mut cfg, received, server) = rejecting_endpoint().await;
    cfg.max_completion_tokens = Some(0);
    let client = SamplingClient::new(cfg).unwrap();
    let mut invalid = vec![builder(0), builder(33)];
    for mode in [
        ThinkingConfig::Enabled { budget_tokens: 1 },
        ThinkingConfig::Adaptive { display: None },
    ] {
        invalid.extend([
            builder(32).thinking(mode.clone()).temperature(Some(1.0)),
            builder(32)
                .thinking(mode.clone())
                .tool_choice(ToolChoiceParam::Any {
                    disable_parallel_tool_use: None,
                }),
            builder(32)
                .thinking(mode)
                .tool_choice(ToolChoiceParam::Tool {
                    name: "read".into(),
                    disable_parallel_tool_use: None,
                }),
        ]);
    }
    for bad in invalid {
        let mut inner = bad.build().unwrap();
        let result = client
            .create_message(MessagesRequestWrapper::new(inner.clone()))
            .await;
        let Err(SamplingError::RequestValidation(reason)) = result else {
            panic!("nonstream accepted invalid body")
        };
        if inner.max_tokens() == 0 {
            assert!(matches!(
                reason,
                RequestValidationError::MaxTokensOutOfRange { max_tokens: 0, .. }
            ));
        }
        let dispatch = Arc::new(AtomicBool::new(false));
        let result = client
            .create_message_stream_with_carrier(
                MessagesRequestWrapper::new(inner.clone()),
                None,
                Some(dispatch.clone()),
            )
            .await;
        assert!(matches!(result, Err(SamplingError::RequestValidation(_))));
        inner.set_stream(Some(true));
        let mut valid_wrapper = request();
        valid_wrapper.max_output_tokens = Some(8);
        valid_wrapper.encoded = Some(validate_and_encode_messages_request(&inner).unwrap());
        let result = client
            .conversation_stream_messages_frames(valid_wrapper, Some(dispatch.clone()))
            .await;
        assert!(matches!(result, Err(SamplingError::RequestValidation(_))));
        assert!(!dispatch.load(Ordering::SeqCst));
    }
    assert!(received.lock().unwrap().is_empty());
    server.abort();
}

#[test]
fn request_validation_preencode_respects_route_caps_thinking_and_explicit_choices() {
    let mut cfg = config("https://example.test");
    cfg.temperature = Some(0.25);
    cfg.top_p = Some(0.5);
    let client = SamplingClient::new(cfg).unwrap();
    let mut req = request();
    req.reasoning_effort = Some(ReasoningEffort::Medium);
    req.disable_parallel_tool_use = Some(true);
    for (max, expected) in [(None, 32), (Some(0), 1), (Some(1), 1), (Some(32), 32)] {
        req.max_output_tokens = max;
        let encoded = client.encode_conversation_messages(&req).unwrap();
        let body: Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
        assert_eq!(body["max_tokens"], expected);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["tool_choice"]["type"], "auto");
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
    }
    req.max_output_tokens = Some(33);
    assert!(matches!(
        client.encode_conversation_messages(&req),
        Err(SamplingError::RequestValidation(
            RequestValidationError::MaxTokensOutOfRange { .. }
        ))
    ));
    req.max_output_tokens = Some(32);
    req.tool_choice = Some(ConversationToolChoice::Required);
    assert!(matches!(
        client.encode_conversation_messages(&req),
        Err(SamplingError::RequestValidation(
            RequestValidationError::MutuallyExclusiveFields {
                b: "tool_choice",
                ..
            }
        ))
    ));
    req.reasoning_effort = None;
    let encoded = client.encode_conversation_messages(&req).unwrap();
    let body: Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
    assert_eq!(body["temperature"], 0.25);
    assert_eq!(body["top_p"], 0.5);
    assert_eq!(body["tool_choice"]["type"], "any");
}

#[tokio::test]
async fn beta_demotion_tracks_the_sent_header_across_clients_retries_and_http_versions() {
    let (mut cfg, received, server) = rejecting_endpoint().await;
    cfg.extra_headers
        .insert("AnThRoPiC-BeTa".into(), "untyped".into());
    #[derive(Debug)]
    struct LateHeader;
    impl crate::config::HeaderInjector for LateHeader {
        fn inject(&self, headers: &mut HeaderMap) {
            headers.append("anthropic-beta", HeaderValue::from_static("injected"));
        }
    }
    cfg.header_injector = Some(Arc::new(LateHeader));
    cfg.extra_headers.insert("x-example".into(), "keep".into());
    cfg.temperature = Some(0.5);
    let first = SamplingClient::new(cfg.clone()).unwrap();
    let mut req = request();
    req.reasoning_effort = Some(ReasoningEffort::Medium);
    let cached = first.encode_conversation_messages(&req).unwrap();
    let mut retry = req.clone();
    retry.encoded = Some(cached.clone());
    assert!(first.conversation_messages(req.clone()).await.is_err());
    cfg.force_http1 = true;
    let rebuilt = SamplingClient::new(cfg.clone()).unwrap();
    assert!(
        rebuilt
            .conversation_stream_messages(retry.clone())
            .await
            .is_err()
    );

    let stale = first.conversation_stream_messages(retry).await;
    assert!(matches!(
        stale,
        Err(SamplingError::RequestValidation(
            RequestValidationError::DemotedBetaRequired {
                beta: AnthropicBeta::Effort
            }
        ))
    ));
    assert!(rebuilt.conversation_messages(req.clone()).await.is_err());

    let sibling = SamplingClient::new(SamplerConfig {
        session_betas: Default::default(),
        ..cfg.clone()
    })
    .unwrap();
    let disabled = builder(0)
        .thinking(ThinkingConfig::Disabled)
        .tool_choice(ToolChoiceParam::Any {
            disable_parallel_tool_use: None,
        })
        .build()
        .unwrap();
    assert!(
        sibling
            .create_message(MessagesRequestWrapper::new(disabled))
            .await
            .is_err()
    );
    let different = SamplingClient::new(SamplerConfig {
        user_id: Some("other".into()),
        ..cfg.clone()
    })
    .unwrap();
    assert!(different.conversation_messages(req).await.is_err());
    assert_eq!(
        cfg.route.unwrap().wire_capabilities.anthropic_betas.len(),
        2
    );
    let calls = received.lock().unwrap();
    assert_eq!(calls.len(), 5);
    let both = "claude-code-20250219,effort-2025-11-24";
    for ((headers, _), expected) in calls.iter().zip([
        Some(both),
        Some("effort-2025-11-24"),
        None,
        Some(both),
        Some(both),
    ]) {
        assert_eq!(
            headers.get_all("anthropic-beta").iter().count(),
            usize::from(expected.is_some())
        );
        assert_eq!(
            headers.get("anthropic-beta").map(|h| h.to_str().unwrap()),
            expected
        );
        assert_eq!(headers.get("x-example").unwrap(), "keep");
        assert!(!headers.contains_key("x-grok-session-id"));
    }
    let mut bodies = calls.iter().map(|(_, body)| body);
    assert!(
        bodies
            .next()
            .unwrap()
            .pointer("/output_config/effort")
            .is_some()
    );
    assert_eq!(
        bodies.next().unwrap(),
        &serde_json::from_slice::<Value>(cached.as_bytes()).unwrap()
    );
    let projected = bodies.next().unwrap();
    assert!(projected.pointer("/output_config/effort").is_none());
    assert_eq!(projected["thinking"]["type"], "adaptive");
    let disabled = bodies.next().unwrap();
    assert_eq!(disabled["max_tokens"], 32);
    assert_eq!(disabled["temperature"], 0.5);
    assert_eq!(disabled["tool_choice"]["type"], "any");
    server.abort();
}

#[tokio::test]
async fn beta_state_survives_actor_overrides_and_config_refresh_but_isolates_new_sessions() {
    use crate::{RequestId, SamplerActor};
    let (mut cfg, received, server) = rejecting_endpoint().await;
    cfg.user_id = Some("owner".into());
    cfg.deployment_id = Some("tenant".into());
    let (events, _rx) = tokio::sync::mpsc::unbounded_channel();
    let actor = SamplerActor::spawn(cfg.clone(), Default::default(), events.clone());
    let sibling = SamplerActor::spawn(cfg.clone(), Default::default(), events);
    assert!(
        actor
            .submit_and_collect(RequestId::from("first"), request())
            .await
            .is_err()
    );
    let mut auxiliary = config(&cfg.base_url);
    let result = actor
        .submit_and_collect_with_config(RequestId::from("override"), request(), auxiliary.clone())
        .await;
    assert!(result.result.is_err());
    actor.update_config(cfg.clone());
    assert!(
        actor
            .submit_and_collect(RequestId::from("refresh"), request())
            .await
            .is_err()
    );
    cfg.session_betas = actor.session_betas();
    auxiliary.inherit_session_betas(&cfg);
    assert!(auxiliary.user_id.is_none() && auxiliary.deployment_id.is_none());
    let auxiliary = SamplingClient::new(auxiliary).unwrap();
    assert!(auxiliary.conversation_messages(request()).await.is_err());
    assert!(
        sibling
            .submit_and_collect(RequestId::from("sibling"), request())
            .await
            .is_err()
    );
    let calls = received.lock().unwrap();
    let headers: Vec<_> = calls
        .iter()
        .map(|(h, _)| h.get("anthropic-beta").map(|v| v.to_str().unwrap()))
        .collect();
    let both = Some("claude-code-20250219,effort-2025-11-24");
    assert_eq!(headers, [both, Some("effort-2025-11-24"), None, None, both]);
    server.abort();
}

#[test]
fn beta_reprojection_uses_ordinary_search_without_promoting_hidden_tools() {
    use xai_grok_sampling_types::{SearchAdmission, ToolExposure, ToolSpec};
    let mut cfg = config("https://example.test");
    let beta = AnthropicBeta::MidConversationToolChanges;
    let wire = &mut Arc::make_mut(cfg.route.as_mut().unwrap()).wire_capabilities;
    wire.anthropic_betas.push(beta);
    wire.tool_search = xai_grok_sampling_types::ToolSearchMode::Client;
    let client = SamplingClient::new(cfg).unwrap();
    let mut req = request();
    req.tool_search = xai_grok_sampling_types::ToolSearchMode::Client;
    req.tools = [
        ("read", ToolExposure::Immediate),
        ("hidden", ToolExposure::Deferred),
        ("search_tool", ToolExposure::Immediate),
    ]
    .into_iter()
    .map(|(name, exposure)| ToolSpec {
        name: name.into(),
        exposure,
        parameters: json!({"type":"object"}),
        description: None,
        namespace: None,
    })
    .collect();
    req.search_admission = Some(SearchAdmission::for_row(true, &req.tools));
    let cached = client.encode_conversation_messages(&req).unwrap();
    let attempt = client
        .betas
        .snapshot("wire-test", &client.wire.anthropic_betas);
    client.betas.observe(
        &attempt,
        reqwest::StatusCode::BAD_REQUEST,
        json!({"error":{"unsupported_beta":beta}})
            .to_string()
            .as_bytes(),
    );
    assert!(matches!(
        client.validate_messages(
            "wire-test",
            true,
            &cached,
            &client.message_betas("wire-test")
        ),
        Err(SamplingError::RequestValidation(
            RequestValidationError::DemotedBetaRequired { .. }
        ))
    ));
    let fresh = client.encode_conversation_messages(&req).unwrap();
    let body: Value = serde_json::from_slice(fresh.as_bytes()).unwrap();
    assert_eq!(body["tools"].as_array().unwrap().len(), 2);
    assert_eq!(body["tools"][0]["name"], "read");
    assert_eq!(body["tools"][1]["name"], "search_tool");
    assert!(!body.to_string().contains("defer_loading"));
    assert_eq!(req.tools.len(), 3);
}

#[test]
fn context_management_is_typed_opt_in_and_demotes_with_the_sent_beta() {
    use xai_grok_sampling_types::messages::{ContextEdit, ContextManagement};
    use xai_grok_sampling_types::{ContextManagementCapabilities, PrefixPurpose};

    let mut cfg = config("https://example.test");
    let wire = &mut Arc::make_mut(cfg.route.as_mut().unwrap()).wire_capabilities;
    let beta = AnthropicBeta::ContextManagement;
    wire.anthropic_betas.push(beta);
    wire.thinking = true;
    wire.context_management = ContextManagementCapabilities {
        clear_thinking_20251015: true,
        clear_tool_uses_20250919: true,
    };
    let client = SamplingClient::new(cfg).unwrap();
    let mut req = request();
    req.reasoning_effort = Some(ReasoningEffort::Medium);
    let cached = client.encode_conversation_messages(&req).unwrap();
    let body: Value = serde_json::from_slice(cached.as_bytes()).unwrap();
    assert_eq!(
        body.get("context_management"),
        Some(&json!({"edits":[
            {"type":"clear_thinking_20251015"}, {"type":"clear_tool_uses_20250919"}
        ]}))
    );
    let mut plain = req.clone();
    plain.reasoning_effort = None;
    let projected = client.encode_conversation_messages(&plain).unwrap();
    let plain_body: Value = serde_json::from_slice(projected.as_bytes()).unwrap();
    assert_eq!(
        plain_body.get("context_management"),
        Some(&json!({
            "edits":[{"type":"clear_tool_uses_20250919"}]
        }))
    );
    let mut utility = req.clone();
    utility.prefix_purpose = Some(PrefixPurpose::Utility);
    assert!(
        client
            .project_messages(&utility)
            .context_management()
            .is_none()
    );

    let no_beta = SamplingClient::new(config("https://example.test")).unwrap();
    assert!(
        no_beta
            .project_messages(&req)
            .context_management()
            .is_none()
    );
    assert!(matches!(
        no_beta.validate_messages(
            "wire-test",
            true,
            &cached,
            &no_beta.message_betas("wire-test")
        ),
        Err(SamplingError::RequestValidation(
            RequestValidationError::WirePolicyMismatch {
                field: "context_management"
            }
        ))
    ));
    let typed = builder(8)
        .context_management(ContextManagement {
            edits: vec![ContextEdit::ClearToolUses],
        })
        .build()
        .unwrap();
    let encoded = validate_and_encode_messages_request(&typed).unwrap();
    assert!(
        client
            .validate_messages(
                "wire-test",
                false,
                &encoded,
                &client.message_betas("wire-test")
            )
            .is_ok()
    );
    assert!(
        no_beta
            .validate_messages(
                "wire-test",
                false,
                &encoded,
                &no_beta.message_betas("wire-test")
            )
            .is_err()
    );

    let attempt = client
        .betas
        .snapshot("wire-test", &client.wire.anthropic_betas);
    client.betas.observe(
        &attempt,
        reqwest::StatusCode::BAD_REQUEST,
        json!({"error":{"unsupported_beta":beta}})
            .to_string()
            .as_bytes(),
    );
    assert!(matches!(
        client.validate_messages(
            "wire-test",
            true,
            &cached,
            &client.message_betas("wire-test")
        ),
        Err(SamplingError::RequestValidation(
            RequestValidationError::DemotedBetaRequired {
                beta: AnthropicBeta::ContextManagement
            }
        ))
    ));
    let fresh = client.encode_conversation_messages(&req).unwrap();
    let body: Value = serde_json::from_slice(fresh.as_bytes()).unwrap();
    assert!(body.get("context_management").is_none());
    assert_eq!(body.pointer("/thinking/type"), Some(&json!("adaptive")));
}

#[tokio::test]
async fn review_2a_responses_rejection_uses_final_input_after_policy_orphan_and_compact_edits() {
    use xai_grok_sampling_types::{
        HistoryProjector, ModelFamily, ToolSpec, synthesized_reasoning_item,
    };

    let app = Router::new().route(
        "/responses",
        post(|body: Bytes| async move {
            let value: Value = serde_json::from_slice(&body).unwrap();
            let input = value.get("input").unwrap().as_array().unwrap();
            let index = input
                .iter()
                .position(|item| item.get("encrypted_content").is_some_and(|v| v == "reject"))
                .unwrap();
            let status = if value.get("stream").is_some() {
                401
            } else {
                400
            };
            (
                reqwest::StatusCode::from_u16(status).unwrap(),
                axum::Json(json!({
                    "error":{"code":"invalid_encrypted_content",
                        "param":format!("input[{index}].encrypted_content")}
                })),
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = SamplingClient::new(SamplerConfig {
        base_url: format!("http://{}", listener.local_addr().unwrap()),
        api_backend: ApiBackend::Responses,
        model: "fixture-responses".into(),
        model_family: Some(ModelFamily::Codex),
        api_key: Some("fixture".into()),
        ..Default::default()
    })
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let reasoning = |opaque: &str| {
        let mut r = synthesized_reasoning_item("summary");
        r.id = Some(format!("rs_{opaque}"));
        r.encrypted_content = Some(opaque.to_owned());
        ConversationItem::Reasoning(r.into())
    };
    let mut source = ConversationRequest::from_items(vec![
        ConversationItem::system("base"),
        ConversationItem::user("first"),
        ConversationItem::tool_result("orphan", "removed"),
        reasoning("keep"),
        reasoning("reject"),
        ConversationItem::assistant("answer"),
        ConversationItem::user("second"),
    ]);
    source.tools.push(ToolSpec {
        name: "task".into(),
        description: None,
        parameters: json!({"type":"object"}),
        exposure: Default::default(),
        namespace: None,
    });
    let binding = client.replay_affinity(&source);
    HistoryProjector::stamp(&mut source.items, &binding, 0, &Default::default());
    let canonical = serde_json::to_vec(&source.items).unwrap();
    let unary = client
        .conversation_responses(source.clone(), &mut None)
        .await
        .unwrap_err();
    let stream = client
        .conversation_stream_responses(source.clone(), &mut None)
        .await
        .err()
        .unwrap();
    let compact = client
        .compact_codex_conversation_v2(source.clone(), "replacement", false)
        .await
        .unwrap_err();
    let invalid = crate::replay::rejection(
        400,
        br#"{"error":{"code":"invalid_encrypted_content","param":"input[4].encrypted_content"}}"#,
    )
    .unwrap();
    let invalid = crate::replay::with_responses_coordinate(invalid, &json!({"input":[]}));
    let mut unchanged = source.clone();
    assert!(!client.retry_replay(&mut unchanged, &invalid));
    assert_eq!(serde_json::to_vec(&unchanged.items).unwrap(), canonical);
    for error in [unary, stream, compact] {
        let mut retry = source.clone();
        assert!(client.retry_replay(&mut retry, &error), "{error:?}");
        let mut blocks = retry.items.iter().filter_map(|item| match item {
            ConversationItem::Reasoning(r) => {
                Some((r.id.as_deref(), r.encrypted_content.as_deref()))
            }
            _ => None,
        });
        assert_eq!(blocks.next(), Some((Some("rs_keep"), Some("keep"))));
        assert_eq!(blocks.next(), Some((None, None)));
        assert_eq!(serde_json::to_vec(&source.items).unwrap(), canonical);
    }
    server.abort();
}

#[tokio::test]
async fn deferred_beta_rejection_rebuilds_once_and_sticks_on_unary_and_cached_streams() {
    use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;
    use xai_grok_sampling_types::{ToolExposure, ToolSearchMode, ToolSpec};

    for streaming in [false, true] {
        let beta = AnthropicBeta::MidConversationToolChanges;
        let received = Received::default();
        let capture = received.clone();
        let app = Router::new().route("/messages", post(move |headers: HeaderMap, body: Bytes| {
            let capture = capture.clone();
            async move {
                let mut calls = capture.lock().unwrap();
                calls.push((headers, serde_json::from_slice(&body).unwrap()));
                // Reject even the retry. A diagnosis for an absent beta cannot loop.
                let error = json!({"error":{"type":"unsupported_beta","beta":beta}});
                (reqwest::StatusCode::BAD_REQUEST, axum::Json(error))
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config(&format!("http://{}", listener.local_addr().unwrap()));
        let wire = &mut Arc::make_mut(cfg.route.as_mut().unwrap()).wire_capabilities;
        wire.anthropic_betas = vec![AnthropicBeta::ClaudeCode, beta];
        wire.tool_search = ToolSearchMode::Client;
        cfg.api_key = Some("fixture".into());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut req = request();
        req.tool_search = ToolSearchMode::Client;
        req.reasoning_effort = Some(ReasoningEffort::Medium);
        let mut thinking = xai_grok_sampling_types::synthesized_reasoning_item("a prior thought");
        thinking.encrypted_content = Some("first-beta-signature".into());
        req.items.extend([
            ConversationItem::Reasoning(thinking.into()),
            ConversationItem::assistant_with_model("previous response", "wire-test"),
            ConversationItem::user("new turn"),
        ]);
        let original_binding = cfg.replay_affinity(&req);
        xai_grok_sampling_types::HistoryProjector::stamp(
            &mut req.items,
            &original_binding,
            0,
            &Default::default(),
        );
        req.tools = ["ready", "hidden"].into_iter().map(|name| ToolSpec {
            name: name.into(),
            description: Some(format!("live {name}")),
            parameters: json!({"type":"object"}),
            namespace: None,
            exposure: ToolExposure::Deferred,
        }).collect();
        req.items.extend([
            ConversationItem::Discovery { item: ToolSearchItem::search_call("search_id", "ready", None) },
            ConversationItem::Discovery { item: ToolSearchItem::client_answer("search_id",
                vec![json!({"type":"function","name":"ready"})]) },
        ]);
        let client = SamplingClient::new(cfg.clone()).unwrap();
        req.encoded = Some(client.encode_conversation_messages(&req).unwrap());
        if streaming {
            assert!(client.conversation_stream_messages(req.clone()).await.is_err());
        } else {
            assert!(client.conversation_messages(req.clone()).await.is_err());
        }
        let rebuilt = SamplingClient::new(cfg).unwrap();
        assert!(rebuilt.conversation_stream_messages(req).await.is_err());
        let calls = received.lock().unwrap();
        assert_eq!(calls.len(), 3, "one rebuild and one subsequent request");
        assert_eq!(calls[1].1["messages"], calls[2].1["messages"]);
        for (i, (headers, body)) in calls.iter().enumerate() {
            assert_eq!(headers["anthropic-version"], "2023-06-01");
            assert_eq!(body.to_string().contains("first-beta-signature"), i == 0);
            let sent = headers.get("anthropic-beta").unwrap().to_str().unwrap();
            assert!(sent.contains("claude-code-20250219"));
            assert_eq!(sent.contains("mid-conversation-tool-changes"), i == 0);
            let tools = body["tools"].as_array().unwrap();
            assert_eq!(tools.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(),
                ["search_tool", "ready"]);
            let text = body.to_string();
            assert_eq!(text.contains("tool_reference"), i == 0);
            assert_eq!(text.contains("defer_loading"), i == 0);
            assert!(!text.contains("tool_search_tool_bm25"));
            if i > 0 {
                assert!(body["messages"].to_string().contains("live ready"));
            }
        }
        server.abort();
    }
}

#[tokio::test]
async fn messages_filters_ineligible_tool_beta_from_affinity_body_and_headers() {
    use xai_grok_sampling_types::{ToolExposure, ToolSearchMode, ToolSpec};
    for anonymous in [false, true] {
        let (mut cfg, received, server) = rejecting_endpoint().await;
        let beta = AnthropicBeta::MidConversationToolChanges;
        let route = Arc::make_mut(cfg.route.as_mut().unwrap());
        route.wire_capabilities.anthropic_betas = vec![beta];
        if anonymous {
            route.provider.auth_method = AuthMethod::Anonymous;
            route.wire_capabilities.tool_search = ToolSearchMode::Client;
        }
        cfg.extra_headers
            .insert("anthropic-version".into(), "custom".into());
        let mut req = request();
        req.tool_search = ToolSearchMode::Client;
        req.tools.push(ToolSpec {
            name: "hidden".into(),
            description: None,
            parameters: json!({"type":"object"}),
            exposure: ToolExposure::Deferred,
            namespace: None,
        });
        assert!(cfg.replay_affinity(&req).replay_affecting_betas.is_empty());
        let client = SamplingClient::new(cfg).unwrap();
        assert!(
            client
                .replay_affinity(&req)
                .replay_affecting_betas
                .is_empty()
        );
        assert!(client.conversation_messages(req.clone()).await.is_err());
        assert!(client.conversation_stream_messages(req).await.is_err());
        let calls = received.lock().unwrap();
        assert_eq!(calls.len(), 2);
        for (headers, body) in calls.iter() {
            assert_eq!(headers["anthropic-version"], "custom");
            assert!(!headers.contains_key("anthropic-beta"));
            assert!(!body.to_string().contains("defer_loading"));
        }
        server.abort();
    }
}
