use super::super::support::{actor_on_row, entry_with_search_flag, manager_with_entries};
use super::*;
use crate::session::memory::v2_capture::extraction_schema;
use serde_json::{Value, json, to_value};
use xai_grok_sampling_types::{
    ChatCompletionRequest, build_generate_content_request, build_interactions_request,
    build_messages_request, lower_json_schema, rs,
};
use xai_grok_shell_base::provider::AuthMethod;

fn check_schema(schema: &Value) -> usize {
    let object = schema.as_object().unwrap();
    for key in [
        "const",
        "minLength",
        "maxLength",
        "minimum",
        "maximum",
        "minItems",
        "maxItems",
        "pattern",
        "oneOf",
        "allOf",
        "not",
    ] {
        assert!(!object.contains_key(key), "unsupported keyword {key}");
    }
    let mut unions = usize::from(schema["type"].is_array());
    if schema["type"] == "object" {
        assert_eq!(schema["additionalProperties"], false);
        let properties = schema["properties"].as_object().unwrap();
        let required = schema["required"].as_array().unwrap();
        assert_eq!(required.len(), properties.len());
        for (name, child) in properties {
            assert!(required.iter().any(|value| value == name));
            unions += check_schema(child);
        }
    }
    if let Some(items) = schema.get("items") {
        unions += check_schema(items);
    }
    if let Some(children) = schema["anyOf"].as_array() {
        unions += 1 + children.iter().map(check_schema).sum::<usize>();
    }
    unions
}

fn request(schema: Value, notes: &str) -> ConversationRequest {
    ConversationRequest {
        items: vec![
            ConversationItem::system("Plan edits from evidence."),
            ConversationItem::user("<topic_catalog>stable</topic_catalog>"),
            ConversationItem::user(notes.to_owned()),
        ],
        json_schema: Some(schema),
        ..Default::default()
    }
}

