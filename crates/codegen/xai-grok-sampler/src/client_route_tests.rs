use super::*;
use xai_grok_sampling_types::{AnthropicBeta, ModelFamily};
use xai_grok_shell_base::env::PROD_CLI_CHAT_PROXY_BASE_URL;

fn client_at(url: &str, backend: ApiBackend) -> SamplingClient {
    SamplingClient::new(SamplerConfig {
        base_url: url.to_owned(),
        api_backend: backend,
        extra_response_includes: vec!["no_inline_citations".into()],
        supports_backend_search: true,
        ..Default::default()
    })
    .unwrap()
}

#[test]
fn session_and_late_headers_require_a_trusted_destination() {
    let proxy = PROD_CLI_CHAT_PROXY_BASE_URL;
    for url in [
        proxy,
        "https://api.openai.com/v1",
        "http://api.x.ai/v1",
        "https://example.com",
    ] {
        let session = SamplingClient::new(SamplerConfig {
            base_url: url.into(),
            uses_session_token: true,
            ..Default::default()
        });
        let trusted = url == proxy;
        assert_eq!(session.is_ok(), trusted);
        let client = session.unwrap_or_else(|_| client_at(url, ApiBackend::Responses));
        let mut req = client
            .post(format!("{url}/responses"))
            .builder
            .header("X-GroK-Session-Id", "test")
            .header("X-Xai-Token-Auth", "true")
            .header("X-OpenAI-Internal-Codex-Responses-Lite", "1")
            .header("Anthropic-Beta", "raw")
            .build()
            .unwrap();
        client.finalize_headers(&mut req).unwrap();
        assert_eq!(req.headers().contains_key("x-grok-session-id"), trusted);
        assert_eq!(req.headers().contains_key("x-xai-token-auth"), trusted);
        assert!(
            !req.headers()
                .contains_key("x-openai-internal-codex-responses-lite")
        );
        assert!(!req.headers().contains_key("anthropic-beta"));
        *req.url_mut() = "https://other.example.org/".parse().unwrap();
        assert!(client.finalize_headers(&mut req).is_err());
    }
}

#[test]
fn typed_betas_replace_all_raw_values_once() {
    let mut client = client_at("https://api.anthropic.com/v1", ApiBackend::Messages);
    client.wire.anthropic_betas = vec![AnthropicBeta::ClaudeCode, AnthropicBeta::Effort];
    let mut req = client
        .post(&client.base_url)
        .builder
        .header("Anthropic-Beta", "untrusted")
        .header("anthropic-beta", "another")
        .build()
        .unwrap();
    let attempt = client
        .betas
        .snapshot(&client.defaults.model, &client.wire.anthropic_betas);
    client
        .finalize_messages_headers(&mut req, &attempt)
        .unwrap();
    client
        .finalize_messages_headers(&mut req, &attempt)
        .unwrap();
    let values = req.headers().get_all("anthropic-beta");
    assert_eq!(values.iter().count(), 1);
    assert_eq!(
        values.iter().next().unwrap(),
        "claude-code-20250219,effort-2025-11-24"
    );
}

#[test]
fn search_include_is_scoped_to_first_party_responses_with_backend_search() {
    for url in ["https://api.x.ai/v1", "https://api.openai.com/v1"] {
        let mut client = client_at(url, ApiBackend::Responses);
        for enabled in [true, false] {
            client.wire.hosted_tools.backend_search = enabled;
            let mut body = serde_json::json!({"include":["reasoning.encrypted_content"]});
            client.apply_route_options(&mut body).unwrap();
            let includes = body.get("include").unwrap().as_array().unwrap();
            assert!(includes.iter().any(|s| s == "reasoning.encrypted_content"));
            assert_eq!(
                includes.iter().any(|s| s == "no_inline_citations"),
                enabled && url == "https://api.x.ai/v1"
            );
        }
    }
}

#[test]
fn extended_retention_only_on_managed_openai_with_cache_key() {
    for url in [
        PROD_CLI_CHAT_PROXY_BASE_URL,
        "https://api.openai.com/v1",
        "https://example.openai.azure.com",
    ] {
        let mut client = SamplingClient::new(SamplerConfig {
            base_url: url.into(),
            uses_session_token: url == PROD_CLI_CHAT_PROXY_BASE_URL,
            model_family: Some(ModelFamily::OpenAi),
            api_backend: ApiBackend::Responses,
            ..Default::default()
        })
        .unwrap();
        let managed = url == PROD_CLI_CHAT_PROXY_BASE_URL;
        client.wire.supports_prompt_cache_options = true;
        assert_eq!(
            client
                .apply_route_options(&mut serde_json::json!({}))
                .is_err(),
            managed
        );
        let mut body = serde_json::json!({
            "prompt_cache_key": "conversation",
            "prompt_cache_retention":"24h",
            "prompt_cache_options":{"retention":"24h", "scope":"test"},
            "store":false
        });
        client.apply_route_options(&mut body).unwrap();
        assert_eq!(body.get("prompt_cache_retention").is_some(), managed);
        assert_eq!(
            body.pointer("/prompt_cache_options/retention").is_some(),
            managed
        );
        assert!(body.pointer("/prompt_cache_options/scope").is_some());
    }
}

