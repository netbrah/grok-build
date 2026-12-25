use super::*;
use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use std::sync::{Arc, Mutex};
#[test]
fn get_env_keys_parses_strings_and_rejects_non_strings() {
    use crate::agent::config::EnvKeys;
    let parse = |v: serde_json::Value| {
        let obj = serde_json::json!({ "env_key": v });
        get_env_keys(obj.as_object().unwrap(), "env_key")
    };
    assert_eq!(parse(serde_json::json!("A")), Some(EnvKeys::single("A")));
    assert_eq!(
        parse(serde_json::json!(["A", "B"])),
        Some(EnvKeys::new(["A", "B"]))
    );
    assert_eq!(parse(serde_json::json!(["A", 123])), None);
    assert_eq!(parse(serde_json::json!([])), None);
}
#[derive(Debug, Default, Clone)]
struct SeenHeaders {
    authorization: Option<String>,
    token_auth: Option<String>,
    user_id: Option<String>,
    email: Option<String>,
    alpha_test_key: Option<String>,
    client_version: Option<String>,
}
#[derive(Clone)]
struct BundleServerState {
    body: serde_json::Value,
    status_code: StatusCode,
    seen_headers: Arc<Mutex<Vec<SeenHeaders>>>,
}
async fn start_bundle_server(
    status_code: StatusCode,
    body: serde_json::Value,
) -> (
    String,
    Arc<Mutex<Vec<SeenHeaders>>>,
    tokio::task::JoinHandle<()>,
) {
    let seen_headers = Arc::new(Mutex::new(Vec::new()));
    let state = BundleServerState {
        body,
        status_code,
        seen_headers: seen_headers.clone(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = Router::new()
        .route(
            "/v1/subagents/bundle",
            get(
                |State(state): State<BundleServerState>, headers: HeaderMap| async move {
                    state.seen_headers.lock().unwrap().push(SeenHeaders {
                        authorization: headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                        token_auth: headers
                            .get("x-xai-token-auth")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                        user_id: headers
                            .get("x-userid")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                        email: headers
                            .get("x-email")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                        alpha_test_key: {
                            let _ = &headers;
                            None
                        },
                        client_version: headers
                            .get("x-grok-client-version")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                    });
                    (state.status_code, axum::Json(state.body))
                },
            ),
        )
        .route(
            "/forward/{tail}",
            get(
                |Path(_tail): Path<String>,
                 State(state): State<BundleServerState>,
                 headers: HeaderMap| async move {
                    state.seen_headers.lock().unwrap().push(SeenHeaders {
                        authorization: headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                        token_auth: headers
                            .get("x-xai-token-auth")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                        user_id: headers
                            .get("x-userid")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                        email: headers
                            .get("x-email")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                        alpha_test_key: {
                            let _ = &headers;
                            None
                        },
                        client_version: headers
                            .get("x-grok-client-version")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                    });
                    (state.status_code, axum::Json(state.body))
                },
            ),
        )
        .with_state(state);
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("{base}/v1"), seen_headers, handle)
}
fn test_auth() -> GrokAuth {
    GrokAuth {
        key: "token".to_string(),
        user_id: "user-1".to_string(),
        email: Some("test@example.com".to_string()),
        coding_data_retention_opt_out: false,
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..GrokAuth::default()
    }
}
fn test_auth_manager() -> Arc<xai_grok_login::AuthManager> {
    let dir = tempfile::tempdir().unwrap();
    let mgr =
        xai_grok_login::AuthManager::new(dir.path(), xai_grok_login::GrokComConfig::default());
    mgr.hot_swap(test_auth());
    std::mem::forget(dir);
    Arc::new(mgr)
}
#[tokio::test(flavor = "current_thread")]
async fn fetch_subagent_bundle_success() {
    let body = serde_json::json!({
        "version": "bundle-v1",
        "personas": {"researcher": "persona"},
        "roles": {"reviewer": "role"},
        "agents": {"default": "agent"}
    });
    let (proxy_base_url, seen_headers, server) =
        start_bundle_server(axum::http::StatusCode::OK, body).await;
    let am = test_auth_manager();
    let bundle = fetch_subagent_bundle(&proxy_base_url, Some(&am), None, None)
        .await
        .unwrap();
    assert_eq!(bundle.version, "bundle-v1");
    assert_eq!(
        bundle.personas.get("researcher"),
        Some(&"persona".to_string())
    );
    assert_eq!(bundle.roles.get("reviewer"), Some(&"role".to_string()));
    assert_eq!(bundle.agents.get("default"), Some(&"agent".to_string()));
    let headers = seen_headers.lock().unwrap();
    let headers = headers.last().unwrap();
    // Local HTTP destinations must never receive a session credential.
    assert_eq!(headers.authorization, None);
    assert_eq!(headers.token_auth, None);
    assert_eq!(headers.user_id.as_deref(), Some("user-1"));
    assert_eq!(headers.email.as_deref(), Some("test@example.com"));
    assert_eq!(headers.alpha_test_key, None);
    assert!(headers.client_version.is_some());
    server.abort();
}
#[tokio::test(flavor = "current_thread")]
async fn fetch_subagent_bundle_uses_deployment_key_without_user_headers() {
    let body = serde_json::json!({
        "version": "bundle-v1",
        "personas": {},
        "roles": {},
        "agents": {}
    });
    let (proxy_base_url, seen_headers, server) =
        start_bundle_server(axum::http::StatusCode::OK, body).await;
    let am = test_auth_manager();
    let deployment = "deploy-key";
    let bundle = fetch_subagent_bundle(&proxy_base_url, Some(&am), Some(deployment), None)
        .await
        .unwrap();
    assert_eq!(bundle.version, "bundle-v1");
    let headers = seen_headers.lock().unwrap();
    let headers = headers.last().unwrap();
    assert_eq!(headers.authorization, None);
    assert_eq!(headers.token_auth, None);
    assert_eq!(headers.user_id, None);
    assert_eq!(headers.email, None);
    // Check precedence independently of sending credentials to a mock.
    use xai_grok_auth::AuthCredentialProvider;
    let provider = xai_grok_login::credential_provider::ShellAuthCredentialProvider::new(
        am,
        Some(deployment.into()),
        None,
    );
    assert_eq!(provider.snapshot().token.as_deref(), Some(deployment));
    assert!(!provider.permits_destination(&proxy_base_url));
    server.abort();
}
#[tokio::test(flavor = "current_thread")]
async fn fetch_subagent_bundle_http_failure() {
    let (proxy_base_url, _seen_headers, server) = start_bundle_server(
        axum::http::StatusCode::UNAUTHORIZED,
        serde_json::json!({"error": "unauthorized"}),
    )
    .await;
    let am = test_auth_manager();
    let error = fetch_subagent_bundle(&proxy_base_url, Some(&am), None, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        BackendError::RequestFailed { status: 401, .. }
    ));
    server.abort();
}
#[tokio::test(flavor = "current_thread")]
async fn fetch_subagent_bundle_parse_failure() {
    let (proxy_base_url, _seen_headers, server) = start_bundle_server(
        axum::http::StatusCode::OK,
        serde_json::json!({"version": 42}),
    )
    .await;
    let am = test_auth_manager();
    let error = fetch_subagent_bundle(&proxy_base_url, Some(&am), None, None)
        .await
        .unwrap_err();
    assert!(matches!(error, BackendError::Serialization(_)));
    server.abort();
}
#[test]
fn parse_openai_format_uses_id_field() {
    let value = serde_json::json!({
        "id": "grok-3",
        "object": "model",
        "owned_by": "xai",
        "context_window": 131072
    });
    let result =
        parse_remote_model_value(&value, "https://api.x.ai/v1", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.model, "grok-3");
    assert_eq!(result.base_url, "https://api.x.ai/v1");
    assert_eq!(result.name.as_deref(), Some("grok-3"));
}
#[test]
fn parse_model_field_takes_priority_over_id() {
    let value = serde_json::json!({
        "id": "display-key",
        "model": "actual-model-id",
        "name": "Display Name",
        "context_window": 131072
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.model, "actual-model-id");
    assert_eq!(result.name.as_deref(), Some("Display Name"));
}
#[test]
fn parse_reads_rate_limit_retry_threshold() {
    let value = serde_json::json!({
        "model": "grok-4.5",
        "context_window": 1_000_000,
        "rateLimitRetryThreshold": 6
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.rate_limit_retry_threshold, Some(6));
    let value = serde_json::json!({
        "model": "grok-4.5",
        "context_window": 1_000_000,
        "rate_limit_retry_threshold": 7
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.rate_limit_retry_threshold, Some(7));
}
#[test]
fn parse_reads_notice_from_top_level_or_meta() {
    use xai_grok_sampling_types::{ModelNotice, ModelNoticeSeverity};
    let deprecated = ModelNotice {
        severity: ModelNoticeSeverity::Warning,
        text: "Deprecated Oct 15".to_owned(),
        label: Some("deprecated".to_owned()),
    };
    let top_level = serde_json::json!({
        "id": "old-model",
        "notice": {"severity": "warning", "text": "Deprecated Oct 15", "label": "deprecated"},
        "_meta": {"notice": {"severity": "critical", "text": "ignored"}}
    });
    let in_meta = serde_json::json!({
        "id": "old-model",
        "_meta": {"notice": {"severity": "warning", "text": "Deprecated Oct 15", "label": "deprecated"}}
    });
    let from_top_level = parse_remote_model_value(
        &top_level,
        "https://default.url",
        &indexmap::IndexMap::new(),
    )
    .expect("entry with an id parses");
    let from_meta =
        parse_remote_model_value(&in_meta, "https://default.url", &indexmap::IndexMap::new())
            .expect("entry with an id parses");
    assert_eq!(Some(deprecated.clone()), from_top_level.notice);
    assert_eq!(Some(deprecated), from_meta.notice);
}
#[test]
fn parse_keeps_the_model_when_its_notice_is_malformed() {
    let value = serde_json::json!({"id": "old-model", "notice": {"severity": "warning"}});
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .expect("entry with an id parses");
    assert_eq!("old-model", result.model);
    assert_eq!(None, result.notice);
}
#[test]
fn parse_reads_model_family() {
    let value = serde_json::json!({
        "model": "grok-4.5",
        "context_window": 1_000_000,
        "model_family": "xai"
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(
        result
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("xai")
    );
    let value = serde_json::json!({
        "model": "acme-1",
        "contextWindow": 400_000,
        "modelFamily": "acme"
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(
        result.model_family,
        Some(xai_grok_sampling_types::ModelFamily::Other)
    );
    let value = serde_json::json!({"model": "x", "context_window": 256_000});
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert!(result.model_family.is_none());
}
#[test]
fn parse_reads_reasoning_effort_fields() {
    use xai_grok_sampling_types::ReasoningEffort;
    let value = serde_json::json!({
        "model": "grok-4.5",
        "context_window": 1_000_000,
        "supports_reasoning_effort": true,
        "reasoning_effort": "high"
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert!(result.supports_reasoning_effort);
    assert_eq!(result.reasoning_effort, Some(ReasoningEffort::High));
    let value = serde_json::json!({
        "model": "grok-4.5",
        "contextWindow": 1_000_000,
        "supportsReasoningEffort": true,
        "reasoningEffort": "xhigh"
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert!(result.supports_reasoning_effort);
    assert_eq!(result.reasoning_effort, Some(ReasoningEffort::Xhigh));
    let value = serde_json::json!({"model": "x", "context_window": 256_000});
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert!(!result.supports_reasoning_effort);
    assert!(result.reasoning_effort.is_none());
}
#[test]
fn parse_reads_reasoning_efforts_list() {
    use xai_grok_sampling_types::ReasoningEffort;
    let value = serde_json::json!({
        "model": "grok-4.5",
        "context_window": 1_000_000,
        "reasoning_efforts": [
            { "id": "deep", "value": "xhigh", "label": "Deep" },
            { "value": "quantum" },
            "low",
        ]
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    let [deep, low] = result.reasoning_efforts.as_slice() else {
        panic!(
            "expected two reasoning efforts: {:?}",
            result.reasoning_efforts
        );
    };
    assert_eq!(deep.id, "deep");
    assert_eq!(deep.value, ReasoningEffort::Xhigh);
    assert_eq!(low.value, ReasoningEffort::Low);
    for value in [
        serde_json::json!({
            "model": "m", "context_window": 256_000,
            "reasoningEfforts": [{ "value": "high" }]
        }),
        serde_json::json!({
            "model": "m", "context_window": 256_000,
            "_meta": { "reasoningEfforts": [{ "value": "high" }] }
        }),
    ] {
        let result =
            parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
                .unwrap();
        let [effort] = result.reasoning_efforts.as_slice() else {
            panic!(
                "expected one reasoning effort: {:?}",
                result.reasoning_efforts
            );
        };
        assert_eq!(effort.value, ReasoningEffort::High);
    }
    let value = serde_json::json!({"model": "x", "context_window": 256_000});
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert!(result.reasoning_efforts.is_empty());
}
/// A public `/v1/models` row carries the menu under `capabilities`; labels come from the shared `effort_label` table.
#[test]
fn parse_reads_reasoning_efforts_from_capabilities() {
    use xai_grok_sampling_types::{ReasoningEffort, ReasoningEffortOption};
    let option =
        |id: &str, value: ReasoningEffort, label: &str, default: bool| ReasoningEffortOption {
            id: id.to_string(),
            value,
            label: label.to_string(),
            description: None,
            default,
        };
    let value = serde_json::json!({
        "id": "grok-4.6",
        "object": "model",
        "owned_by": "xai",
        "capabilities": {
            "reasoning_effort": ["low", "medium", "high", "xhigh"],
            "default_reasoning_effort": "high"
        }
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(
        result.reasoning_efforts,
        vec![
            option("low", ReasoningEffort::Low, "Low", false),
            option("medium", ReasoningEffort::Medium, "Medium", false),
            option("high", ReasoningEffort::High, "High", true),
            option("xhigh", ReasoningEffort::Xhigh, "X-High", false),
        ]
    );
    assert!(!result.reasoning_effort_server_default);
    let value = serde_json::json!({
        "id": "grok-4.6",
        "reasoning_efforts": ["low"],
        "capabilities": { "reasoning_effort": ["high"], "default_reasoning_effort": "high" }
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(
        result.reasoning_efforts,
        vec![option("low", ReasoningEffort::Low, "Low", false)]
    );
    let value = serde_json::json!({
        "id": "grok-4.6",
        "reasoning_efforts": [{ "value": "quantum" }],
        "capabilities": { "reasoning_effort": ["high"], "default_reasoning_effort": "high" }
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(
        result.reasoning_efforts,
        vec![option("high", ReasoningEffort::High, "High", true)]
    );
    let value = serde_json::json!({
        "id": "grok-4.6",
        "capabilities": { "reasoning_effort": ["low", "quantum", "high"] }
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(
        result.reasoning_efforts,
        vec![
            option("low", ReasoningEffort::Low, "Low", false),
            option("high", ReasoningEffort::High, "High", false),
        ]
    );
    assert!(result.reasoning_effort_server_default);
    let value = serde_json::json!({
        "id": "grok-4.6",
        "capabilities": { "reasoning_effort": ["low", "high"], "default_reasoning_effort": "medium" }
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert!(result.reasoning_efforts.iter().all(|o| !o.default));
    assert!(result.reasoning_effort_server_default);
}
#[test]
fn parse_reads_meta_fallback_fields() {
    let value = serde_json::json!({
        "_meta": {
            "model": "meta-model-id",
            "contextWindow": 131072,
            "agentType": "concise"
        }
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.model, "meta-model-id");
    assert_eq!(
        result.context_window,
        std::num::NonZeroU64::new(131072).unwrap()
    );
    assert_eq!(result.agent_type, "concise");
}
#[test]
fn parse_remote_model_value_context_window_is_default_and_context_windows_are_choices() {
    let camel = serde_json::json!({ "contextWindows": [500_000, 256_000] });
    let snake = serde_json::json!({ "context_windows": [500_000, 256_000] });
    let meta = serde_json::json!({ "_meta": { "contextWindows": [500_000, 256_000] } });
    for listed in [camel, snake, meta] {
        let mut value = serde_json::json!({ "model": "grok-4.7", "context_window": 256_000 });
        value
            .as_object_mut()
            .unwrap()
            .extend(listed.as_object().unwrap().clone());
        let result =
            parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
                .expect("model parses");
        assert_eq!(result.context_window.get(), 256_000, "{listed}");
        let windows: Vec<u64> = result.context_windows.iter().map(|w| w.get()).collect();
        assert_eq!(windows, [500_000, 256_000], "{listed}");
    }
}
#[test]
fn parse_remote_model_value_bad_context_windows_fall_back_to_context_window() {
    for bad in [
        serde_json::json!([256_000, "big"]),
        serde_json::json!([0]),
        serde_json::json!(500_000),
    ] {
        let value = serde_json::json!({
            "model": "grok-4",
            "context_window": 300_000,
            "context_windows": bad.clone(),
        });
        let result =
            parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
                .expect("model parses");
        assert_eq!(result.context_window.get(), 300_000, "{bad}");
        assert!(result.context_windows.is_empty(), "{bad}");
    }
    let value = serde_json::json!({ "model": "grok-4", "context_window": 0 });
    assert!(
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .is_none()
    );
}
#[test]
fn parse_remote_model_value_no_laziness_detector_block_yields_default() {
    let value = serde_json::json!({
        "model": "grok-4",
        "context_window": 256_000,
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(
        result.laziness_detector,
        crate::agent::config::LazinessDetectorPerModelConfig::default()
    );
}
// ANTHROPIC-WIRE-2 cut 6: the proxy's v1 /models rows carry the real windows
// as max_input_tokens / max_output_tokens. The fixture rows are verbatim
// extracts of the pinned proxy list (grok/plans/pins/v1-models-20260912.json,
// sha256 f3284e07b7c905f64d0aafd60269b4aeec09c5da46e68904cd2373f56e8e7bed).
const V1_PIN_EXTRACT: &str = include_str!("../../tests/fixtures/v1-models-20260912-extract.json");

fn v1_extract_row(id: &str) -> serde_json::Value {
    let doc: serde_json::Value = serde_json::from_str(V1_PIN_EXTRACT).unwrap();
    doc["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("fixture row missing: {id}"))
}

#[test]
fn parse_v1_pin_rows_ingest_proxy_window_fields() {
    // id -> (proxy max_input_tokens, proxy max_output_tokens)
    let expected: &[(&str, u64, Option<u32>)] = &[
        ("claude-opus-4-6", 1_000_000, Some(128_000)),
        ("gpt-5.6-sol", 922_000, Some(128_000)),
        ("gemini-3.5-flash", 1_048_576, Some(65_535)),
        ("qwen3.8-27b", 262_144, Some(128_000)),
        ("grok-4.6", 500_000, Some(500_000)),
    ];
    for (id, context_window, max_completion) in expected {
        let result = parse_remote_model_value(
            &v1_extract_row(id),
            "https://default.url",
            &indexmap::IndexMap::new(),
        )
        .unwrap();
        assert_eq!(
            result.context_window.get(),
            *context_window,
            "{id}: the proxy-reported max_input_tokens must land on the catalog row, \
             not the uniform {DEFAULT_CONTEXT_WINDOW} default"
        );
        assert_eq!(
            result.max_completion_tokens, *max_completion,
            "{id}: the proxy-reported max_output_tokens must land on the catalog row"
        );
    }
}

#[test]
fn parse_v1_row_missing_output_tokens_keeps_none_budget() {
    // Shape of the pin's embedding rows: max_input_tokens present,
    // max_output_tokens absent.
    let value = serde_json::json!({
        "id": "text-embedding-ada-002",
        "object": "model",
        "created": 1677610602,
        "owned_by": "openai",
        "max_input_tokens": 8191
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.context_window.get(), 8191);
    assert_eq!(result.max_completion_tokens, None);
}

#[test]
fn parse_v1_zero_or_absent_input_tokens_keep_default_window() {
    // 0 is a guard, not a window: the row survives and keeps the default.
    let value = serde_json::json!({
        "id": "m-zero",
        "object": "model",
        "max_input_tokens": 0,
        "max_output_tokens": 0
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.context_window.get(), DEFAULT_CONTEXT_WINDOW);
    // max_output_tokens has no >0 guard in the v2-style chain either: an
    // explicit 0 maps to Some(0) exactly like an explicit
    // maxCompletionTokens: 0 does today.
    assert_eq!(result.max_completion_tokens, Some(0));
    let value = serde_json::json!({
        "id": "m-absent",
        "object": "model"
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.context_window.get(), DEFAULT_CONTEXT_WINDOW);
    assert_eq!(result.max_completion_tokens, None);
}

#[test]
fn parse_explicit_context_fields_beat_v1_window_fields() {
    // Intra-catalog precedence: an explicit contextWindow /
    // maxCompletionTokens (v2-style or meta) still wins over the v1 fields.
    let value = serde_json::json!({
        "id": "m",
        "object": "model",
        "contextWindow": 131_072,
        "maxCompletionTokens": 8_192,
        "max_input_tokens": 500_000,
        "max_output_tokens": 64_000
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.context_window.get(), 131_072);
    assert_eq!(result.max_completion_tokens, Some(8_192));
}
#[test]
fn parse_remote_model_value_parses_camelcase_key() {
    let value = serde_json::json!({
        "model": "grok-4",
        "context_window": 256_000,
        "lazinessDetector": {
            "enabled": true,
            "max_nudges_per_session": 2,
            "idle_threshold_ms": 12_000,
            "min_confidence": 0.75,
        },
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    let expected = crate::agent::config::LazinessDetectorPerModelConfig {
        enabled: true,
        max_nudges_per_session: 2,
        idle_threshold_ms: Some(12_000),
        min_confidence: Some(0.75),
        include_reasoning: None,
    };
    assert_eq!(result.laziness_detector, expected);
}
#[test]
fn parse_remote_model_value_parses_snake_case_laziness_detector() {
    let value = serde_json::json!({
        "model": "grok-4",
        "context_window": 256_000,
        "laziness_detector": {
            "enabled": true,
            "max_nudges_per_session": 3,
            "idle_threshold_ms": 8_000,
            "min_confidence": 0.6,
        },
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    let expected = crate::agent::config::LazinessDetectorPerModelConfig {
        enabled: true,
        max_nudges_per_session: 3,
        idle_threshold_ms: Some(8_000),
        min_confidence: Some(0.6),
        include_reasoning: None,
    };
    assert_eq!(result.laziness_detector, expected);
}
#[test]
fn parse_remote_model_value_parses_meta_laziness_detector() {
    let value = serde_json::json!({
        "model": "grok-4",
        "context_window": 256_000,
        "_meta": {
            "lazinessDetector": {
                "enabled": true,
                "max_nudges_per_session": 1,
                "idle_threshold_ms": 15_000,
                "min_confidence": 0.9,
            },
        },
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    let expected = crate::agent::config::LazinessDetectorPerModelConfig {
        enabled: true,
        max_nudges_per_session: 1,
        idle_threshold_ms: Some(15_000),
        min_confidence: Some(0.9),
        include_reasoning: None,
    };
    assert_eq!(result.laziness_detector, expected);
}
#[test]
fn parse_remote_model_value_partial_block_uses_field_defaults() {
    let value = serde_json::json!({
        "model": "grok-4",
        "context_window": 256_000,
        "lazinessDetector": {
            "enabled": true,
        },
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    let expected = crate::agent::config::LazinessDetectorPerModelConfig {
        enabled: true,
        max_nudges_per_session: 0,
        idle_threshold_ms: None,
        min_confidence: None,
        include_reasoning: None,
    };
    assert_eq!(result.laziness_detector, expected);
}
#[test]
fn parse_remote_model_value_malformed_block_falls_back_to_default() {
    let value = serde_json::json!({
        "model": "grok-4",
        "context_window": 256_000,
        "lazinessDetector": {
            "enabled": true,
            "max_nudges_per_session": "abc",
        },
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(
        result.laziness_detector,
        crate::agent::config::LazinessDetectorPerModelConfig::default()
    );
}
#[test]
fn parse_remote_model_value_non_object_value_falls_back_to_default() {
    let value = serde_json::json!({
        "model": "grok-4",
        "context_window": 256_000,
        "lazinessDetector": "not-an-object",
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(
        result.laziness_detector,
        crate::agent::config::LazinessDetectorPerModelConfig::default()
    );
}
#[test]
fn parse_remote_model_value_top_level_camelcase_wins_over_snake_case() {
    let value = serde_json::json!({
        "model": "grok-4",
        "context_window": 256_000,
        "lazinessDetector": {
            "enabled": true,
            "max_nudges_per_session": 7,
        },
        "laziness_detector": {
            "enabled": false,
            "max_nudges_per_session": 99,
        },
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    let expected = crate::agent::config::LazinessDetectorPerModelConfig {
        enabled: true,
        max_nudges_per_session: 7,
        idle_threshold_ms: None,
        min_confidence: None,
        include_reasoning: None,
    };
    assert_eq!(result.laziness_detector, expected);
}
/// `include_reasoning: false` parses under the camelCase `lazinessDetector` wrapper with a snake_case inner key.
/// That naming matches the sibling fields `min_confidence` and `idle_threshold_ms`.
#[test]
fn parse_remote_model_value_parses_include_reasoning_under_camelcase_wrapper() {
    let value = serde_json::json!({
        "model": "grok-4",
        "context_window": 256_000,
        "lazinessDetector": {
            "enabled": true,
            "include_reasoning": false,
        },
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.laziness_detector.include_reasoning, Some(false));
}
#[test]
fn parse_remote_model_value_parses_include_reasoning_under_snake_case_wrapper() {
    let value = serde_json::json!({
        "model": "grok-4",
        "context_window": 256_000,
        "laziness_detector": {
            "enabled": true,
            "include_reasoning": true,
        },
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.laziness_detector.include_reasoning, Some(true));
}
#[test]
fn parse_remote_model_value_omitted_include_reasoning_defaults_to_none() {
    let value = serde_json::json!({
        "model": "grok-4",
        "context_window": 256_000,
        "lazinessDetector": {
            "enabled": true,
            "max_nudges_per_session": 2,
        },
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(
        result.laziness_detector.include_reasoning, None,
        "absent include_reasoning defers to harness default via None",
    );
}
#[test]
fn parse_remote_model_value_top_level_wins_over_meta() {
    let value = serde_json::json!({
        "model": "grok-4",
        "context_window": 256_000,
        "lazinessDetector": {
            "enabled": true,
            "max_nudges_per_session": 5,
        },
        "_meta": {
            "lazinessDetector": {
                "enabled": false,
                "max_nudges_per_session": 99,
            },
        },
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    let expected = crate::agent::config::LazinessDetectorPerModelConfig {
        enabled: true,
        max_nudges_per_session: 5,
        idle_threshold_ms: None,
        min_confidence: None,
        include_reasoning: None,
    };
    assert_eq!(result.laziness_detector, expected);
}
#[test]
fn parse_reads_show_model_fingerprint_field() {
    let value = serde_json::json!({
        "model": "grok-build",
        "context_window": 256_000,
        "show_model_fingerprint": true
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert!(result.show_model_fingerprint);
    let value = serde_json::json!({
        "model": "grok-build",
        "contextWindow": 256_000,
        "showModelFingerprint": true
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert!(result.show_model_fingerprint);
    let value = serde_json::json!({
        "model": "grok-build",
        "context_window": 256_000,
        "_meta": { "showModelFingerprint": true }
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert!(result.show_model_fingerprint);
    let value = serde_json::json!({"model": "x", "context_window": 256_000});
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert!(!result.show_model_fingerprint);
}
#[test]
fn get_object_returns_none_for_non_object_values() {
    let value = serde_json::json!({
        "string": "hello",
        "number": 42,
        "bool": true,
        "array": [1, 2, 3],
        "null": null,
    });
    let obj = value.as_object().unwrap();
    assert!(get_object(obj, "string").is_none());
    assert!(get_object(obj, "number").is_none());
    assert!(get_object(obj, "bool").is_none());
    assert!(get_object(obj, "array").is_none());
    assert!(get_object(obj, "null").is_none());
    assert!(get_object(obj, "missing").is_none());
}
#[test]
fn get_object_returns_some_for_actual_object() {
    let value = serde_json::json!({
        "nested": { "a": 1, "b": "two" },
    });
    let obj = value.as_object().unwrap();
    let nested = get_object(obj, "nested").expect("nested key should resolve to object");
    assert!(nested.is_object());
    assert_eq!(
        nested.pointer("/a").unwrap_or(&serde_json::Value::Null),
        &serde_json::json!(1)
    );
    assert_eq!(
        nested.pointer("/b").unwrap_or(&serde_json::Value::Null),
        &serde_json::json!("two")
    );
}
/// REGRESSION: `grok setup` must send the deployment key to the proxy, never the inference endpoint.
#[test]
#[serial_test::serial]
fn deployment_config_url_uses_cli_chat_proxy_when_not_overridden() {
    use crate::agent::config::CLI_CHAT_PROXY_BASE_URL_DEFAULT;
    use crate::agent::config::EndpointsConfig;
    for k in [
        "GROK_CLI_CHAT_PROXY_BASE_URL",
        "GROK_MANAGED_CONFIG_URL",
        "GROK_XAI_API_BASE_URL",
    ] {
        unsafe { std::env::remove_var(k) };
    }
    unsafe { std::env::set_var("GROK_DEPLOYMENT_KEY", "xai-token-ENTERPRISE") };
    let managed: toml::Value = toml::from_str(
        r#"[endpoints]
            deployment_key = "xai-token-ENTERPRISE"
            xai_api_base_url = "https://inference.acme-corp.example/xai/v1""#,
    )
    .unwrap();
    let url = EndpointsConfig::from_config_value(&managed).resolve_managed_config_url();
    assert_eq!(
        url,
        format!("{CLI_CHAT_PROXY_BASE_URL_DEFAULT}/deployment/config")
    );
    assert!(
        !url.contains("acme-corp"),
        "deployment key would be sent to the inference host: {url}"
    );
    let pinned: toml::Value = toml::from_str(
        r#"[endpoints]
            xai_api_base_url = "https://inference.acme-corp.example/xai/v1"
            cli_chat_proxy_base_url = "https://proxy.acme-corp.example/v1""#,
    )
    .unwrap();
    assert_eq!(
        EndpointsConfig::from_config_value(&pinned).resolve_managed_config_url(),
        "https://proxy.acme-corp.example/v1/deployment/config"
    );
    unsafe { std::env::remove_var("GROK_DEPLOYMENT_KEY") };
}
#[derive(Clone)]
struct DualBundleServerState {
    archive_status: StatusCode,
    archive_bytes: Vec<u8>,
    legacy_status: StatusCode,
    legacy_body: serde_json::Value,
}
async fn start_dual_bundle_server(
    state: DualBundleServerState,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = Router::new()
        .route(
            "/v1/bundle/archive",
            get(|State(state): State<DualBundleServerState>| async move {
                (state.archive_status, state.archive_bytes)
            }),
        )
        .route(
            "/v1/subagents/bundle",
            get(|State(state): State<DualBundleServerState>| async move {
                (state.legacy_status, axum::Json(state.legacy_body))
            }),
        )
        .with_state(state);
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("{base}/v1"), handle)
}
#[tokio::test(flavor = "current_thread")]
async fn fetch_bundle_returns_archive_on_success() {
    let archive_bytes = b"fake-tar-gz-bytes".to_vec();
    let (proxy_base_url, server) = start_dual_bundle_server(DualBundleServerState {
        archive_status: StatusCode::OK,
        archive_bytes: archive_bytes.clone(),
        legacy_status: StatusCode::OK,
        legacy_body: serde_json::json!({
            "version": "v1", "personas": {}, "roles": {}, "agents": {}
        }),
    })
    .await;
    let result = fetch_bundle(&proxy_base_url, None, None, None)
        .await
        .unwrap();
    match result {
        FetchedBundle::Archive(bytes) => assert_eq!(bytes, archive_bytes),
        FetchedBundle::Legacy(_) => panic!("expected Archive variant"),
    }
    server.abort();
}
#[tokio::test(flavor = "current_thread")]
async fn fetch_bundle_falls_back_on_archive_404() {
    let (proxy_base_url, server) = start_dual_bundle_server(DualBundleServerState {
        archive_status: StatusCode::NOT_FOUND,
        archive_bytes: Vec::new(),
        legacy_status: StatusCode::OK,
        legacy_body: serde_json::json!({
            "version": "v1",
            "personas": {"r": "p"},
            "roles": {},
            "agents": {}
        }),
    })
    .await;
    let result = fetch_bundle(&proxy_base_url, None, None, None)
        .await
        .unwrap();
    match result {
        FetchedBundle::Legacy(bundle) => {
            assert_eq!(bundle.version, "v1");
            assert_eq!(bundle.personas.get("r"), Some(&"p".to_string()));
        }
        FetchedBundle::Archive(_) => panic!("expected Legacy variant"),
    }
    server.abort();
}
#[tokio::test(flavor = "current_thread")]
async fn fetch_bundle_falls_back_on_archive_503() {
    let (proxy_base_url, server) = start_dual_bundle_server(DualBundleServerState {
        archive_status: StatusCode::SERVICE_UNAVAILABLE,
        archive_bytes: Vec::new(),
        legacy_status: StatusCode::OK,
        legacy_body: serde_json::json!({
            "version": "v1", "personas": {}, "roles": {}, "agents": {}
        }),
    })
    .await;
    let result = fetch_bundle(&proxy_base_url, None, None, None)
        .await
        .unwrap();
    match &result {
        FetchedBundle::Legacy(bundle) => assert_eq!(bundle.version, "v1"),
        FetchedBundle::Archive(_) => panic!("expected Legacy variant"),
    }
    server.abort();
}
/// A live manager resolves the fixture identity. The destination guard stops
/// the request before any credentials reach the local listener.
#[tokio::test(flavor = "current_thread")]
async fn backend_client_resolves_auth_from_auth_manager() {
    let received = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let captured = received.clone();
    let app = Router::new().route(
        "/sessions/{id}/data",
        axum::routing::post(move || async move {
            captured.store(true, std::sync::atomic::Ordering::SeqCst);
            StatusCode::OK
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let am = test_auth_manager();
    let client = BackendClient::with_base_url(format!("http://{addr}")).with_auth_manager(am);
    assert_eq!(client.resolve_auth().await.unwrap().key, test_auth().key);
    let result = client.save_session_data("test-session", &[], None).await;
    assert!(
        matches!(result, Err(BackendError::Auth(reason)) if reason.contains("refused this destination"))
    );
    assert!(!received.load(std::sync::atomic::Ordering::SeqCst));
    server.abort();
}
#[tokio::test(flavor = "current_thread")]
async fn fetch_bundle_propagates_legacy_error_after_fallback() {
    let (proxy_base_url, server) = start_dual_bundle_server(DualBundleServerState {
        archive_status: StatusCode::NOT_FOUND,
        archive_bytes: Vec::new(),
        legacy_status: StatusCode::UNAUTHORIZED,
        legacy_body: serde_json::json!({"error": "unauthorized"}),
    })
    .await;
    let error = fetch_bundle(&proxy_base_url, None, None, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        BackendError::RequestFailed { status: 401, .. }
    ));
    server.abort();
}
/// Regression: reqwest .header() appends, so duplicate or overlapping headers cause Cloudflare to reject the request.
#[tokio::test(flavor = "current_thread")]
#[allow(clippy::disallowed_methods)]
async fn auth_headers_do_not_collide_with_json() {
    let client =
        BackendClient::with_base_url("http://localhost").with_auth_manager(test_auth_manager());
    let auth_headers = client.auth_header_map().await.unwrap();
    assert!(
        !auth_headers.contains_key("content-type"),
        "content-type in auth map would overwrite .json()"
    );
    let request = reqwest::Client::new()
        .put("http://localhost/sessions/test")
        .json(&serde_json::json!({"test": true}))
        .headers(auth_headers)
        .build()
        .unwrap();
    for name in request.headers().keys() {
        let count = request.headers().get_all(name).iter().count();
        assert_eq!(count, 1, "duplicate header {name}");
    }
}

// CATALOG-HYDRATE-1 (apex-93d): provenance. The raw feed ceilings must
// survive the fetch-time fold as named fields so the runtime can tell a
// feed-value apart from a config-row or the built-in default. The existing
// ANTHROPIC-WIRE-2 cut 6 mapping (contextWindow|context_window|meta.*|
// max_input_tokens -> context_window; maxCompletionTokens|max_completion_tokens
// |max_output_tokens -> max_completion_tokens) stays byte-identical — these
// tests pin BOTH halves: the fold AND the preserved raw.
#[test]
fn parse_v1_row_preserves_feed_provenance_fields() {
    let value = serde_json::json!({
        "id": "prov-1",
        "object": "model",
        "created": 1677610602,
        "owned_by": "openai",
        "max_input_tokens": 922_000,
        "max_output_tokens": 128_000
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    // Fold (pre-cut mapping, byte-identical):
    assert_eq!(result.context_window.get(), 922_000);
    assert_eq!(result.max_completion_tokens, Some(128_000));
    // Provenance: the raw feed values are named and preserved:
    assert_eq!(result.feed_max_input_tokens, Some(922_000));
    assert_eq!(result.feed_max_output_tokens, Some(128_000));
}

#[test]
fn parse_v1_row_v2_style_keys_preserve_provenance_too() {
    // The v2-style spellings are feed values as well — provenance tracks
    // whichever accepted key the fold took, in the same chain order.
    let value = serde_json::json!({
        "id": "prov-2",
        "object": "model",
        "contextWindow": 131_072,
        "maxCompletionTokens": 8_192,
        "max_input_tokens": 500_000,
        "max_output_tokens": 64_000
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.context_window.get(), 131_072);
    assert_eq!(result.max_completion_tokens, Some(8_192));
    assert_eq!(result.feed_max_input_tokens, Some(131_072));
    assert_eq!(result.feed_max_output_tokens, Some(8_192));
}

#[test]
fn parse_v1_row_without_caps_keeps_none_provenance() {
    // No feed caps (legacy-row shape, or 0 = absent via the zero-guard):
    // the fold keeps its defaults and provenance is None — never a guess.
    let value = serde_json::json!({
        "id": "prov-absent",
        "object": "model"
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.context_window.get(), DEFAULT_CONTEXT_WINDOW);
    assert_eq!(result.max_completion_tokens, None);
    assert_eq!(result.feed_max_input_tokens, None);
    assert_eq!(result.feed_max_output_tokens, None);

    let value = serde_json::json!({
        "id": "prov-zero",
        "object": "model",
        "max_input_tokens": 0,
        "max_output_tokens": 0
    });
    let result =
        parse_remote_model_value(&value, "https://default.url", &indexmap::IndexMap::new())
            .unwrap();
    assert_eq!(result.context_window.get(), DEFAULT_CONTEXT_WINDOW);
    // max_output_tokens has no zero-guard (explicit 0 maps to Some(0)):
    assert_eq!(result.max_completion_tokens, Some(0));
    assert_eq!(
        result.feed_max_input_tokens, None,
        "zero window is absent, not a value"
    );
    assert_eq!(result.feed_max_output_tokens, Some(0));
}

#[test]
fn q36i_baked_search_observations_preserve_none_false_true() {
    for observed in [None, Some(false), Some(true)] {
        let row = crate::models::DefaultModelEntry {
            model: "q36i-observation".to_string(),
            supports_search_tool: observed,
            ..Default::default()
        };
        let baked = baked_cap_row_from_entry(&row);
        assert_eq!(
            baked,
            BakedCapRow {
                tool_search: None,
                supports_search_tool: observed,
                context_window: None,
                max_completion_tokens: None,
            }
        );
        let table = [(row.model.clone(), baked)].into_iter().collect();
        let parsed = parse_remote_model_value(
            &serde_json::json!({"model": row.model}),
            "https://catalog.example/v1",
            &table,
        )
        .unwrap();
        let prefetched =
            crate::agent::remote_config::fetch::build_prefetched_map(vec![parsed], None);
        let resolved = crate::agent::config::resolve_model_list(
            &crate::agent::config::Config::default(),
            Some(prefetched),
        );
        assert_eq!(
            resolved["q36i-observation"].info.supports_search_tool,
            observed.unwrap_or(false)
        );
    }
}

#[test]
fn row_swap_search_observation_matrix() {
    let replacements = [
        ("claude-opus-5", "claude-opus-5.5", true),
        ("claude-sonnet-5", "claude-sonnet-5.5", true),
        ("gpt-5.6-luna", "gpt-6-luna", true),
        ("gpt-5.6-sol", "gpt-6.1-sol", true),
        ("gpt-5.6-terra", "gpt-6.1-terra", true),
        ("grok-4.6", "grok-4.7", false),
    ];
    let required = replacements.map(|(_, key, _)| key);
    let rows: Vec<_> = crate::models::default_model_rows()
        .iter()
        .filter(|row| required.contains(&row.id.as_deref().unwrap_or(&row.model)))
        .collect();
    assert_eq!(
        rows.iter()
            .map(|row| row.id.as_deref().unwrap_or(&row.model))
            .collect::<Vec<_>>(),
        required,
        "every replacement base must participate"
    );
    let actual_baked = baked_cap_rows();
    // Large contexts are choices on the base row.
    for retired in [
        "claude-opus-5.5-1m",
        "claude-sonnet-5.5-1m",
        "gpt-6.1-sol-1m",
    ] {
        assert!(!actual_baked.contains_key(retired));
    }
    let mut cfg = crate::agent::config::Config::default();
    cfg.endpoints.models_base_url = None;
    cfg.endpoints.models_list_url = None;
    cfg.endpoints.default_api_backend = None;
    cfg.endpoints.default_model_family = None;
    cfg.config_models.clear();
    for ((old, key, supported), row) in replacements.into_iter().zip(rows) {
        assert_eq!(
            row.supports_search_tool,
            Some(supported),
            "{key}: actual bake"
        );
        assert_eq!(actual_baked[key], baked_cap_row_from_entry(row));
        assert!(!actual_baked.contains_key(old), "{old}: removed exact key");
        for observed in [None, Some(false), Some(true)] {
            let hypothetical = crate::models::DefaultModelEntry {
                // Isolate legacy boolean fallback from an explicit search mode.
                tool_search: None,
                supports_search_tool: observed,
                ..row.clone()
            };
            let cap = baked_cap_row_from_entry(&hypothetical);
            assert_eq!(cap.supports_search_tool, observed);
            let table = [(key.to_owned(), cap)].into_iter().collect();
            for selected_id in [key, old] {
                for alias in ["supportsSearchTool", "supports_search_tool"] {
                    for (value, live_observed) in [
                        (None, None),
                        (Some(serde_json::Value::Null), None),
                        (Some(serde_json::json!(false)), Some(false)),
                        (Some(serde_json::json!(true)), Some(true)),
                        (Some(serde_json::json!("true")), None),
                    ] {
                        let mut live = serde_json::json!({"id": selected_id, "model": row.model});
                        if let Some(value) = value {
                            live[alias] = value;
                        }
                        let expected = live_observed
                            .or(if selected_id == key { observed } else { None })
                            .unwrap_or(false);
                        let parsed =
                            parse_remote_model_value(&live, "https://catalog.example/v1", &table)
                                .unwrap();
                        assert_eq!(parsed.supports_search_tool, expected, "{live}/{observed:?}");
                        let prefetched = crate::agent::remote_config::fetch::build_prefetched_map(
                            vec![parsed],
                            None,
                        );
                        assert_eq!(
                            prefetched.keys().map(String::as_str).collect::<Vec<_>>(),
                            [selected_id]
                        );
                        let resolved =
                            crate::agent::config::resolve_model_list(&cfg, Some(prefetched));
                        assert_eq!(
                            resolved[selected_id].info.supports_search_tool, expected,
                            "{live}/{observed:?}"
                        );
                        assert_eq!(resolved[selected_id].info.model, row.model);
                    }
                }
            }
            for (primary, secondary, expected) in [
                (serde_json::json!(false), true, false),
                (serde_json::json!(true), false, true),
                (serde_json::Value::Null, true, observed.unwrap_or(false)),
                (
                    serde_json::json!("invalid"),
                    false,
                    observed.unwrap_or(false),
                ),
            ] {
                let live = serde_json::json!({"id": key, "model": row.model,
                    "supportsSearchTool": primary, "supports_search_tool": secondary});
                let parsed =
                    parse_remote_model_value(&live, "https://catalog.example/v1", &table).unwrap();
                let prefetched =
                    crate::agent::remote_config::fetch::build_prefetched_map(vec![parsed], None);
                let resolved = crate::agent::config::resolve_model_list(&cfg, Some(prefetched));
                assert_eq!(
                    resolved[key].info.supports_search_tool, expected,
                    "{key}: selected camel alias"
                );
            }
            let parsed = parse_remote_model_value(
                &serde_json::json!({"model": key}),
                "https://catalog.example/v1",
                &table,
            )
            .unwrap();
            let prefetched =
                crate::agent::remote_config::fetch::build_prefetched_map(vec![parsed], None);
            let resolved = crate::agent::config::resolve_model_list(&cfg, Some(prefetched));
            assert_eq!(
                resolved[key].info.supports_search_tool,
                observed.unwrap_or(false),
                "{key}: model-only exact lookup"
            );
        }
    }
}

/// Never-null pins (M1 probe: `metadata: null` WIPES stored backend metadata, an omitted key keeps it).
/// Every request body the client sends with optional session metadata must omit the key when it is None.
/// Audit at 6f54f353: the only such bodies are SaveDataRequest (POST /sessions/{id}/data, client.rs:289-293)
/// and UpsertSessionRequest.session: SessionUpdate (PUT /sessions/{id}, client.rs:297-312); share/export send
/// through both (client.rs:422-436). Both carry skip_serializing_if = "Option::is_none".
#[test]
fn never_null_save_data_request_omits_absent_metadata() {
    let body = serde_json::to_value(super::SaveDataRequest {
        messages: Vec::new(),
        metadata: None,
    })
    .unwrap();
    let obj = body.as_object().expect("object body");
    assert!(
        !obj.contains_key("metadata"),
        "POST /data must omit metadata when None (null wipes it): {body}"
    );
}

#[test]
fn never_null_upsert_session_request_omits_absent_metadata() {
    let body = serde_json::to_value(super::UpsertSessionRequest {
        session: super::SessionUpdate {
            title: None,
            cwd: None,
            status: None,
            metadata: None,
        },
        agent_id: "ag1.000001".into(),
    })
    .unwrap();
    let session = body
        .get("session")
        .and_then(|s| s.as_object())
        .expect("session object");
    assert!(
        !session.contains_key("metadata"),
        "PUT /sessions/{{id}} must omit metadata when None (null wipes it): {body}"
    );
}

/// The request-building paths: save_session_data(None) and save_session_data_value(None) both build a
/// SaveDataRequest with metadata None, and ExportedMetadata always serializes to an object, never null.
#[test]
fn never_null_exported_metadata_serializes_to_object() {
    let metadata: crate::session::export::ExportedMetadata =
        serde_json::from_value(serde_json::json!({ "cwd": "/tmp" })).unwrap();
    let value = serde_json::to_value(&metadata).unwrap();
    assert!(value.is_object(), "ExportedMetadata must never serialize to null: {value}");
}

#[test]
fn parse_remote_model_value_parses_interactions_backend() {
    let value = serde_json::json!({
        "id": "gemini-helium",
        "api_backend": "interactions"
    });
    let result =
        parse_remote_model_value(&value, "https://generativelanguage.googleapis.com/v1beta", &indexmap::IndexMap::new())
            .expect("interactions row parses");
    assert_eq!(
        result.api_backend,
        crate::sampling::ApiBackend::Interactions
    );
    assert_eq!(
        result.feed_api_backend,
        Some(crate::sampling::ApiBackend::Interactions)
    );
}