#[test]
fn memory_schemas_are_portable_on_all_five_wires() {
    let mut legacy = extraction_schema();
    legacy["properties"]["observations"]["items"]["properties"]["statement"]["maxLength"] =
        json!(1024);
    assert_eq!(lower_json_schema(&legacy), extraction_schema());
    let native = route(ApiBackend::Responses, StructuredOutput::NativeJsonSchema)
        .prepare(request(legacy.clone(), "notes"), 16_384);
    assert_eq!(native.json_schema.as_ref(), Some(&legacy));
    let guided = route(ApiBackend::Responses, StructuredOutput::PromptGuidedJson)
        .prepare(request(legacy, "notes"), 16_384);
    let ConversationItem::System(system) = &guided.items[0] else {
        panic!("missing memory contract");
    };
    assert!(system.content.contains(&extraction_schema().to_string()));
    let literal = json!({"type":"object","properties":{"maxLength":{"type":"string","pattern":"x"}},"default":{"maxLength":40}});
    let lowered = lower_json_schema(&literal);
    assert_eq!(lowered["properties"]["maxLength"], json!({"type":"string"}));
    assert_eq!(lowered["default"], literal["default"]);
    for schema in [
        extraction_schema(),
        super::super::v2_memory_dream::dream_plan_schema(),
        xai_grok_memory::batch_dream::response_schema(),
    ] {
        let expected = lower_json_schema(&schema);
        assert_eq!(expected["type"], "object");
        assert!(check_schema(&expected) <= 16);
        let mut req = request(schema, "notes");
        req.max_output_tokens = Some(16_384);
        let chat = to_value(ChatCompletionRequest::from(req.clone())).unwrap();
        let responses = to_value(rs::CreateResponse::from(&req)).unwrap();
        let messages = to_value(build_messages_request(&req)).unwrap();
        let gemini = to_value(build_generate_content_request(&req)).unwrap();
        let interactions = to_value(build_interactions_request(&req)).unwrap();
        assert_eq!(chat["response_format"]["json_schema"]["strict"], true);
        assert_eq!(responses["text"]["format"]["strict"], true);
        assert_eq!(messages["max_tokens"], 16_384);
        assert_eq!(
            gemini["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert_eq!(
            interactions["response_format"]["mime_type"],
            "application/json"
        );
        for actual in [
            &chat["response_format"]["json_schema"]["schema"],
            &responses["text"]["format"]["schema"],
            &messages["output_config"]["format"]["schema"],
            &gemini["generationConfig"]["responseJsonSchema"],
            &interactions["response_format"]["schema"],
        ] {
            assert_eq!(actual, &expected);
        }
    }
}

fn row(
    id: &str,
    backend: ApiBackend,
    output: StructuredOutput,
) -> crate::agent::config::ModelEntry {
    let mut entry = entry_with_search_flag(id, false);
    entry.info.provider.provider_id = Some("fixture".to_owned());
    entry.info.model = format!("{id}-wire");
    entry.info.base_url = "https://fixture.example/v1".to_owned();
    entry.info.api_backend = backend;
    entry.info.cache_ttl = Some("1h".into());
    entry.info.context_window = std::num::NonZeroU64::new(32_768).unwrap();
    entry.info.wire_capabilities = Some(WireCapabilities {
        structured_output: output,
        max_output_tokens: std::num::NonZeroU32::new(4096),
        supports_prompt_cache_options: true,
        ..Default::default()
    });
    entry.api_key = Some(format!("{id}-fixture"));
    entry
}

fn route(backend: ApiBackend, output: StructuredOutput) -> MemoryRoute {
    let entry = row("utility", backend, output);
    let credentials = resolve_credentials_enforced(&entry, None, false);
    let config = sampling_config_for_model(&entry, credentials, None, None, None, None);
    MemoryRoute::checked(config, None).unwrap()
}

#[test]
fn memory_small_windows_leave_room_for_capture_and_both_dream_paths() {
    use super::super::memory_capture::{build_extraction_request, extraction_budget};
    use crate::session::memory::capture_transcript::condense_turn_transcript;
    let range = xai_grok_memory::CaptureRange::try_new(1, 1).unwrap();
    for window in [8192, 16_384, 32_768] {
        let mut entry = row(
            "small",
            ApiBackend::Responses,
            StructuredOutput::NativeJsonSchema,
        );
        entry
            .info
            .wire_capabilities
            .as_mut()
            .unwrap()
            .max_output_tokens = None;
        let credentials = resolve_credentials_enforced(&entry, None, false);
        let mut config = sampling_config_for_model(&entry, credentials, None, None, None, None);
        config.context_window = window;
        config.max_completion_tokens = None;
        let route = MemoryRoute::checked(config, None).unwrap();
        let (output, budget) = extraction_budget(&route, "session", range, 1).unwrap();
        let transcript =
            condense_turn_transcript(vec![ConversationItem::user("short")], budget).unwrap();
        assert!(transcript.json.contains("short"));
        let prepared = route.prepare(
            build_extraction_request("session", range, transcript),
            output,
        );
        assert_eq!(prepared.max_output_tokens, Some(output));
        let body = serde_json::to_vec(&rs::CreateResponse::from(&prepared)).unwrap();
        assert!(body.len() <= route.input_limit(output));
        assert!(output > 0);
        assert!(extraction_budget(&route, &"x".repeat(window as usize), range, 1).is_none());
        for desired in [16_384, 32_768] {
            assert!(route.input_limit(desired) >= window as usize / 2);
            assert_eq!(route.budget(desired), window as u32 / 2);
        }
    }
}

#[test]
fn memory_jobs_reject_plan_bindings_even_with_a_static_key() {
    use xai_grok_config::RouteProfile;
    for profile in [RouteProfile::ChatGptPlan, RouteProfile::CopilotPlan] {
        let mut entry = row(
            "plan",
            ApiBackend::Responses,
            StructuredOutput::NativeJsonSchema,
        );
        entry.info.provider.profile = Some(profile);
        let credentials = resolve_credentials_enforced(&entry, None, false);
        let mut config = sampling_config_for_model(&entry, credentials, None, None, None, None);
        config.api_key = Some("static".into());
        assert!(matches!(
            MemoryRoute::checked(config, None),
            Err("memory jobs cannot use plan credentials")
        ));
    }
}

#[test]
fn memory_batch_cache_prefix_and_generation_budget_survive_repairs() {
    let messages = route(ApiBackend::Messages, StructuredOutput::NativeJsonSchema);
    let responses = route(ApiBackend::Responses, StructuredOutput::NativeJsonSchema);
    let mut prefix = None;
    for notes in ["first", "second", "repair"] {
        let batch = request(xai_grok_memory::batch_dream::response_schema(), notes);
        let body = to_value(build_messages_request(
            &messages.prepare_batch(batch.clone(), "run"),
        ))
        .unwrap();
        assert_eq!(body["max_tokens"], 4096);
        assert_eq!(body["system"][1]["cache_control"]["ttl"], "1h");
        assert!(
            body["system"][1]["text"]
                .as_str()
                .unwrap()
                .contains("<topic_catalog>")
        );
        assert!(body["messages"].to_string().contains(notes));
        let bytes = serde_json::to_vec(&body["system"]).unwrap();
        assert_eq!(&bytes, prefix.get_or_insert_with(|| bytes.clone()));
        let body = to_value(rs::CreateResponse::from(
            &responses.prepare_batch(batch, "run"),
        ))
        .unwrap();
        assert_eq!(body["prompt_cache_key"], "run");
    }
    for schema in [
        extraction_schema(),
        super::super::v2_memory_dream::dream_plan_schema(),
    ] {
        let req = messages.prepare(request(schema, "turn"), 16_384);
        assert_eq!(build_messages_request(&req).max_tokens(), 4096);
        assert_eq!(messages.input_limit(16_384), 32_768 - 4096);
    }
}

#[test]
fn memory_guided_routes_include_the_contract_once_and_select_supported_mode() {
    for (backend, mode, object) in [
        (
            ApiBackend::Responses,
            StructuredOutput::JsonObjectMode,
            true,
        ),
        (
            ApiBackend::Messages,
            StructuredOutput::JsonObjectMode,
            false,
        ),
        (
            ApiBackend::ChatCompletions,
            StructuredOutput::PromptGuidedJson,
            false,
        ),
    ] {
        let req = route(backend, mode).prepare(request(extraction_schema(), "turn"), 16_384);
        assert_eq!(req.json_object, object);
        assert!(req.json_schema.is_none());
        let ConversationItem::System(system) = &req.items[0] else {
            panic!()
        };
        assert_eq!(
            system
                .content
                .matches(&extraction_schema().to_string())
                .count(),
            1
        );
        if object {
            assert_eq!(
                to_value(rs::CreateResponse::from(&req)).unwrap()["text"]["format"]["type"],
                "json_object"
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_route_snapshots_hold_through_switch_and_catalog_replacement() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (models, _temp) = manager_with_entries();
            let mut actor = actor_on_row("first", models.clone()).await;
            let initial = row(
                "first",
                ApiBackend::Messages,
                StructuredOutput::NativeJsonSchema,
            );
            let mut binding = actor.memory_binding().await.unwrap();
            binding.config.model.clone_from(&initial.info.model);
            binding.config.base_url.clone_from(&initial.info.base_url);
            binding.config.api_backend = ApiBackend::Messages;
            binding.credentials = xai_chat_state::Credentials {
                route: Some(
                    initial
                        .info
                        .bind(&initial.info.base_url, AuthMethod::ApiKey),
                ),
                api_key: initial.api_key.clone(),
                auth_type: xai_chat_state::AuthType::ApiKey,
                ..Default::default()
            };
            let memory = &mut std::sync::Arc::get_mut(&mut actor).unwrap().memory;
            memory.routes.extract_model = Some(MemoryRouteRef::Model("utility".to_owned()));
            memory.routes.consolidation_model = Some(MemoryRouteRef::Model("unknown".to_owned()));
            models.insert_test_entry(
                "utility",
                row(
                    "one",
                    ApiBackend::Responses,
                    StructuredOutput::JsonObjectMode,
                ),
            );
            let resolver = MemoryRouteResolver::new(&actor, AuxiliaryRole::Extract);
            let first = resolver.resolve(binding.clone()).await.unwrap();
            models.insert_test_entry(
                "utility",
                row(
                    "two",
                    ApiBackend::Messages,
                    StructuredOutput::NativeJsonSchema,
                ),
            );
            binding.config.model = "switched".to_owned();
            let second = resolver.resolve(binding.clone()).await.unwrap();
            assert_eq!(first.model, "one-wire");
            assert_eq!(first.client.api_backend(), ApiBackend::Responses);
            assert_eq!(first.effort, None);
            assert_eq!(second.model, "two-wire");
            assert_ne!(first.key, second.key);
            assert!(
                MemoryRouteResolver::new(&actor, AuxiliaryRole::Consolidate)
                    .resolve(binding.clone())
                    .await
                    .is_err()
            );
            binding.credentials.route = None;
            assert!(resolver.resolve(binding).await.is_err());
        })
        .await;
}

#[tokio::test]
async fn memory_wire_capacity_rejects_the_final_body_before_any_http_send() {
    for backend in [
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
        ApiBackend::Messages,
        ApiBackend::GenerateContent,
        ApiBackend::Interactions,
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut entry = row("utility", backend, StructuredOutput::NativeJsonSchema);
        entry.info.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let credentials = resolve_credentials_enforced(&entry, None, false);
        let config = sampling_config_for_model(&entry, credentials, None, None, None, None);
        let mut route = MemoryRoute::checked(config, None).unwrap();
        route.max_bytes = 120;
        let req = route.prepare(request(extraction_schema(), "small"), 16_384);
        let client = route.client(16_384).await.unwrap();
        tokio::select! {
            result = client.conversation_collect(req) => {
                let error = result.expect_err("oversized request");
                assert!(capacity_error(&error),"{error:?}");
            }
            _ = listener.accept() => panic!("oversized request reached HTTP"),
            _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => panic!("request did not finish"),
        }
    }
}

#[test]
fn memory_provider_qualified_wire_id_is_independent_of_catalog_order() {
    let mut first = row(
        "shared",
        ApiBackend::Messages,
        StructuredOutput::NativeJsonSchema,
    );
    let mut second = first.clone();
    first.info.provider.provider_id = Some("first".into());
    second.info.provider.provider_id = Some("second".into());
    let models = indexmap::IndexMap::from([("one".to_owned(), first), ("two".to_owned(), second)]);
    let (entry, wire) = memory_model(&models, "shared-wire", Some("second"))
        .unwrap()
        .unwrap();
    assert_eq!(wire, "shared-wire");
    assert_eq!(entry.info.provider.provider_id.as_deref(), Some("second"));
    assert!(memory_model(&models, "shared-wire", None).is_err());
}

#[test]
fn memory_builtin_row_cannot_shadow_a_qualified_wire_model() {
    let mut builtin = row(
        "shared",
        ApiBackend::Messages,
        StructuredOutput::NativeJsonSchema,
    );
    let custom = builtin.clone();
    builtin.info.provider.provider_id = None;
    for key in ["shared-wire", "another-key"] {
        let models = indexmap::IndexMap::from([
            (key.to_owned(), builtin.clone()),
            ("other".to_owned(), custom.clone()),
        ]);
        let (entry, _) = memory_model(&models, "shared-wire", Some("fixture"))
            .unwrap()
            .unwrap();
        assert_eq!(entry.info.provider.provider_id.as_deref(), Some("fixture"));
        assert!(
            memory_model(&models, "shared-wire", Some("custom"))
                .unwrap()
                .is_some()
        );
        assert!(
            memory_model(&models, "shared-wire", Some("absent"))
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn memory_route_mints_cold_and_expired_exec_credentials() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (models, temp) = manager_with_entries();
            let mut actor = actor_on_row("first", models.clone()).await;
            let mut entry = row(
                "utility",
                ApiBackend::Messages,
                StructuredOutput::NativeJsonSchema,
            );
            let mut binding = actor.memory_binding().await.unwrap();
            binding.config.base_url.clone_from(&entry.info.base_url);
            binding.credentials.route =
                Some(entry.info.bind(&entry.info.base_url, AuthMethod::ApiKey));
            let helper = AuthProviderRef::new(
                "memory-exec".into(),
                xai_grok_login::AuthProviderConfig {
                    command: "echo ${GROK_AUTH_EXPIRED:-0} >> calls; printf fixture".into(),
                    cwd: Some(temp.path().display().to_string()),
                    // Inside the provider's expiry skew, so both resolves must mint.
                    token_ttl_secs: Some(1),
                    ..Default::default()
                },
            );
            entry.api_key = None;
            entry.auth_provider = Some(helper.clone());
            models.insert_test_entry("utility", entry);
            std::sync::Arc::get_mut(&mut actor)
                .unwrap()
                .memory
                .routes
                .extract_model = Some(MemoryRouteRef::Model("utility".into()));
            let resolver = MemoryRouteResolver::new(&actor, AuxiliaryRole::Extract);
            assert!(helper.cached_token().is_none());
            resolver.resolve(binding.clone()).await.unwrap();
            assert!(helper.cached_token().is_none());
            resolver.resolve(binding).await.unwrap();
            assert_eq!(
                std::fs::read_to_string(temp.path().join("calls")).unwrap(),
                "0\n1\n"
            );
        })
        .await;
}

#[tokio::test]
async fn memory_cross_provider_dispatch_waits_for_durable_closure_and_reuses_it() {
    let mut route = route(ApiBackend::Responses, StructuredOutput::JsonObjectMode);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    route.export = Some(std::sync::Arc::new(MemoryExport {
        session_id: "session".to_owned(),
        persistence: tx,
        closed: tokio::sync::OnceCell::new(),
    }));
    let first = route.client(16_384);
    tokio::pin!(first);
    let command = tokio::select! {
        _ = &mut first => panic!("dispatch preceded session closure"),
        Some(command) = rx.recv() => command,
    };
    let crate::session::persistence::PersistenceMsg::CloseMemoryExport {
        session_id,
        respond_to,
    } = command
    else {
        panic!()
    };
    assert_eq!(session_id, "session");
    respond_to.send(Ok(())).unwrap();
    assert!(first.await.is_ok());
    drop(rx);
    assert!(route.clone().client(32_768).await.is_ok());
}

#[tokio::test]
async fn memory_http_uses_only_destination_credentials_and_never_retries_forbidden() {
    use axum::http::{HeaderMap, StatusCode};
    use xai_grok_sampling_types::AuthScheme;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = axum::Router::new().fallback(
        move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
            let tx = tx.clone();
            async move {
                tx.send((headers, body)).unwrap();
                (
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({"error":{"message":"forbidden"}})),
                )
            }
        },
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for (backend, scheme, header) in [
        (
            ApiBackend::ChatCompletions,
            AuthScheme::Bearer,
            "authorization",
        ),
        (ApiBackend::Responses, AuthScheme::Bearer, "authorization"),
        (ApiBackend::Messages, AuthScheme::XApiKey, "x-api-key"),
        (
            ApiBackend::GenerateContent,
            AuthScheme::XGoogApiKey,
            "x-goog-api-key",
        ),
        (
            ApiBackend::Interactions,
            AuthScheme::XGoogApiKey,
            "x-goog-api-key",
        ),
    ] {
        let mut entry = row(
            "destination",
            backend.clone(),
            StructuredOutput::NativeJsonSchema,
        );
        entry.info.base_url.clone_from(&base);
        entry.info.auth_scheme = scheme;
        for name in ["X-GrOk-Session-Id", "X-XAI-Token-Auth", "X-XaI-Private"] {
            entry
                .info
                .extra_headers
                .insert(name.into(), "private".into());
        }
        let credentials = resolve_credentials_enforced(&entry, Some("session-fixture"), false);
        let config = sampling_config_for_model(
            &entry,
            credentials,
            None,
            Some("fixture".into()),
            None,
            None,
        );
        let route = MemoryRoute::checked(config, None).unwrap();
        for (req, desired) in [
            (
                route.prepare(request(extraction_schema(), "turn"), 16_384),
                16_384,
            ),
            (
                route.prepare(
                    request(super::super::v2_memory_dream::dream_plan_schema(), "notes"),
                    16_384,
                ),
                16_384,
            ),
            (
                route.prepare_batch(
                    request(xai_grok_memory::batch_dream::response_schema(), "notes"),
                    "run",
                ),
                32_768,
            ),
            (
                route.prepare(
                    ConversationRequest::from_items(vec![ConversationItem::user("rewrite")]),
                    4096,
                ),
                4096,
            ),
        ] {
            let client = route.client(desired).await.unwrap();
            let error = client
                .conversation_collect(req)
                .await
                .expect_err("fixture returns 403");
            assert!(!transient(&error));
            let (headers, body) = rx
                .try_recv()
                .unwrap_or_else(|_| panic!("{backend:?} failed before dispatch: {error:?}"));
            assert!(rx.try_recv().is_err());
            for name in headers.keys() {
                assert!(!name.as_str().starts_with("x-grok-"));
                assert!(!name.as_str().starts_with("x-xai-"));
            }
            for name in ["authorization", "x-api-key", "x-goog-api-key"] {
                if name == header {
                    let value = if scheme == AuthScheme::Bearer {
                        "Bearer destination-fixture"
                    } else {
                        "destination-fixture"
                    };
                    assert_eq!(headers.get(name).unwrap(), value);
                } else {
                    assert!(!headers.contains_key(name));
                }
            }
            if backend == ApiBackend::Messages {
                assert_eq!(body["max_tokens"], 4096);
            }
            if backend == ApiBackend::Interactions {
                assert!(!headers.contains_key("api-revision"));
            }
            assert!(!body.to_string().contains("maxLength"));
        }
    }
    server.abort();
}