#[test]
fn memory_headers_are_private_on_every_wire_and_attempt() {
    #[derive(Debug)]
    struct Injector;
    impl crate::HeaderInjector for Injector {
        fn inject(&self, headers: &mut HeaderMap) {
            headers.insert("x-grok-session-id", HeaderValue::from_static("injected"));
            headers.insert("x-xai-test", HeaderValue::from_static("injected"));
            headers.insert("api-revision", HeaderValue::from_static("legacy"));
            headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer injected"));
        }
    }
    let base = "https://api.x.ai.example.org/v1";
    for backend in [
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
        ApiBackend::Messages,
        ApiBackend::GenerateContent,
        ApiBackend::Interactions,
    ] {
        let mut config = SamplerConfig {
            base_url: base.to_owned(),
            api_backend: backend.clone(),
            api_key: Some("destination".into()),
            user_id: Some("user".into()),
            deployment_id: Some("deployment".into()),
            client_version: Some("v1".into()),
            header_injector: Some(Arc::new(Injector)),
            ..Default::default()
        };
        for name in [
            "X-XaI-PriVate",
            "X-GroK-Req-ID",
            "Api-Revision",
            "Anthropic-Version",
            "X-XAI-Token-Auth",
        ] {
            config
                .extra_headers
                .insert(name.to_string(), "configured".into());
        }
        let client = SamplingClient::new(config).unwrap();
        let check = |headers: &HeaderMap| {
            for key in headers.keys() {
                assert!(!key.as_str().starts_with("x-grok-"));
                assert!(!key.as_str().starts_with("x-xai-"));
            }
            if backend == ApiBackend::Interactions {
                assert!(!headers.contains_key("api-revision"));
            }
            assert_eq!(
                headers.contains_key("anthropic-version"),
                backend == ApiBackend::Messages
            );
            assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Bearer destination");
        };
        check(&client.default_headers);
        for attempt in ["1", "2"] {
            let ids = GrokRequestHeaders {
                conv_id: "memory",
                req_id: "request",
                model_id: "model",
                session_id: "session",
                turn_idx: Some("1"),
                transient_retry: Some(attempt),
                agent_id: "agent",
                deployment_id: Some("deployment"),
                user_id: Some("user"),
            };
            let mut req = ids
                .apply(&client, client.post(base).builder)
                .build()
                .unwrap();
            check(req.headers());
            for name in ["x-grok-late", "x-xai-auth", "api-revision"] {
                req.headers_mut()
                    .append(name, HeaderValue::from_static("late"));
            }
            client.finalize_headers(&mut req).unwrap();
            check(req.headers());
        }
    }
}

#[test]
fn auxiliary_responses_get_a_cache_key_without_attribution_headers() {
    let client = SamplingClient::new(SamplerConfig {
        base_url: PROD_CLI_CHAT_PROXY_BASE_URL.into(),
        model: "gpt-6.1-terra".into(),
        model_family: Some(ModelFamily::Codex),
        api_backend: ApiBackend::Responses,
        ..Default::default()
    })
    .unwrap();
    let mut keys = std::collections::HashSet::new();
    for _ in 0..2 {
        let mut request = CreateResponseWrapper::new(rs::CreateResponse::default());
        client.apply_response_defaults(&mut request).unwrap();
        let mut body = serde_json::to_value(&request.inner).unwrap();
        client.apply_route_options(&mut body).unwrap();
        let key = uuid::Uuid::parse_str(body["prompt_cache_key"].as_str().unwrap()).unwrap();
        assert!(keys.insert(key));
        client.apply_response_defaults(&mut request).unwrap();
        assert_eq!(request.inner.prompt_cache_key.unwrap(), key.to_string());
    }
    let mut request = CreateResponseWrapper::new(rs::CreateResponse::default());
    request.x_grok_conv_id = Some(" ".into());
    request.x_grok_session_id = Some("existing-session".into());
    client.apply_response_defaults(&mut request).unwrap();
    assert_eq!(
        request.inner.prompt_cache_key.as_deref(),
        Some("existing-session")
    );
}

#[test]
fn effective_header_credential_isolates_replay_and_beta_demotion() {
    let mut config = SamplerConfig {
        base_url: "https://api.anthropic.com/v1".into(),
        api_backend: ApiBackend::Messages,
        auth_scheme: AuthScheme::XApiKey,
        ..Default::default()
    };
    let declared = [AnthropicBeta::Effort];
    let mut scopes = std::collections::HashSet::new();
    for key in ["first", "second"] {
        config.extra_headers.insert("X-Api-Key".into(), key.into());
        let client = SamplingClient::new(config.clone()).unwrap();
        assert_eq!(client.default_headers["x-api-key"], key);
        let scope = client.betas.account_scope();
        assert!(!scope.is_empty());
        assert_eq!(
            scope,
            config.replay_affinity(&Default::default()).account_scope
        );
        assert!(scopes.insert(scope));
        let attempt = client.betas.snapshot("model", &declared);
        assert_eq!(attempt.sent, declared);
        let rejection = serde_json::json!({"error":{"unsupported_beta": declared[0]}}).to_string();
        client.betas.observe(
            &attempt,
            reqwest::StatusCode::BAD_REQUEST,
            rejection.as_bytes(),
        );
        assert!(client.betas.snapshot("model", &declared).sent.is_empty());
    }
    config
        .extra_headers
        .insert("authorization".into(), "Bearer conflict".into());
    assert!(SamplingClient::new(config).is_err());
}
