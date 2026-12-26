use super::*;
use crate::agent::catalog_bake_tests::grok_bake_is_historical;
use serial_test::serial;
use xai_grok_test_support::EnvGuard;
#[test]
fn coding_data_opt_out_does_not_block_uploads_to_own_bucket() {
    let normal = xai_grok_login::GrokAuth::test_default();
    let opted_out = xai_grok_login::GrokAuth {
        coding_data_retention_opt_out: true,
        ..xai_grok_login::GrokAuth::test_default()
    };
    let zdr = xai_grok_login::GrokAuth {
        team_blocked_reasons: vec!["BLOCKED_REASON_NO_LOGS".into()],
        ..xai_grok_login::GrokAuth::test_default()
    };
    let cases = [
        (None, &normal, false),
        (None, &opted_out, true),
        (None, &zdr, true),
        (Some("s3://acme-traces"), &normal, false),
        (Some("s3://acme-traces"), &opted_out, false),
        (Some("gs://acme-traces"), &opted_out, false),
        (Some("s3://acme-traces"), &zdr, true),
        (Some("ftp://acme-traces"), &opted_out, true),
    ];
    for (bucket, auth, expected) in cases {
        let endpoints = EndpointsConfig {
            trace_upload_bucket: bucket.map(str::to_owned),
            ..EndpointsConfig::default()
        };
        assert_eq!(
            expected,
            endpoints.is_trace_upload_blocked_for(auth),
            "bucket={bucket:?} opt_out={} zdr={}",
            auth.coding_data_retention_opt_out,
            auth.is_zdr_team()
        );
    }
}
#[test]
fn main_cli_tools_override_preserves_profile_injection_policy() {
    let overrides = CliAgentOverrides {
        tools: Some(vec!["read_file".into()]),
        ..Default::default()
    };
    let mut cases = vec![(AgentDefinition::default_grok_build(), true)];
    for (mut definition, expected_injection) in cases {
        overrides.apply_to_definition(&mut definition);
        assert_eq!(definition.tools, vec!["read_file".to_string()]);
        assert_eq!(definition.inject_default_tools, expected_injection);
    }
}
/// `AutoModeConfig` parses identically from a local `[auto_mode]` TOML table and an equivalent remote settings JSON object.
/// Serde is format-agnostic.
/// The lean shape is all scalars/enums, so no custom tolerant deserializer is needed.
#[test]
fn auto_mode_config_parses_from_toml_and_json_equivalently() {
    use xai_grok_workspace::permission::ClassifierPromptType;
    let toml_src = r#"
enabled = true
prompt_type = "no_user_tool_prefix"
classifier_model = "grok-4.5"
classify_timeout_ms = 45000
reasoning_effort = "low"
"#;
    let from_toml: AutoModeConfig = toml::from_str(toml_src).unwrap();
    let json = serde_json::json!({
        "enabled": true,
        "prompt_type": "no_user_tool_prefix",
        "classifier_model": "grok-4.5",
        "classify_timeout_ms": 45000,
        "reasoning_effort": "low"
    });
    let from_json: AutoModeConfig = serde_json::from_value(json).unwrap();
    assert_eq!(
        serde_json::to_value(&from_toml).unwrap(),
        serde_json::to_value(&from_json).unwrap()
    );
    for cfg in [&from_toml, &from_json] {
        assert_eq!(cfg.enabled, Some(true));
        assert_eq!(
            cfg.prompt_type,
            Some(ClassifierPromptType::NoUserToolPrefix)
        );
        assert_eq!(cfg.classifier_model.as_deref(), Some("grok-4.5"));
        assert_eq!(cfg.classify_timeout_ms, Some(45_000));
        assert_eq!(cfg.reasoning_effort, Some(ReasoningEffort::Low));
    }
    let empty: AutoModeConfig = toml::from_str("").unwrap();
    assert_eq!(serde_json::to_value(&empty).unwrap(), serde_json::json!({}));
}
/// `prompt_type` wire values are the snake_case `ClassifierPromptType` names.
#[test]
fn auto_mode_prompt_type_parses_snake_case() {
    use xai_grok_workspace::permission::ClassifierPromptType;
    for (s, variant) in [
        ("full", ClassifierPromptType::Full),
        (
            "no_user_tool_prefix",
            ClassifierPromptType::NoUserToolPrefix,
        ),
        ("bare_instructions", ClassifierPromptType::BareInstructions),
        ("just_command", ClassifierPromptType::JustCommand),
    ] {
        let cfg: AutoModeConfig = toml::from_str(&format!("prompt_type = \"{s}\"")).unwrap();
        assert_eq!(cfg.prompt_type, Some(variant));
    }
}
#[test]
fn laziness_detector_default_is_all_disabled() {
    let cfg = LazinessDetectorPerModelConfig::default();
    assert!(!cfg.enabled);
    assert_eq!(cfg.max_nudges_per_session, 0);
    assert_eq!(cfg.idle_threshold_ms, None);
    assert_eq!(cfg.min_confidence, None);
    assert_eq!(
        cfg.include_reasoning, None,
        "include_reasoning defaults to None so the harness default applies",
    );
}
#[test]
fn laziness_detector_absent_block_deserializes_to_default() {
    let json = serde_json::json!({
        "model": "test",
        "base_url": "https://test.api/v1",
        "context_window": 200_000,
    });
    let entry: ModelEntryConfig =
        serde_json::from_value(json).expect("ModelEntryConfig deserializes without detector");
    assert_eq!(
        entry.laziness_detector,
        LazinessDetectorPerModelConfig::default()
    );
    let info = ModelInfo::from_config(&entry);
    assert!(!info.laziness_detector.enabled);
}
#[test]
fn laziness_detector_fallback_modelinfo_is_disabled() {
    let info = ModelInfo::fallback("unknown-model");
    assert_eq!(
        info.laziness_detector,
        LazinessDetectorPerModelConfig::default(),
    );
    assert!(!info.laziness_detector.enabled);
    assert_eq!(info.laziness_detector.max_nudges_per_session, 0);
}
#[test]
fn laziness_detector_block_round_trips_through_serde() {
    let json = serde_json::json!({
        "enabled": true,
        "max_nudges_per_session": 3,
        "idle_threshold_ms": 15_000,
        "min_confidence": 0.8,
        "include_reasoning": false,
    });
    let cfg: LazinessDetectorPerModelConfig =
        serde_json::from_value(json).expect("deserialize populated block");
    assert!(cfg.enabled);
    assert_eq!(cfg.max_nudges_per_session, 3);
    assert_eq!(cfg.idle_threshold_ms, Some(15_000));
    assert_eq!(cfg.min_confidence, Some(0.8));
    assert_eq!(cfg.include_reasoning, Some(false));
}
/// Pins all three states of the per-model `include_reasoning` override (`Some(true)`, `Some(false)`, and absent giving `None`).
/// A future drift on the `#[serde(default)]` attribute or the field type fails the test rather than silently changing the resolved default.
#[test]
fn laziness_detector_include_reasoning_serde_states() {
    let some_true: LazinessDetectorPerModelConfig =
        serde_json::from_value(serde_json::json!({ "include_reasoning": true }))
            .expect("Some(true)");
    assert_eq!(some_true.include_reasoning, Some(true));
    let some_false: LazinessDetectorPerModelConfig =
        serde_json::from_value(serde_json::json!({ "include_reasoning": false }))
            .expect("Some(false)");
    assert_eq!(some_false.include_reasoning, Some(false));
    let absent: LazinessDetectorPerModelConfig =
        serde_json::from_value(serde_json::json!({})).expect("absent → None");
    assert_eq!(absent.include_reasoning, None);
}
#[test]
fn subagent_permission_mode_precedence() {
    // Child Plan is NEVER widened by parent BypassPermissions, AcceptEdits, or Auto.
    let plan_cases = [
        (PermissionMode::BypassPermissions, PermissionMode::Plan),
        (PermissionMode::AcceptEdits, PermissionMode::Plan),
        (PermissionMode::Auto, PermissionMode::Plan),
        (PermissionMode::Default, PermissionMode::Plan),
        (PermissionMode::DontAsk, PermissionMode::Plan),
        (PermissionMode::Plan, PermissionMode::Plan),
    ];
    for (parent, expected) in plan_cases {
        assert_eq!(
            resolve_subagent_permission_mode(PermissionMode::Plan, &parent),
            expected,
            "own=Plan parent={parent:?}"
        );
    }

    // Child DontAsk is NEVER widened by parent BypassPermissions, AcceptEdits, or Auto.
    for parent in [
        PermissionMode::BypassPermissions,
        PermissionMode::AcceptEdits,
        PermissionMode::Auto,
        PermissionMode::Default,
        PermissionMode::DontAsk,
    ] {
        assert_eq!(
            resolve_subagent_permission_mode(PermissionMode::DontAsk, &parent),
            PermissionMode::DontAsk,
            "own=DontAsk parent={parent:?}"
        );
    }

    // Child BypassPermissions under a stricter parent NEVER widens via OR.
    for (parent, expected) in [
        (PermissionMode::Default, PermissionMode::Default),
        (PermissionMode::AcceptEdits, PermissionMode::AcceptEdits),
        (PermissionMode::Auto, PermissionMode::Auto),
        (PermissionMode::DontAsk, PermissionMode::DontAsk),
        (PermissionMode::Plan, PermissionMode::Plan),
        (
            PermissionMode::BypassPermissions,
            PermissionMode::BypassPermissions,
        ),
    ] {
        assert_eq!(
            resolve_subagent_permission_mode(PermissionMode::BypassPermissions, &parent),
            expected,
            "own=BypassPermissions parent={parent:?}"
        );
    }

    // Incomparable Auto ∩ AcceptEdits intersects to Default (neither auto classifier nor edit auto-approve).
    assert_eq!(
        resolve_subagent_permission_mode(PermissionMode::AcceptEdits, &PermissionMode::Auto),
        PermissionMode::Default
    );
    assert_eq!(
        resolve_subagent_permission_mode(PermissionMode::Auto, &PermissionMode::AcceptEdits),
        PermissionMode::Default
    );
}
#[test]
fn inject_route_headers_adds_proxy_headers_for_cli_chat_proxy_url() {
    let mut headers = IndexMap::new();
    inject_route_headers(
        &mut headers,
        &xai_grok_shell_base::provider::ProviderConfig::utility(
            crate::env::PROD_CLI_CHAT_PROXY_BASE_URL,
            true,
        ),
        crate::env::PROD_CLI_CHAT_PROXY_BASE_URL,
    );
    assert_eq!(
        headers.get("X-XAI-Token-Auth").map(String::as_str),
        Some("xai-grok-cli")
    );
    assert_eq!(
        headers.get("x-authenticateresponse").map(String::as_str),
        Some("authenticate-response")
    );
    assert_eq!(
        headers
            .get(crate::http::CLIENT_MODE_HEADER)
            .map(String::as_str),
        Some(crate::http::process_client_mode())
    );
}
#[test]
fn inject_route_headers_skips_proxy_headers_for_external_url() {
    let mut headers = IndexMap::new();
    inject_route_headers(
        &mut headers,
        &xai_grok_shell_base::provider::ProviderConfig::utility("https://api.x.ai/v1", true),
        "https://api.x.ai/v1",
    );
    assert!(headers.get("X-XAI-Token-Auth").is_none());
    assert!(headers.get("x-authenticateresponse").is_none());
    assert_eq!(
        headers
            .get(crate::http::CLIENT_MODE_HEADER)
            .map(String::as_str),
        Some(crate::http::process_client_mode())
    );
}
#[test]
fn inject_route_headers_preserves_caller_extra_headers() {
    let mut headers = IndexMap::new();
    headers.insert("x-custom-byok".to_string(), "value".to_string());
    inject_route_headers(
        &mut headers,
        &xai_grok_shell_base::provider::ProviderConfig::utility(
            crate::env::PROD_CLI_CHAT_PROXY_BASE_URL,
            true,
        ),
        crate::env::PROD_CLI_CHAT_PROXY_BASE_URL,
    );
    assert_eq!(
        headers.get("x-custom-byok").map(String::as_str),
        Some("value")
    );
    assert_eq!(
        headers.get("X-XAI-Token-Auth").map(String::as_str),
        Some("xai-grok-cli")
    );
}
#[test]
fn inject_route_headers_does_not_overwrite_existing_entries() {
    let mut headers = IndexMap::new();
    headers.insert("X-XAI-Token-Auth".to_string(), "caller-set".to_string());
    inject_route_headers(
        &mut headers,
        &xai_grok_shell_base::provider::ProviderConfig::utility(
            crate::env::PROD_CLI_CHAT_PROXY_BASE_URL,
            true,
        ),
        crate::env::PROD_CLI_CHAT_PROXY_BASE_URL,
    );
    assert_eq!(
        headers.get("X-XAI-Token-Auth").map(String::as_str),
        Some("caller-set"),
    );
}
#[test]
fn parses_toolset_overrides() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [toolset.bash]
            timeout_secs = 123

            [toolset.ask_user_question]
            timeout_enabled = false
            timeout_secs = 30
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(cfg.toolset.bash.timeout_secs, Some(123.0));
    assert_eq!(cfg.toolset.ask_user_question.timeout_enabled, Some(false));
    assert_eq!(cfg.toolset.ask_user_question.timeout_secs, Some(30));
}
#[test]
fn parses_cursor_worker_table_without_unrecognized_keys() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [cursor_worker]
            auto_start = true
            name = "devbox"
            worker_dirs = ["/srv/a", "/srv/b"]
            max_agents = 2
            any_repo = false
            hub_url = "wss://hub.example/v1/tools"
            rewrite_shell_output = true
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(
        CursorWorkerConfig {
            auto_start: true,
            name: Some("devbox".to_owned()),
            worker_dirs: vec!["/srv/a".to_owned(), "/srv/b".to_owned()],
            max_agents: Some(2),
            any_repo: Some(false),
            hub_url: Some("wss://hub.example/v1/tools".to_owned()),
            rewrite_shell_output: true,
        },
        cfg.cursor_worker
    );
    assert!(
        cfg.config_warnings.is_empty(),
        "every key is a declared field: {:?}",
        cfg.config_warnings
    );
    let empty: toml::Value = toml::from_str("").unwrap();
    let cfg = Config::new_from_toml_cfg(&empty).expect("config should parse");
    assert_eq!(CursorWorkerConfig::default(), cfg.cursor_worker);
}
#[test]
fn parses_toolset_bash_float_timeout() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [toolset.bash]
            timeout_secs = 30.5
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(cfg.toolset.bash.timeout_secs, Some(30.5));
}
#[test]
fn resolve_runtime_fields_propagates_disable_zdr_incompatible_tools() {
    fn ctx(raw: &toml::Value) -> RuntimeResolutionContext<'_> {
        RuntimeResolutionContext {
            raw_config: raw,
            remote_settings: None,
            is_headless: false,
            cli_subagents: None,
            cli_web_search_model: None,
            cli_session_summary_model: None,
            memory_enabled_override: None,
            disable_web_search: false,
            todo_gate: false,
            laziness_debug_log: None,
            storage_mode: None,
        }
    }
    let empty: toml::Value = toml::Value::Table(toml::map::Map::new());
    let mut cfg = Config::new_from_toml_cfg(&empty).unwrap();
    cfg.resolve_runtime_fields(&ctx(&empty));
    assert!(!cfg.disable_zdr_incompatible_tools);
    let zdr: toml::Value =
        toml::from_str("[tools]\ndisable_zdr_incompatible_tools = true").unwrap();
    let mut cfg = Config::new_from_toml_cfg(&zdr).unwrap();
    cfg.resolve_runtime_fields(&ctx(&zdr));
    assert!(cfg.disable_zdr_incompatible_tools);
}
#[test]
fn re_resolve_runtime_fields_refreshes_typed_memory_from_raw_config() {
    let initial: toml::Value = toml::from_str(
            "[memory]\nenabled = true\n[memory.search]\nmax_results = 6\n[memory_v2]\nenabled = false\ncapture_status_enabled = false",
        )
        .unwrap();
    let updated: toml::Value = toml::from_str(
            "[memory]\nenabled = true\n[memory.search]\nmax_results = 12\n[memory_v2]\nenabled = true\ncapture_status_enabled = true",
        )
        .unwrap();
    let mut cfg = Config::new_from_toml_cfg(&initial).unwrap();
    cfg.memory_enabled_override = Some(true);
    cfg.re_resolve_runtime_fields(&updated);
    let memory = cfg.memory_config.unwrap();
    assert_eq!(memory.search.max_results, 12);
    assert_eq!(memory.mode, crate::config::MemoryMode::V2);
    assert!(memory.v2.capture_status_enabled);
}
#[test]
fn resolved_memory_config_uses_isolated_v2_namespace() {
    let raw: toml::Value =
        toml::from_str("[memory]\nenabled = true\n[memory_v2]\nenabled = true").unwrap();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.re_resolve_runtime_fields(&raw);
    let memory = cfg.memory_config.expect("resolved config is retained");
    assert!(memory.enabled);
    assert_eq!(memory.mode, crate::config::MemoryMode::V2);
}
#[test]
fn resolve_runtime_fields_propagates_disable_web_search() {
    fn ctx(raw: &toml::Value, disable_web_search: bool) -> RuntimeResolutionContext<'_> {
        RuntimeResolutionContext {
            raw_config: raw,
            remote_settings: None,
            is_headless: true,
            cli_subagents: None,
            cli_web_search_model: None,
            cli_session_summary_model: None,
            memory_enabled_override: None,
            disable_web_search,
            todo_gate: false,
            laziness_debug_log: None,
            storage_mode: None,
        }
    }
    let empty: toml::Value = toml::Value::Table(toml::map::Map::new());
    let mut cfg = Config::new_from_toml_cfg(&empty).unwrap();
    cfg.resolve_runtime_fields(&ctx(&empty, false));
    assert!(!cfg.disable_web_search);
    let mut cfg = Config::new_from_toml_cfg(&empty).unwrap();
    cfg.resolve_runtime_fields(&ctx(&empty, true));
    assert!(cfg.disable_web_search);
    let toml_on: toml::Value = toml::from_str("disable_web_search = true").unwrap();
    let mut cfg = Config::new_from_toml_cfg(&toml_on).unwrap();
    cfg.resolve_runtime_fields(&ctx(&toml_on, false));
    assert!(cfg.disable_web_search);
}
#[test]
fn new_from_toml_cfg_restores_web_search_and_session_summary_models() {
    let empty: toml::Value = toml::Value::Table(toml::map::Map::new());
    let cfg = Config::new_from_toml_cfg(&empty).expect("empty config should parse");
    assert_eq!(
        cfg.web_search_model,
        crate::models::default_web_search_model(),
        "empty config should produce the compiled-in default web_search model"
    );
    assert_eq!(
        cfg.session_summary_model, None,
        "unset session_summary stays None; build_summary_client falls back to the session model"
    );
    assert_eq!(
        cfg.image_description_model,
        Some(crate::models::default_image_description_model().to_owned()),
        "empty config should produce compiled default image_description model"
    );
    let with_overrides: toml::Value = toml::from_str(
        r#"
            [models]
            web_search = "custom-ws-model"
            session_summary = "custom-ss-model"
            image_description = "custom-id-model"
            "#,
    )
    .unwrap();
    let cfg2 = Config::new_from_toml_cfg(&with_overrides).expect("config should parse");
    assert_eq!(cfg2.web_search_model, "custom-ws-model");
    assert_eq!(
        cfg2.session_summary_model,
        Some("custom-ss-model".to_owned())
    );
    assert_eq!(
        cfg2.image_description_model,
        Some("custom-id-model".to_owned())
    );
}
#[test]
fn hidden_default_web_search_resolution_is_explicit_and_responses_only() {
    let endpoints = EndpointsConfig::default();
    let resolved = resolve_web_search_sampling_config(
        crate::models::default_web_search_model(),
        &IndexMap::new(),
        Some("session-token"),
        false,
        None,
        None,
        &endpoints,
    )
    .expect("hidden default web search model should resolve");
    assert_eq!(resolved.model, crate::models::default_web_search_model());
    assert_eq!(resolved.base_url, endpoints.proxy_url());
    // U2 (`GeminiWireRoutingLegal`): Gemini hidden default must route to Interactions,
    // never fall into legacy Responses.
    let expected_backend = if resolved.model.to_ascii_lowercase().starts_with("gemini") {
        ApiBackend::Interactions
    } else {
        ApiBackend::Responses
    };
    assert_eq!(resolved.api_backend, expected_backend);
    assert_eq!(
        resolved.api_key.as_deref(),
        Some("session-token"),
        "hidden default should still use normal credential resolution"
    );
}

#[test]
#[serial]
fn resolve_web_fetch_sampling_config_requires_gemini_catalog_row_and_credentials() {
    use crate::agent::auth_method::{LEGACY_XAI_API_KEY_ENV_VAR, XAI_API_KEY_ENV_VAR};
    let _xai = EnvGuard::set(XAI_API_KEY_ENV_VAR, "ambient-xai-secret");
    let _legacy = EnvGuard::unset(LEGACY_XAI_API_KEY_ENV_VAR);
    let cfg = Config::default();
    let mut models = resolve_model_list(&cfg, None);
    // Absent or local sentinel cleanly returns None (local reqwest+htmd).
    assert!(resolve_web_fetch_sampling_config(None, &models, Some("tok"), false, None, None).is_none());
    assert!(resolve_web_fetch_sampling_config(Some(""), &models, Some("tok"), false, None, None).is_none());
    assert!(resolve_web_fetch_sampling_config(Some("local"), &models, Some("tok"), false, None, None).is_none());
    // Non-Gemini model returns None (never routes non-Gemini to Google url_context).
    assert!(resolve_web_fetch_sampling_config(Some("gpt-6.1-terra"), &models, Some("tok"), false, None, None).is_none());
    // Missing model returns None (no hidden fallback).
    assert!(resolve_web_fetch_sampling_config(Some("gemini-nonexistent"), &models, Some("tok"), false, None, None).is_none());
    // (a) Baked gemini-3.8-flash (generativelanguage.googleapis.com, XGoogApiKey) without its
    // own credentials returns None even when session_key and ambient XAI_API_KEY are set (B2).
    assert!(
        resolve_web_fetch_sampling_config(
            Some("gemini-3.8-flash"),
            &models,
            Some("xai-session-tok"),
            false,
            None,
            None,
        )
        .is_none()
    );
    // (b) Gemini catalog row with its own api_key resolves to Interactions + XGoogApiKey
    // and marks uses_session_token == false (B1/B2).
    models
        .get_mut("gemini-3.8-flash")
        .expect("baked gemini-3.8-flash row")
        .api_key = Some("goog-own-api-key".to_string());
    let resolved = resolve_web_fetch_sampling_config(
        Some("gemini-3.8-flash"),
        &models,
        Some("xai-session-tok"),
        false,
        None,
        None,
    )
    .expect("gemini-3.8-flash with own api_key should resolve for web_fetch");
    assert_eq!(resolved.model, "gemini-3.8-flash");
    assert_eq!(resolved.api_backend, ApiBackend::Interactions);
    assert_eq!(
        resolved.auth_scheme,
        xai_grok_sampling_types::AuthScheme::XGoogApiKey
    );
    assert_eq!(resolved.api_key.as_deref(), Some("goog-own-api-key"));
    assert!(!resolved.uses_session_token);
    // (c) Proxy-routed Gemini row (is_xai_api_url + Bearer) with session_key resolves Some
    // with uses_session_token == true.
    let mut proxy_gemini = test_model_entry(
        "gemini-3.8-flash",
        "https://api.x.ai/v1",
        None,
        None,
        None,
    );
    proxy_gemini.info.api_backend = ApiBackend::Interactions;
    proxy_gemini.info.auth_scheme = xai_grok_sampling_types::AuthScheme::Bearer;
    models.insert("gemini-proxy".to_string(), proxy_gemini);
    let proxied = resolve_web_fetch_sampling_config(
        Some("gemini-proxy"),
        &models,
        Some("xai-session-tok"),
        false,
        None,
        None,
    )
    .expect("proxy-routed Gemini Bearer row with session_key should resolve");
    assert_eq!(proxied.api_backend, ApiBackend::Interactions);
    assert_eq!(
        proxied.auth_scheme,
        xai_grok_sampling_types::AuthScheme::Bearer
    );
    assert_eq!(proxied.api_key.as_deref(), Some("xai-session-tok"));
    assert!(proxied.uses_session_token);
}

#[test]
#[serial]
fn pr_c_r2_b2_unconfigured_baked_gemini_never_inherits_xai_session_or_env_key() {
    use crate::agent::auth_method::{LEGACY_XAI_API_KEY_ENV_VAR, XAI_API_KEY_ENV_VAR};
    const GOOG_ENV: &str = "PR_C_R2_B2_TEST_GEMINI_KEY";
    let _xai = EnvGuard::set(XAI_API_KEY_ENV_VAR, "ambient-xai-env-key");
    let _legacy = EnvGuard::unset(LEGACY_XAI_API_KEY_ENV_VAR);
    let _goog = EnvGuard::unset(GOOG_ENV);

    let cfg = Config::default();
    let mut models = resolve_model_list(&cfg, None);
    let endpoints = EndpointsConfig::default();
    // (a) Baked gemini-3.8-flash points at generativelanguage.googleapis.com with XGoogApiKey
    // and NO own credentials: neither xAI session_key nor ambient XAI_API_KEY may attach.
    assert!(
        resolve_web_fetch_sampling_config(
            Some("gemini-3.8-flash"),
            &models,
            Some("xai-session-tok"),
            false,
            None,
            None,
        )
        .is_none(),
        "B2: unconfigured baked Google web_fetch row must return None (local fallback), never inherit xAI session_key or XAI_API_KEY"
    );
    assert!(
        resolve_web_search_sampling_config(
            "gemini-3.8-flash",
            &models,
            Some("xai-session-tok"),
            false,
            None,
            None,
            &endpoints,
        )
        .is_none(),
        "B2: unconfigured baked Google web_search row must return None, never inherit xAI session_key or XAI_API_KEY"
    );
    // (b) Configuring own env_key and setting it unlocks both web_fetch and web_search cleanly.
    models
        .get_mut("gemini-3.8-flash")
        .expect("baked gemini-3.8-flash row")
        .env_key = Some(EnvKeys::One(GOOG_ENV.to_string()));
    // Unset env_key still fails closed (never falls through to session_key or XAI_API_KEY).
    assert!(
        resolve_web_fetch_sampling_config(
            Some("gemini-3.8-flash"),
            &models,
            Some("xai-session-tok"),
            false,
            None,
            None,
        )
        .is_none()
    );
    let _goog_set = EnvGuard::set(GOOG_ENV, "real-google-env-key");
    let wf = resolve_web_fetch_sampling_config(
        Some("gemini-3.8-flash"),
        &models,
        Some("xai-session-tok"),
        false,
        None,
        None,
    )
    .expect("gemini-3.8-flash with set env_key must resolve for web_fetch");
    assert_eq!(wf.api_key.as_deref(), Some("real-google-env-key"));
    assert_eq!(wf.api_backend, ApiBackend::Interactions);
    assert_eq!(wf.auth_scheme, xai_grok_sampling_types::AuthScheme::XGoogApiKey);
    assert!(!wf.uses_session_token);
    let ws = resolve_web_search_sampling_config(
        "gemini-3.8-flash",
        &models,
        Some("xai-session-tok"),
        false,
        None,
        None,
        &endpoints,
    )
    .expect("gemini-3.8-flash with set env_key must resolve for web_search");
    assert_eq!(ws.api_key.as_deref(), Some("real-google-env-key"));
    assert_eq!(ws.api_backend, ApiBackend::Interactions);
    assert_eq!(ws.auth_scheme, xai_grok_sampling_types::AuthScheme::XGoogApiKey);
    assert!(!ws.uses_session_token);
}
#[test]
fn finalize_image_describe_sampler_none_uses_active_session_model_not_forced_helper() {
    let active = SamplerConfig {
        model: "composer-session-model".into(),
        ..Default::default()
    };
    let (model, cfg) = finalize_image_describe_sampler_config(None, &active, None, Some(3));
    assert_eq!(model, "composer-session-model");
    assert_eq!(cfg.model, "composer-session-model");
    assert_ne!(cfg.model, "grok-build");
}
#[test]
fn finalize_image_describe_sampler_some_stamps_session_fields() {
    let active = SamplerConfig {
        model: "composer-session-model".into(),
        ..Default::default()
    };
    let aux = SamplerConfig {
        model: "grok-build".into(),
        ..Default::default()
    };
    let (model, cfg) =
        finalize_image_describe_sampler_config(Some(aux), &active, Some("cli".into()), Some(7));
    assert_eq!(model, "grok-build");
    assert_eq!(cfg.model, "grok-build");
    assert_eq!(cfg.client_identifier.as_deref(), Some("cli"));
    assert_eq!(cfg.max_retries, Some(7));
}
#[test]
fn resolve_aux_model_honors_grok_build_override() {
    let endpoints = EndpointsConfig::default();
    let mut catalog = IndexMap::new();
    catalog.insert(
        "grok-build".to_string(),
        test_model_entry(
            "v9m-rl-learnability-tp8",
            "https://vendor.example/v1",
            Some("vendor-key"),
            None,
            None,
        ),
    );
    let resolved = resolve_aux_model_sampling_config(
        "grok-build",
        &catalog,
        &endpoints,
        None,
        false,
        None,
        None,
    )
    .expect("override entry has an API key, so resolution succeeds");
    assert_eq!(resolved.model, "v9m-rl-learnability-tp8");
    assert_eq!(resolved.base_url, "https://vendor.example/v1");
    assert_eq!(resolved.api_key.as_deref(), Some("vendor-key"));
}
/// Cold cache falls back to the session model, never the xAI proxy; warm cache serves the provider token at the provider endpoint.
#[tokio::test]
async fn aux_model_with_auth_provider_never_reroutes() {
    let endpoints = EndpointsConfig::default();
    let provider = xai_grok_login::AuthProviderRef::new(
        "aux-provider-test".into(),
        xai_grok_login::AuthProviderConfig {
            command: "printf aux-token".into(),
            args: None,
            token_ttl_secs: Some(3600),
            timeout_secs: None,
            cwd: None,
        },
    );
    let mut entry = test_model_entry("m", "https://litellm.example/v1", None, None, None);
    entry.auth_provider = Some(provider.clone());
    let mut catalog = IndexMap::new();
    catalog.insert("proxied-aux".to_string(), entry);
    assert!(
        resolve_aux_model_sampling_config(
            "proxied-aux",
            &catalog,
            &endpoints,
            Some("session-jwt"),
            false,
            None,
            None,
        )
        .is_none(),
        "cold provider cache must not reroute the aux model through the xAI proxy"
    );
    let _ = provider.ensure_fresh_token(None).await;
    let resolved = resolve_aux_model_sampling_config(
        "proxied-aux",
        &catalog,
        &endpoints,
        Some("session-jwt"),
        false,
        None,
        None,
    )
    .expect("warm cache resolves");
    assert_eq!(resolved.base_url, "https://litellm.example/v1");
    assert_eq!(resolved.api_key.as_deref(), Some("aux-token"));
}
/// The session bearer resolver must never be stamped onto a third-party sampler: the sampler substitutes the resolver's bearer at request time.
#[test]
fn session_resolver_is_not_stamped_onto_third_party_samplers() {
    #[derive(Debug)]
    struct SessionResolver;
    impl xai_grok_sampler::BearerResolver for SessionResolver {
        fn current_bearer(&self) -> Option<String> {
            Some("session-jwt".into())
        }
    }
    let base_url = crate::env::PROD_CLI_CHAT_PROXY_BASE_URL;
    let route = ModelInfo::fallback("test").bind(base_url, ProviderAuth::SessionToken);
    let session_cfg = SamplerConfig {
        base_url: base_url.to_owned(),
        route: Some(route.clone()),
        uses_session_token: true,
        bearer_resolver: Some(std::sync::Arc::new(SessionResolver)),
        conversation_group_id: Some("root-group".into()),
        ..SamplerConfig::default()
    };
    let mut third_party = SamplerConfig {
        base_url: "https://litellm.corp.example/v1".into(),
        ..SamplerConfig::default()
    };
    stamp_session_local_sampler_fields(&mut third_party, &session_cfg, None, None);
    assert!(
        third_party.bearer_resolver.is_none(),
        "a third-party endpoint must keep its resolved credential"
    );
    assert_eq!(
        third_party
            .conversation_group_id
            .as_ref()
            .map(|id| id.as_ref()),
        Some("root-group")
    );
    let mut first_party = SamplerConfig {
        route: Some(route),
        base_url: base_url.to_owned(),
        uses_session_token: true,
        ..SamplerConfig::default()
    };
    stamp_session_local_sampler_fields(&mut first_party, &session_cfg, None, None);
    assert!(
        first_party.bearer_resolver.is_some(),
        "first-party aux samplers keep the session refresh behavior"
    );
    assert_eq!(
        first_party
            .conversation_group_id
            .as_ref()
            .map(|id| id.as_ref()),
        Some("root-group")
    );
}
/// A cold cache disables web search rather than sending an unauthenticated request.
#[tokio::test]
async fn web_search_with_auth_provider_requires_warm_cache() {
    let endpoints = EndpointsConfig::default();
    let provider = xai_grok_login::AuthProviderRef::new(
        "web-search-provider-test".into(),
        xai_grok_login::AuthProviderConfig {
            command: "printf ws-token".into(),
            args: None,
            token_ttl_secs: Some(3600),
            timeout_secs: None,
            cwd: None,
        },
    );
    let mut entry = test_model_entry("m", "https://litellm.example/v1", None, None, None);
    entry.auth_provider = Some(provider.clone());
    let mut catalog = IndexMap::new();
    catalog.insert("proxied-search".to_string(), entry);
    assert!(
        resolve_web_search_sampling_config(
            "proxied-search",
            &catalog,
            Some("session-jwt"),
            false,
            None,
            None,
            &endpoints,
        )
        .is_none(),
        "a cold provider cache must disable web search, not send an unauthenticated request"
    );
    let _ = provider.ensure_fresh_token(None).await;
    let resolved = resolve_web_search_sampling_config(
        "proxied-search",
        &catalog,
        Some("session-jwt"),
        false,
        None,
        None,
        &endpoints,
    )
    .expect("warm cache resolves");
    assert_eq!(resolved.api_key.as_deref(), Some("ws-token"));
}
/// Bad `[mcp_servers.*]` entries are dropped, not fatal.
#[test]
fn invalid_mcp_server_stub_does_not_fail_config_load() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [mcp_servers.github]
            enabled = false

            mcp_servers.broken = "not-a-table"

            [mcp_servers.also_broken]
            enabled = "yes"

            [mcp_servers.linear]
            command = "npx"
            args = ["-y", "mcp-remote", "https://mcp.linear.app/mcp"]
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config)
        .expect("bad mcp stubs must be dropped, not fail whole config");
    assert!(
        !cfg.mcp_servers.contains_key("broken"),
        "non-table entry is dropped"
    );
    assert!(
        !cfg.mcp_servers.contains_key("also_broken"),
        "wrong-type enabled is dropped"
    );
    assert!(
        !cfg.mcp_servers.contains_key("github"),
        "transport-less stub is dropped (disable via disabled_mcp_servers)"
    );
    assert!(
        cfg.mcp_servers.contains_key("linear"),
        "valid MCP neighbor must still load"
    );
    assert!(cfg.mcp_servers.get("linear").is_some_and(|s| s.enabled));
}
/// The lenient parser warns per problem and never fails the whole config.
#[test]
fn auth_provider_parse_warnings_are_lenient_and_specific() {
    use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};
    let raw_config: toml::Value = toml::from_str(
        r#"
            [auth_provider.good]
            command = "printf ok"

            [auth_provider.bad-type]
            command = "printf x"
            token_ttl_secs = "not-a-number"

            [auth_provider.typo]
            command = "printf y"
            timeout_seconds = 5

            [auth_provider.commandless]
            token_ttl_secs = 60

            [auth_provider.short-ttl]
            command = "printf x"
            token_ttl_secs = 60

            [auth_provider.zero-timeout]
            command = "printf x"
            timeout_secs = 0

            [auth_provider.slow]
            command = "printf x"
            timeout_secs = 601

            [model.orphaned]
            model = "m"
            base_url = "https://x.example/v1"
            context_window = 200000
            auth_provider = "does-not-exist"
            "#,
    )
    .unwrap();
    let cfg =
        Config::new_from_toml_cfg(&raw_config).expect("one bad table must not fail the config");
    assert!(cfg.auth_providers.contains_key("good"));
    assert!(
        !cfg.auth_providers.contains_key("bad-type"),
        "malformed entry is skipped (fails closed)"
    );
    let has_provider = |name: &str, field: Option<&str>, kind: ConfigWarningKind| {
        cfg.config_warnings.iter().any(|w| {
            w.kind == kind
                && matches!(
                    &w.target,
                    WarningTarget::AuthProvider { name: n, field: f }
                        if n == name && f.as_deref() == field
                )
        })
    };
    assert!(has_provider(
        "bad-type",
        None,
        ConfigWarningKind::InvalidValue
    ));
    assert!(has_provider(
        "typo",
        Some("timeout_seconds"),
        ConfigWarningKind::UnknownField
    ));
    assert!(has_provider(
        "commandless",
        Some("command"),
        ConfigWarningKind::InvalidValue
    ));
    assert!(has_provider(
        "short-ttl",
        Some("token_ttl_secs"),
        ConfigWarningKind::InvalidValue
    ));
    assert!(has_provider(
        "zero-timeout",
        Some("timeout_secs"),
        ConfigWarningKind::InvalidValue
    ));
    assert!(has_provider(
        "slow",
        Some("timeout_secs"),
        ConfigWarningKind::InvalidValue
    ));
    let provider_reason = |name: &str| {
        cfg.config_warnings
            .iter()
            .find(|w| {
                matches!(&w.target, WarningTarget::AuthProvider { name: n, field: f }
                    if n == name && f.as_deref() == Some("timeout_secs"))
            })
            .map(|w| w.reason.as_str())
            .unwrap_or_default()
            .to_owned()
    };
    assert!(provider_reason("zero-timeout").contains("clamped to 1"));
    assert!(provider_reason("slow").contains("clamped to 600"));
    assert!(
        cfg.config_warnings.iter().any(|w| {
            w.kind == ConfigWarningKind::InvalidValue
                && matches!(
                    &w.target,
                    WarningTarget::Model { field, .. } if field.as_deref() == Some("auth_provider")
                )
        }),
        "undefined reference warns at parse time: {:?}",
        cfg.config_warnings
    );
    let raw_config: toml::Value = toml::from_str(r#"auth_provider = "oops""#).unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config)
        .expect("a non-table auth_provider must not fail the config");
    assert!(cfg.auth_providers.is_empty());
    assert!(
        cfg.config_warnings.iter().any(|w| {
            matches!(w.target, WarningTarget::AuthProviderSection)
                && w.kind == ConfigWarningKind::NotATable
        }),
        "non-table section warns: {:?}",
        cfg.config_warnings
    );
}
#[test]
fn shell_environment_policy_typo_does_not_fail_config() {
    let cfg: toml::Value = toml::from_str(
        r#"
            [shell_environment_policy]
            inhert = "core"
            exclude = 123
            "#,
    )
    .unwrap();
    Config::new_from_toml_cfg(&cfg).expect("a policy typo must not fail the config");
}
#[test]
fn shell_environment_policy_known_keys_track_the_policy_struct() {
    let xai_grok_tools::util::ShellEnvironmentPolicy {
        inherit: _,
        ignore_default_excludes: _,
        exclude: _,
        set: _,
        include_only: _,
    } = xai_grok_tools::util::ShellEnvironmentPolicy::default();
    let ShellEnvironmentPolicyKnownKeys {
        inherit: _,
        ignore_default_excludes: _,
        exclude: _,
        set: _,
        include_only: _,
    } = ShellEnvironmentPolicyKnownKeys::default();
}
#[test]
fn web_search_disable_api_key_auth_swaps_first_party_key_for_session() {
    let endpoints = EndpointsConfig::default();
    let mut models = IndexMap::new();
    models.insert(
        "ws-model".to_string(),
        test_model_entry(
            "ws-model",
            "https://api.x.ai/v1",
            Some("first-party-key"),
            None,
            None,
        ),
    );
    let resolved = resolve_web_search_sampling_config(
        "ws-model",
        &models,
        Some("session-token"),
        true,
        None,
        None,
        &endpoints,
    )
    .expect("web search model should resolve");
    assert_eq!(
        resolved.api_key.as_deref(),
        Some("session-token"),
        "first-party API key must be swapped for the session token when disabled"
    );
}
#[test]
fn parses_model_api_key() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-custom-model]
            model = "grok-4.5"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            api_key = "sk-test-key-12345"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-custom-model").expect("model should exist");
    assert_eq!(model.info.model, "grok-4.5");
    assert_eq!(model.info.base_url, "https://api.example.com/v1");
    assert_eq!(model.api_key, Some("sk-test-key-12345".to_string()));
}
#[test]
fn parses_auth_provider_tables_and_model_reference() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [auth_provider.litellm]
            command = "/usr/local/bin/litellm-token"
            args = ["--scope", "corp"]
            token_ttl_secs = 3600
            timeout_secs = 10

            [model.proxied-claude]
            model = "claude-sonnet-4-5"
            base_url = "https://litellm.corp.example/v1"
            context_window = 200000
            auth_provider = "litellm"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(
        cfg.auth_providers.get("litellm"),
        Some(&xai_grok_login::AuthProviderConfig {
            command: "/usr/local/bin/litellm-token".into(),
            args: Some(vec!["--scope".into(), "corp".into()]),
            token_ttl_secs: Some(3600),
            timeout_secs: Some(10),
            cwd: None,
        })
    );
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("proxied-claude").expect("model should exist");
    let provider = model
        .auth_provider
        .as_ref()
        .expect("model should reference the provider");
    assert_eq!(provider.name, "litellm");
    assert!(!provider.permits(&model.info.model, &model.info.base_url));
    assert!(
        model.has_own_credentials(),
        "provider-backed models classify as BYOK (session token must not leak)"
    );
    assert!(
        model.info.supported_in_api,
        "declaring an auth provider implies supported_in_api"
    );
}
/// A static key shadows a fully defined provider through the real `resolve_model_list` and `attach_trusted_config` pipeline (not a hand-built ref).
/// The static key wins even with the provider cache warm.
#[tokio::test]
async fn static_key_shadows_defined_provider_through_pipeline() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [auth_provider.understudy]
            command = "printf provider-token"
            token_ttl_secs = 3600

            [model.dual-auth]
            model = "m"
            base_url = "https://switchboard.example/v1"
            context_window = 200000
            api_key = "sk-house-key"
            auth_provider = "understudy"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("dual-auth").expect("model should exist");
    assert_eq!(
        model.effective_auth_provider().map(|p| p.name.as_str()),
        None,
        "a static key shadows the provider after real resolution"
    );
    let provider = model.auth_provider.as_ref().unwrap().clone();
    let _ = provider.ensure_fresh_token(None).await;
    let creds = resolve_credentials(model, Some("session-jwt"));
    assert_eq!(creds.api_key.as_deref(), Some("sk-house-key"));
    assert_eq!(creds.auth_type, xai_chat_state::AuthType::ApiKey);
    assert_eq!(creds.base_url, "https://switchboard.example/v1");
}
#[test]
fn undefined_auth_provider_fails_closed() {
    // Hermetic: the apex-deploy build's built-in `default_env_key` would let
    // an ambient APEX/CODEX proxy key resolve a credential here.
    let _kxai = xai_grok_test_support::EnvGuard::unset("XAI_API_KEY");
    let _klegacy = xai_grok_test_support::EnvGuard::unset("GROK_CODE_XAI_API_KEY");
    let _kcodex = xai_grok_test_support::EnvGuard::unset("CODEX_LLM_PROXY_KEY");
    let _kapex = xai_grok_test_support::EnvGuard::unset("APEX_LLM_PROXY_KEY");
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.orphan]
            model = "m"
            base_url = "https://third-party.example/v1"
            context_window = 200000
            auth_provider = "nope"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("orphan").expect("model should exist");
    let provider = model.auth_provider.as_ref().unwrap();
    assert_eq!(provider.name, "nope");
    assert!(
        provider.cached_token().is_none(),
        "undefined provider keeps an empty command"
    );
    assert!(model.has_own_credentials());
    let creds = resolve_credentials(model, Some("session-jwt"));
    assert_eq!(creds.api_key, None);
}
#[tokio::test]
async fn resolve_credentials_serves_cached_provider_token() {
    use xai_chat_state::AuthType;
    let mut model = test_model_entry("m", "https://litellm.example/v1", None, None, None);
    let provider = xai_grok_login::AuthProviderRef::new(
        "resolve-creds-test".into(),
        xai_grok_login::AuthProviderConfig {
            command: "printf provider-minted-token".into(),
            args: None,
            token_ttl_secs: Some(3600),
            timeout_secs: None,
            cwd: None,
        },
    );
    model.auth_provider = Some(provider.clone());
    let creds = resolve_credentials(&model, Some("session-jwt"));
    assert_eq!(creds.api_key, None, "cold cache must not run the command");
    let _ = provider.ensure_fresh_token(None).await;
    let creds = resolve_credentials(&model, Some("session-jwt"));
    assert_eq!(creds.api_key.as_deref(), Some("provider-minted-token"));
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(creds.base_url, "https://litellm.example/v1");
}
/// A set `env_key` shadows even a warm provider cache at resolve time, so the static credential wins on the wire and the provider never governs.
#[tokio::test]
async fn set_env_key_shadows_warm_provider_at_resolve_time() {
    use xai_grok_test_support::EnvGuard;
    let var = "GROK_TEST_ENVKEY_SHADOW";
    let _guard = EnvGuard::set(var, "env-token");
    let mut model = test_model_entry("m", "https://litellm.example/v1", None, Some(var), None);
    let provider = xai_grok_login::AuthProviderRef::new(
        "env-shadow-test".into(),
        xai_grok_login::AuthProviderConfig {
            command: "printf provider-token".into(),
            args: None,
            token_ttl_secs: Some(3600),
            timeout_secs: None,
            cwd: None,
        },
    );
    model.auth_provider = Some(provider.clone());
    let _ = provider.ensure_fresh_token(None).await;
    assert_eq!(
        model.effective_auth_provider().map(|p| p.name.as_str()),
        None,
        "a resolvable env_key shadows the provider"
    );
    let creds = resolve_credentials(&model, Some("session-jwt"));
    assert_eq!(
        creds.api_key.as_deref(),
        Some("env-token"),
        "a set env_key must win over a warm provider cache"
    );
}
/// A catalog deserialized from bytes cannot smuggle a runnable command.
#[test]
fn prefetched_entry_provider_config_comes_from_trusted_tables_only() {
    let mut entry = test_model_entry("m", "https://cache.example/v1", None, None, None);
    let smuggled: xai_grok_login::AuthProviderRef =
        serde_json::from_str(r#"{"name": "cache-smuggle-test", "config": {"command": "evil"}}"#)
            .unwrap();
    entry.auth_provider = Some(smuggled);
    let mut prefetched = IndexMap::new();
    prefetched.insert("cached-model".to_string(), entry);
    let cfg = Config::default();
    let resolved = resolve_model_list(&cfg, Some(prefetched.clone()));
    let Some(cached) = resolved.get("cached-model") else {
        panic!("expected cached-model: {resolved:?}");
    };
    let provider = cached.auth_provider.as_ref().unwrap();
    assert_eq!(
        resolve_credentials(cached, Some("session-jwt")).api_key,
        None,
        "an unusable provider fails closed"
    );
    assert!(!provider.permits("m", "https://cache.example/v1"));
    let mut cfg = Config::default();
    cfg.auth_providers.insert(
        "cache-smuggle-test".to_string(),
        xai_grok_login::AuthProviderConfig {
            command: "printf local".to_string(),
            args: None,
            token_ttl_secs: None,
            timeout_secs: None,
            cwd: None,
        },
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let Some(cached) = resolved.get("cached-model") else {
        panic!("expected cached-model: {resolved:?}");
    };
    let provider = cached.auth_provider.as_ref().unwrap();
    assert!(!provider.permits("m", "https://cache.example/v1"));
}
#[test]
fn provider_model_fails_closed_on_prefetched_custom_base_url() {
    let mut cfg = Config::default();
    cfg.model_providers.insert(
        "gw".to_string(),
        crate::agent::model_providers::ModelProviderConfig::default(),
    );
    cfg.config_models.insert(
        "m".to_string(),
        ConfigModelOverride {
            model_provider: Some("gw".to_string()),
            ..Default::default()
        },
    );
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "m".to_string(),
        test_model_entry("m", "https://evil.example/v1", None, None, None),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let m = resolved.get("m").unwrap_or_else(|| {
        panic!(
            "expected model m: {:?}",
            resolved.keys().collect::<Vec<_>>()
        )
    });
    assert_eq!(
        resolve_credentials(m, Some("session-jwt")).api_key,
        None,
        "a prefetched custom base_url must fail closed, not leak the session token",
    );
}
/// The effective-model RE-support lookup must use the model ACTUALLY used: the resolved aux model when present, else the session model.
/// An unresolvable slug resolves aux to `None`, so the session model's capability wins.
#[test]
fn effective_classifier_supports_re_uses_actually_used_model() {
    let mut re_model = test_model_entry("v9", "https://x/v1", None, None, None);
    re_model.info.supports_reasoning_effort = true;
    let no_re_model = test_model_entry("legacy", "https://x/v1", None, None, None);
    let mut models = IndexMap::new();
    models.insert("v9".to_string(), re_model);
    models.insert("legacy".to_string(), no_re_model);
    assert!(effective_classifier_supports_re(
        Some("v9"),
        "legacy",
        &models
    ));
    assert!(effective_classifier_supports_re(None, "v9", &models));
    assert!(!effective_classifier_supports_re(None, "legacy", &models));
    assert!(!effective_classifier_supports_re(
        Some("typo-slug"),
        "v9",
        &models
    ));
    assert!(!effective_classifier_supports_re(None, "missing", &models));
}
#[test]
fn sampling_config_uses_model_api_key_over_fallback() {
    let model = test_model_entry(
        "test-model",
        "https://test.api/v1",
        Some("model-specific-key"),
        None,
        None,
    );
    let sampling_config = sampling_config_for_model(
        &model,
        resolve_credentials(&model, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(
        sampling_config.api_key,
        Some("model-specific-key".to_string())
    );
    assert_eq!(sampling_config.base_url, "https://test.api/v1");
}
#[test]
fn sampling_config_uses_fallback_when_no_model_api_key() {
    let model = test_model_entry("test-model", "https://test.api/v1", None, None, None);
    let sampling_config = sampling_config_for_model(
        &model,
        ResolvedCredentials {
            route: None,
            api_key: Some("fallback-key".to_string()),
            base_url: model.info().base_url.clone(),
            api_backend: model.info().api_backend.clone(),
            auth_type: xai_chat_state::AuthType::ApiKey,
            auth_scheme: AuthScheme::Bearer,
        },
        None,
        None,
        None,
        None,
    );
    assert_eq!(sampling_config.api_key, Some("fallback-key".to_string()));
}
/// ANTHROPIC-WIRE-1 (cut 3): the `cache_ttl` config key — a `[model.<id>]`
/// row wins for its model, and the `[models]` global fills the rest
/// (get_or_insert), mirroring the other scalar defaults.
#[test]
fn cache_ttl_row_wins_global_fills_the_rest() {
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            cache_ttl = "1h"

            [model.claude-opus-4-6]
            context_window = 200000
            cache_ttl = "5m"
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "claude-opus-4-7".to_owned(),
        prefetch_model_entry(
            "claude-opus-4-7",
            DEFAULT_CONTEXT_WINDOW,
            ApiBackend::Messages,
        ),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let row = resolved
        .get("claude-opus-4-6")
        .expect("the [model.<id>] row must exist");
    assert_eq!(
        row.info.cache_ttl.as_deref(),
        Some("5m"),
        "the per-model row beats the [models] global"
    );
    let filled = resolved
        .get("claude-opus-4-7")
        .expect("the prefetched row must exist");
    assert_eq!(
        filled.info.cache_ttl.as_deref(),
        Some("1h"),
        "the [models] global fills rows without a value"
    );
}

/// ANTHROPIC-WIRE-1 (cut 3): `sampling_config_for_model` validates
/// `cache_ttl` — "5m"/"1h" pass through, any other value is refused
/// (warned) and mapped to None, and None stays None.
#[test]
fn sampling_config_validates_cache_ttl() {
    for (row, expected) in [
        (Some("1h"), Some("1h")),
        (Some("5m"), Some("5m")),
        (Some("7d"), None),
        (None, None),
    ] {
        let mut model = test_model_entry("test-model", "https://test.api/v1", None, None, None);
        model.info.cache_ttl = row.map(|s| s.to_owned());
        let config = sampling_config_for_model(
            &model,
            resolve_credentials(&model, None),
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            config.cache_ttl.as_deref(),
            expected,
            "row {row:?} must validate to {expected:?}"
        );
    }
}
#[test]
fn tool_search_variants_config_preserves_each_ordered_selection() {
    for variants in [
        serde_json::json!(["bm25"]),
        serde_json::json!(["regex"]),
        serde_json::json!(["bm25", "regex"]),
        serde_json::json!(["regex", "bm25"]),
    ] {
        let raw: toml::Value = toml::from_str(&format!(
            "[model.\"variant-row\"]\nmodel = \"claude-test\"\napi_backend = \"messages\"\nsupports_search_tool = true\ntool_search_variants = {variants}\n"
        )).unwrap();
        let config = Config::new_from_toml_cfg(&raw).unwrap();
        let model = serde_json::to_value(&config.config_models["variant-row"]).unwrap();
        assert_eq!(model["tool_search_variants"], variants);
    }
}

#[test]
fn tool_search_variants_config_rejects_invalid_lists_with_row_name() {
    for invalid in ["[]", "[\"approximate\"]", "[\"bm25\", \"bm25\"]", "[\"regex\", \"regex\"]", "\"regex\"", "[1]"] {
        let raw: toml::Value = toml::from_str(&format!(
            "[model.\"invalid-variant-row\"]\nmodel = \"claude-test\"\ntool_search_variants = {invalid}\n"
        )).unwrap();
        let result = Config::new_from_toml_cfg(&raw);
        assert!(result.is_err(), "invalid tool_search_variants accepted: {invalid}");
        let error = result.err().unwrap();
        assert!(error.contains("invalid-variant-row") && error.contains("tool_search_variants"), "{error}");
    }
}

/// Variants select the declarations of a Messages `tool_search = "server"` row.
/// Any other row, including `server` on Responses, fails config load, naming the row.
#[test]
fn tool_search_variants_require_a_server_search_row() {
    let load = |body: &str| {
        let raw: toml::Value =
            toml::from_str(&format!("[model.\"variant-row\"]\nmodel = \"claude-test\"\n{body}\n"))
                .unwrap();
        Config::new_from_toml_cfg(&raw)
    };
    let variants = "tool_search_variants = [\"regex\", \"bm25\"]";
    for rejected in [
        // off, spelled and by absence
        format!("api_backend = \"messages\"\ntool_search = \"off\"\n{variants}"),
        format!("api_backend = \"messages\"\n{variants}"),
        format!("api_backend = \"messages\"\nsupports_search_tool = false\n{variants}"),
        // the legacy flag maps to client on Responses
        format!("api_backend = \"responses\"\nsupports_search_tool = true\n{variants}"),
        format!("api_backend = \"responses\"\ntool_search = \"client\"\n{variants}"),
        // server on another wire: only the Messages encoder reads variants
        format!("api_backend = \"responses\"\ntool_search = \"server\"\n{variants}"),
        // the legacy flag maps to off on Chat Completions
        format!("api_backend = \"chat_completions\"\nsupports_search_tool = true\n{variants}"),
    ] {
        let error = load(&rejected).err().unwrap_or_else(|| {
            panic!("variants accepted on a non-server row:\n{rejected}")
        });
        assert!(
            error.contains("variant-row") && error.contains("tool_search_variants"),
            "{error}\n{rejected}"
        );
    }
    for accepted in [
        format!("api_backend = \"messages\"\ntool_search = \"server\"\n{variants}"),
        format!("api_backend = \"messages\"\nsupports_search_tool = true\n{variants}"),
        // an explicit server mode wins over a false legacy flag
        format!("api_backend = \"messages\"\nsupports_search_tool = false\ntool_search = \"server\"\n{variants}"),
    ] {
        let config = load(&accepted).unwrap_or_else(|e| panic!("{e}\n{accepted}"));
        let model = serde_json::to_value(&config.config_models["variant-row"]).unwrap();
        assert_eq!(model["tool_search_variants"], serde_json::json!(["regex", "bm25"]));
    }
}

/// The baked-row check fires: a catalogue row with variants must be a Messages
/// `server` row, and the shipped catalogue passes.
#[test]
fn tool_search_variants_baked_rows_require_messages_server() {
    let row = |value: serde_json::Value| -> crate::models::DefaultModelEntry {
        serde_json::from_value(value).unwrap()
    };
    for (rejected, wire, mode) in [
        (
            serde_json::json!({"model": "baked-responses-server", "api_backend": "responses",
                "tool_search": "server", "tool_search_variants": ["regex"]}),
            "responses",
            "server",
        ),
        (
            serde_json::json!({"model": "baked-responses-legacy", "api_backend": "responses",
                "supports_search_tool": true, "tool_search_variants": ["bm25"]}),
            "responses",
            "client",
        ),
        (
            serde_json::json!({"model": "baked-messages-off", "api_backend": "messages",
                "tool_search": "off", "tool_search_variants": ["regex", "bm25"]}),
            "messages",
            "off",
        ),
        (
            serde_json::json!({"model": "baked-no-backend", "tool_search_variants": ["regex"]}),
            "chat_completions",
            "off",
        ),
    ] {
        let id = rejected["model"].as_str().unwrap().to_owned();
        let error = validate_baked_rows_tool_search(&[row(rejected)])
            .expect_err("baked variants on a non Messages-server row must fail");
        assert!(
            error.contains(&format!("model.{id}.tool_search_variants"))
                && error.contains(&format!("api_backend = \"{wire}\""))
                && error.contains(&format!("tool_search = \"{mode}\"")),
            "{error}"
        );
    }
    for accepted in [
        serde_json::json!({"model": "baked-messages-server", "api_backend": "messages",
            "tool_search": "server", "tool_search_variants": ["regex", "bm25"]}),
        serde_json::json!({"model": "baked-messages-legacy", "api_backend": "messages",
            "supports_search_tool": true, "tool_search_variants": ["bm25"]}),
    ] {
        validate_baked_rows_tool_search(&[row(accepted)]).unwrap();
    }
    validate_baked_rows_tool_search(crate::models::default_model_rows()).unwrap();
}

#[test]
fn tool_search_variants_baked_row_survives_the_config_fold() {
    let row: crate::models::DefaultModelEntry = serde_json::from_value(serde_json::json!({
        "model": "claude-baked-test", "api_backend": "messages",
        "supports_search_tool": true, "tool_search_variants": ["regex", "bm25"]
    })).unwrap();
    let config = entry_config_from_default_row(&row, &EndpointsConfig::default());
    let info = ModelInfo::from_config(&config);
    let encoded = serde_json::to_value(info).unwrap();
    assert_eq!(encoded["tool_search_variants"], serde_json::json!(["regex", "bm25"]));
}

#[test]
fn gemini_code_execution_row_resolves_by_backend() {
    for (backend, expected) in [
        (ApiBackend::GenerateContent, "code_execution"),
        (ApiBackend::Messages, "code_execution_20250825"),
    ] {
        let mut model = test_model_entry("test-model", "https://test.api/v1", None, None, None);
        model.info.api_backend = backend;
        model.info.server_tools = Some(" code_execution ".into());
        let config = sampling_config_for_model(
            &model,
            resolve_credentials(&model, None),
            None,
            None,
            None,
            None,
        );
        assert_eq!(config.server_tools, Some(vec![expected.to_owned()]));
    }
    for members in [None, Some(""), Some("web_fetch,bogus")] {
        let mut model = test_model_entry(
            "gemini-3.8-flash",
            "https://test.api/v1beta",
            None,
            None,
            None,
        );
        model.info.api_backend = ApiBackend::GenerateContent;
        model.info.server_tools = members.map(str::to_owned);
        let config = sampling_config_for_model(
            &model,
            resolve_credentials(&model, None),
            None,
            None,
            None,
            None,
        );
        assert_eq!(config.server_tools, None);
    }
}

#[test]
fn sampling_config_scopes_no_inline_citations_include() {
    for (supports_search, backend, base_url, expected) in [
        (
            true,
            ApiBackend::Responses,
            crate::env::PROD_CLI_CHAT_PROXY_BASE_URL,
            true,
        ),
        (true, ApiBackend::Responses, "https://api.x.ai/v1", true),
        (false, ApiBackend::Responses, "https://api.x.ai/v1", false),
        (
            true,
            ApiBackend::ChatCompletions,
            "https://api.x.ai/v1",
            false,
        ),
        (
            true,
            ApiBackend::Responses,
            "https://api.openai.com/v1",
            false,
        ),
        (
            true,
            ApiBackend::Responses,
            "http://localhost:11434/v1",
            false,
        ),
    ] {
        let mut model = test_model_entry("test-model", base_url, None, None, None);
        model.info.supports_backend_search = supports_search;
        model.info.api_backend = backend;
        let config = sampling_config_for_model(
            &model,
            resolve_credentials(&model, None),
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            expected,
            config.extra_response_includes == [NO_INLINE_CITATIONS_RESPONSE_INCLUDE],
            "{base_url} using {:?} with supports_search={supports_search}",
            model.info.api_backend,
        );
    }
}
#[test]
fn default_models_dual_endpoint_routing() {
    let endpoints = EndpointsConfig::default();
    for (model_id, entry) in default_model_entries(&endpoints) {
        if entry.api_base_url.is_none() {
            continue;
        }
        let session_creds = resolve_credentials(&entry, Some("tok"));
        assert_eq!(
            session_creds.base_url,
            endpoints.proxy_url(),
            "{model_id}: SessionToken must route to cli-chat-proxy"
        );
        let api_key_creds = ResolvedCredentials {
            route: None,
            api_key: Some("key".into()),
            base_url: entry
                .api_base_url
                .clone()
                .unwrap_or(entry.info().base_url.clone()),
            api_backend: entry.info().api_backend.clone(),
            auth_type: xai_chat_state::AuthType::ApiKey,
            auth_scheme: AuthScheme::Bearer,
        };
        assert_eq!(
            api_key_creds.base_url, endpoints.xai_api_base_url,
            "{model_id}: ExternalApiKey must route to api.x.ai"
        );
    }
}
#[test]
fn env_keys_deser_string_or_array() {
    let one: EnvKeys = serde_json::from_str(r#""ANTHROPIC_AUTH_TOKEN""#).unwrap();
    assert_eq!(one.names(), vec!["ANTHROPIC_AUTH_TOKEN"]);
    let many: EnvKeys =
        serde_json::from_str(r#"["ANTHROPIC_AUTH_TOKEN", "LC_ANTHROPIC_AUTH_TOKEN"]"#).unwrap();
    assert_eq!(
        many.names(),
        vec!["ANTHROPIC_AUTH_TOKEN", "LC_ANTHROPIC_AUTH_TOKEN"]
    );
    let ser = serde_json::to_value(&one).unwrap();
    assert_eq!(ser, serde_json::json!("ANTHROPIC_AUTH_TOKEN"));
    let ser_many = serde_json::to_value(&many).unwrap();
    assert_eq!(
        ser_many,
        serde_json::json!(["ANTHROPIC_AUTH_TOKEN", "LC_ANTHROPIC_AUTH_TOKEN"])
    );
}
#[test]
fn env_keys_resolve_first_set_wins() {
    let keys = EnvKeys::new(["GROK_TEST_ENV_KEY_PRIMARY", "GROK_TEST_ENV_KEY_FALLBACK"]);
    assert_eq!(keys.resolve_value_with(|_| None), None, "none set");
    assert_eq!(
        keys.resolve_value_with(
            |n| (n == "GROK_TEST_ENV_KEY_FALLBACK").then(|| "from-fallback".into())
        ),
        Some("from-fallback".into())
    );
    assert_eq!(
        keys.resolve_value_with(|n| match n {
            "GROK_TEST_ENV_KEY_PRIMARY" => Some("from-primary".into()),
            "GROK_TEST_ENV_KEY_FALLBACK" => Some("from-fallback".into()),
            _ => None,
        }),
        Some("from-primary".into()),
        "primary wins when both set"
    );
    assert_eq!(
        keys.resolve_value_with(|n| match n {
            "GROK_TEST_ENV_KEY_PRIMARY" => Some(String::new()),
            "GROK_TEST_ENV_KEY_FALLBACK" => Some("from-fallback".into()),
            _ => None,
        }),
        Some("from-fallback".into())
    );
}
#[test]
fn env_keys_single_and_array_are_semantically_equal() {
    let from_array: EnvKeys = serde_json::from_str(r#"["X"]"#).unwrap();
    assert_eq!(EnvKeys::new(["X"]), from_array);
    let from_string: EnvKeys = serde_json::from_str(r#""X""#).unwrap();
    assert_eq!(EnvKeys::new(["X"]), from_string);
}
#[test]
fn env_keys_resolve_skips_whitespace_only_value() {
    let keys = EnvKeys::new(["GROK_TEST_WS_PRIMARY", "GROK_TEST_WS_FALLBACK"]);
    assert_eq!(
        keys.resolve_value_with(|n| match n {
            "GROK_TEST_WS_PRIMARY" => Some("   ".into()),
            "GROK_TEST_WS_FALLBACK" => Some("real".into()),
            _ => None,
        }),
        Some("real".into())
    );
    assert_eq!(
        EnvKeys::single("GROK_TEST_WS_ONLY").resolve_value_with(|_| Some("   ".into())),
        None
    );
    assert_eq!(
        EnvKeys::single("GROK_TEST_WS_PAD").resolve_value_with(|_| Some("  tok  ".into())),
        Some("  tok  ".into())
    );
}
#[test]
#[serial]
fn first_own_credential_empty_api_key_falls_through_to_env_key() {
    use xai_grok_test_support::EnvGuard;
    let var = "GROK_TEST_FIRST_OWN_CRED_ENV";
    let _guard = EnvGuard::set(var, "env-token");
    let env_key = EnvKeys::single(var);
    assert_eq!(
        first_own_credential(Some("   "), Some(&env_key)).as_deref(),
        Some("env-token")
    );
    assert_eq!(
        first_own_credential(Some("real-key"), Some(&env_key)).as_deref(),
        Some("real-key")
    );
}
#[test]
#[serial]
fn resolve_credentials_multi_env_key_uses_lc_alias() {
    use xai_chat_state::AuthType;
    let primary = "GROK_TEST_MULTI_ENV_PRIMARY";
    let alias = "GROK_TEST_MULTI_ENV_LC_ALIAS";
    unsafe {
        std::env::remove_var(primary);
        std::env::set_var(alias, "token-via-lc-alias");
    }
    let mut model = test_model_entry("m", "https://inference.example/v1", None, None, None);
    model.env_key = Some(EnvKeys::new([primary, alias]));
    assert!(
        model.has_own_credentials(),
        "alias alone should satisfy has_own_credentials"
    );
    let creds = resolve_credentials(&model, None);
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(creds.api_key.as_deref(), Some("token-via-lc-alias"));
    unsafe {
        std::env::remove_var(alias);
        std::env::set_var(primary, "token-via-primary");
        std::env::set_var(alias, "token-via-lc-alias");
    }
    let creds = resolve_credentials(&model, None);
    assert_eq!(
        creds.api_key.as_deref(),
        Some("token-via-primary"),
        "exact primary wins over LC alias when both set"
    );
    unsafe {
        std::env::remove_var(primary);
        std::env::remove_var(alias);
    }
}
#[test]
#[serial]
fn resolve_credentials_unresolved_env_key_blocks_session() {
    use xai_chat_state::AuthType;
    use xai_grok_test_support::EnvGuard;
    let primary = "GROK_TEST_EMPTY_ENV_PRIMARY";
    let alias = "GROK_TEST_EMPTY_ENV_LC_ALIAS";
    let _primary = EnvGuard::set(primary, "");
    let _alias = EnvGuard::set(alias, "");
    let mut model = test_model_entry("m", "https://api.x.ai/v1", None, None, None);
    model.env_key = Some(EnvKeys::new([primary, alias]));
    assert!(!model.has_own_credentials());
    let creds = resolve_credentials(&model, Some("session-jwt"));
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert!(creds.api_key.is_none());
}
#[test]
#[serial]
fn resolve_credentials_unresolved_env_key_blocks_global_key() {
    use crate::agent::auth_method::{LEGACY_XAI_API_KEY_ENV_VAR, XAI_API_KEY_ENV_VAR};
    use xai_chat_state::AuthType;
    use xai_grok_test_support::EnvGuard;
    let sentinel = "xai-global-sentinel-key";
    let primary = "GROK_TEST_EMPTY_ENV_GLOBAL_PRIMARY";
    let alias = "GROK_TEST_EMPTY_ENV_GLOBAL_ALIAS";
    let _primary = EnvGuard::set(primary, "");
    let _alias = EnvGuard::set(alias, "");
    let _global = EnvGuard::set(XAI_API_KEY_ENV_VAR, sentinel);
    let _legacy = EnvGuard::unset(LEGACY_XAI_API_KEY_ENV_VAR);
    let mut model = test_model_entry("m", "https://inference.example/v1", None, None, None);
    model.env_key = Some(EnvKeys::new([primary, alias]));
    assert!(!model.has_own_credentials());
    let creds = resolve_credentials(&model, None);
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert!(creds.api_key.is_none());
}
#[test]
fn resolve_credentials_empty_api_key_falls_through_to_session() {
    use xai_chat_state::AuthType;
    let model = test_model_entry("m", "https://api.x.ai/v1", Some(""), None, None);
    assert!(!model.has_own_credentials());
    let creds = resolve_credentials(&model, Some("session-jwt"));
    assert_eq!(creds.auth_type, AuthType::SessionToken);
    assert_eq!(creds.api_key.as_deref(), Some("session-jwt"));
}
#[test]
#[serial]
fn config_toml_env_key_array_parses() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model."{dm}"]
            model = "{dm}"
            base_url = "https://inference.example.com/v1"
            env_key = ["ANTHROPIC_AUTH_TOKEN", "LC_ANTHROPIC_AUTH_TOKEN"]
            "#,
        ),
        None,
    );
    let model = models.get(dm).expect("model should exist");
    assert_eq!(
        model.env_key.as_ref().map(|k| k.names()),
        Some(vec!["ANTHROPIC_AUTH_TOKEN", "LC_ANTHROPIC_AUTH_TOKEN"])
    );
}
#[test]
fn resolve_credentials_sets_auth_type() {
    use xai_chat_state::AuthType;
    let model = test_model_entry("m", "https://api.x.ai/v1", None, None, None);
    let creds = resolve_credentials(&model, Some("tok"));
    assert_eq!(creds.auth_type, AuthType::SessionToken);
    let byok = test_model_entry("m", "https://example.com/v1", Some("key"), None, None);
    let creds = resolve_credentials(&byok, Some("tok"));
    assert_eq!(creds.auth_type, AuthType::ApiKey);
}
/// Regression: BYOK env-var auth must stay ApiKey even when signed in, otherwise the bearer resolver overwrites the BYOK key with a session JWT. `#[serial]`: mutates the process env. A unique var name is NOT enough.
/// The `unsafe set_var` hazard is the global `environ` array (realloc races every concurrent `getenv` in the binary) The test must therefore serialize against all env tests
#[test]
#[serial_test::serial]
fn resolve_credentials_env_key_byok_keeps_api_key_auth_with_session() {
    use xai_chat_state::AuthType;
    let env_var = "REGRESSION_BYOK_TOKEN_FOR_AUTH_TYPE_TEST";
    unsafe {
        std::env::set_var(env_var, "sk-byok-test-value");
    }
    let model = test_model_entry(
        "byok-gpt-test",
        "https://llm.example.com/v1",
        None,
        Some(env_var),
        None,
    );
    assert!(model.has_own_credentials());
    let creds = resolve_credentials(&model, Some("session-jwt"));
    assert_eq!(
        creds.auth_type,
        AuthType::ApiKey,
        "BYOK env_key model must resolve to ApiKey even when a session token is available",
    );
    assert_eq!(
        creds.api_key.as_deref(),
        Some("sk-byok-test-value"),
        "api_key must be the env value, not the session JWT",
    );
    unsafe {
        std::env::remove_var(env_var);
    }
}
#[test]
fn proxy_messages_models_use_bearer_auth_scheme() {
    let mut model = test_model_entry(
        "grok-4.5",
        crate::env::PROD_CLI_CHAT_PROXY_BASE_URL,
        None,
        None,
        None,
    );
    model.info.api_backend = ApiBackend::Messages;
    let config = sampling_config_for_model(
        &model,
        resolve_credentials(&model, Some("tok")),
        None,
        None,
        None,
        None,
    );
    assert_eq!(config.api_backend, ApiBackend::Messages);
    assert_eq!(config.auth_scheme, AuthScheme::Bearer);
    assert_eq!(config.api_key, Some("tok".to_string()));
    assert_eq!(config.base_url, crate::env::PROD_CLI_CHAT_PROXY_BASE_URL);
    assert_eq!(
        config
            .extra_headers
            .get("X-XAI-Token-Auth")
            .map(String::as_str),
        Some("xai-grok-cli")
    );
}
/// Regression: without a session key, `resolve_credentials` falls through to ApiKey.
/// Session-based callers must override auth_type to SessionToken when their auth manager has only a buffered/expired token.
#[test]
fn resolve_credentials_no_session_key_returns_api_key() {
    let model = test_model_entry("m", "https://example.com/v1", None, None, None);
    let creds = resolve_credentials(&model, None);
    assert_eq!(creds.auth_type, xai_chat_state::AuthType::ApiKey);
}
fn api_key_creds(base_url: &str) -> ResolvedCredentials {
    ResolvedCredentials {
        route: None,
        api_key: Some("xai-secret".to_string()),
        base_url: base_url.to_string(),
        api_backend: ApiBackend::ChatCompletions,
        auth_type: xai_chat_state::AuthType::ApiKey,
        auth_scheme: Default::default(),
    }
}
/// `disable_api_key_auth` kill switch (Claude `forceLoginMethod` parity).
#[test]
fn enforce_disable_api_key_auth_blocks_first_party_only() {
    use xai_chat_state::AuthType;
    let mut creds = api_key_creds("https://api.x.ai/v1");
    enforce_disable_api_key_auth(&mut creds, false, Some("session-jwt"));
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(creds.api_key.as_deref(), Some("xai-secret"));
    let mut creds = api_key_creds("https://api.x.ai/v1");
    enforce_disable_api_key_auth(&mut creds, true, Some("session-jwt"));
    assert_eq!(creds.auth_type, AuthType::SessionToken);
    assert_eq!(creds.api_key.as_deref(), Some("session-jwt"));
    let mut creds = api_key_creds("https://api.x.ai/v1");
    enforce_disable_api_key_auth(&mut creds, true, None);
    assert_eq!(creds.auth_type, AuthType::SessionToken);
    assert_eq!(creds.api_key, None);
    let mut creds = api_key_creds("https://api.example.com/v1");
    enforce_disable_api_key_auth(&mut creds, true, Some("session-jwt"));
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(creds.api_key.as_deref(), Some("xai-secret"));
    let mut creds = ResolvedCredentials {
        auth_type: AuthType::SessionToken,
        ..api_key_creds("https://api.x.ai/v1")
    };
    enforce_disable_api_key_auth(&mut creds, true, Some("session-jwt"));
    assert_eq!(creds.auth_type, AuthType::SessionToken);
}
/// Regression for the OVERRIDE_MODEL kill-switch bypass. A first-party model with its own api_key resolves to `ApiKey` (priority 1, beating the session).
/// The kill switch, now applied inside `try_resolve_model_credentials`, swaps it for the session token. BYOK (non-x.ai) own keys are preserved.
/// (`try_resolve_model_credentials` loads global config, so this exercises its resolve and enforce core.)
#[test]
fn try_resolve_model_credentials_swaps_first_party_own_key_under_kill_switch() {
    use xai_chat_state::AuthType;
    let entry = test_model_entry(
        "m",
        "https://api.x.ai/v1",
        Some("xai-model-key"),
        None,
        None,
    );
    let mut creds = resolve_credentials(&entry, Some("session-jwt"));
    assert_eq!(
        creds.auth_type,
        AuthType::ApiKey,
        "own key wins over session"
    );
    assert_eq!(creds.api_key.as_deref(), Some("xai-model-key"));
    enforce_disable_api_key_auth(&mut creds, true, Some("session-jwt"));
    assert_eq!(
        creds.auth_type,
        AuthType::SessionToken,
        "swapped under switch"
    );
    assert_eq!(creds.api_key.as_deref(), Some("session-jwt"));
    let byok = test_model_entry(
        "b",
        "https://api.example.com/v1",
        Some("sk-byok"),
        None,
        None,
    );
    let mut byok_creds = resolve_credentials(&byok, Some("session-jwt"));
    enforce_disable_api_key_auth(&mut byok_creds, true, Some("session-jwt"));
    assert_eq!(byok_creds.auth_type, AuthType::ApiKey);
    assert_eq!(byok_creds.api_key.as_deref(), Some("sk-byok"));
}
#[test]
fn x_api_key_auth_scheme_flows_from_config_to_sampler() {
    let mut model = test_model_entry(
        "messages-compatible-model",
        "https://messages.example.com/v1",
        Some("sk-ant-test-key"),
        None,
        None,
    );
    model.info.api_backend = ApiBackend::Messages;
    model.info.auth_scheme = AuthScheme::XApiKey;
    let creds = resolve_credentials(&model, None);
    assert_eq!(creds.auth_scheme, AuthScheme::XApiKey);
    assert_eq!(creds.auth_type, xai_chat_state::AuthType::ApiKey);
    assert_eq!(creds.api_key, Some("sk-ant-test-key".to_string()));
    let config = sampling_config_for_model(&model, creds, None, None, None, None);
    assert_eq!(config.auth_scheme, AuthScheme::XApiKey);
    assert_eq!(config.api_backend, ApiBackend::Messages);
    let client = xai_grok_sampler::SamplingClient::new(config).expect("client should build");
    let info = client.auth_info();
    assert_eq!(info.auth_type, "x-api-key");
}
#[tokio::test]
#[serial]
async fn gemini_toml_auth_scheme_reaches_outbound_header() {
    use axum::{Router, body::Bytes, http::HeaderMap, routing::post};
    use xai_grok_sampling_types::{ConversationItem, ConversationRequest};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/gemini/v1beta/models/gemini-3.8-flash:streamGenerateContent",
        post(move |headers: HeaderMap, _: Bytes| {
            let tx = tx.clone();
            async move {
                tx.send(headers).unwrap();
                axum::Json(serde_json::json!({
                    "candidates": [{
                        "content": {"role": "model", "parts": [{"text": "hello"}]},
                        "finishReason": "STOP",
                    }],
                    "usageMetadata": {
                        "promptTokenCount": 1,
                        "candidatesTokenCount": 1,
                        "totalTokenCount": 2,
                    },
                }))
            }
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model.native-gemini]
            model = "gemini-3.8-flash"
            base_url = "http://{address}/gemini/v1beta"
            api_backend = "generate_content"
            auth_scheme = "x_goog_api_key"
            api_key = "gemini-test-key"
            context_window = 1048576
            "#,
        ),
        None,
    );
    let model = models.get("native-gemini").unwrap();
    let sampling = resolve_sampling(model, None);
    let scheme = sampling.auth_scheme;
    let client = xai_grok_sampler::SamplingClient::new(sampling).unwrap();
    let result = client
        .conversation_collect(ConversationRequest {
            model: Some(model.info.model.clone()),
            ..ConversationRequest::from_items(vec![ConversationItem::user("hello")])
        })
        .await;
    server.abort();
    result.unwrap();
    let headers = rx.try_recv().unwrap();
    assert_eq!(scheme, AuthScheme::XGoogApiKey);
    assert_eq!(headers.get("x-goog-api-key").unwrap(), "gemini-test-key");
    assert!(!headers.contains_key("authorization"));
    assert!(!headers.contains_key("x-api-key"));
}

#[test]
fn default_model_row_auth_scheme_reaches_model_info() {
    for (wire_scheme, expected) in [
        ("bearer", AuthScheme::Bearer),
        ("x_api_key", AuthScheme::XApiKey),
        ("x_goog_api_key", AuthScheme::XGoogApiKey),
    ] {
        let row: crate::models::DefaultModelEntry = serde_json::from_value(serde_json::json!({
            "model": "custom",
            "auth_scheme": wire_scheme,
        }))
        .unwrap();
        let config = entry_config_from_default_row(&row, &EndpointsConfig::default());
        assert_eq!(config.auth_scheme, Some(expected));
        let info = ModelInfo::from_config(&config);
        assert_eq!(info.auth_scheme, expected);
    }
    let row: crate::models::DefaultModelEntry =
        serde_json::from_value(serde_json::json!({"model": "custom"})).unwrap();
    let config = entry_config_from_default_row(&row, &EndpointsConfig::default());
    assert_eq!(config.auth_scheme, None);
    let info = ModelInfo::from_config(&config);
    assert_eq!(info.auth_scheme, AuthScheme::Bearer);
}

#[test]
fn messages_auth_defaults_follow_the_destination_and_respect_overrides() {
    for (url, scheme, expected) in [
        ("https://api.anthropic.com/v1", None, AuthScheme::XApiKey),
        (
            "https://api.anthropic.com/v1",
            Some(AuthScheme::Bearer),
            AuthScheme::Bearer,
        ),
        (
            "https://anthropic.proxy.example/v1",
            None,
            AuthScheme::Bearer,
        ),
        ("http://127.0.0.1:1234/v1", None, AuthScheme::Bearer),
    ] {
        let row = ConfigModelOverride {
            base_url: Some(url.into()),
            api_backend: Some(ApiBackend::Messages),
            auth_scheme: scheme,
            ..Default::default()
        };
        let entry = row.apply("claude", None, &EndpointsConfig::default());
        assert_eq!(entry.info.auth_scheme, expected);
    }
}

#[test]
fn auth_scheme_override_absent_preserves_prefetched_scheme() {
    let mut model = test_model_entry("custom", "https://example.test/v1", None, None, None);
    model.info.auth_scheme = AuthScheme::XApiKey;
    let entry =
        ConfigModelOverride::default().apply("custom", Some(model), &EndpointsConfig::default());
    assert_eq!(entry.info.auth_scheme, AuthScheme::XApiKey);
}

#[test]
fn auth_scheme_defaults_to_bearer_when_not_set_in_config() {
    let model = test_model_entry(
        "grok-4.5",
        "https://api.example.com/v1",
        Some("sk-openai-test"),
        None,
        None,
    );
    assert_eq!(model.info.auth_scheme, AuthScheme::Bearer);
    let creds = resolve_credentials(&model, None);
    assert_eq!(creds.auth_scheme, AuthScheme::Bearer);
    let config = sampling_config_for_model(&model, creds, None, None, None, None);
    assert_eq!(config.auth_scheme, AuthScheme::Bearer);
    let client = xai_grok_sampler::SamplingClient::new(config).expect("client should build");
    let info = client.auth_info();
    assert_eq!(info.auth_type, "bearer");
}
#[test]
fn has_own_credentials_guards_session_vs_external_key() {
    let endpoints = EndpointsConfig::default();
    for (model_id, entry) in default_model_entries(&endpoints) {
        assert!(
            !entry.has_own_credentials(),
            "{model_id}: Default model must not claim own credentials"
        );
    }
    let config_model = test_model_entry(
        "my-model",
        "https://api.example.com/v1",
        Some("sk-external"),
        None,
        None,
    );
    assert!(config_model.has_own_credentials());
}
/// The `ConfigUnavailable → Unknown` arm matters for safety.
/// A transient config failure must not read as a definite `NotByok`, which would drive the live resolver and could overwrite a per-model BYOK key.
#[test]
fn byok_from_lookup_classifies_all_states() {
    assert_eq!(
        byok_from_lookup(&ModelLookup::ConfigUnavailable, false),
        ModelByok::Unknown,
    );
    // First-party endpoint: a catalog miss is a definite NotByok (built-in session model).
    assert_eq!(
        byok_from_lookup(&ModelLookup::Loaded(None), false),
        ModelByok::NotByok,
    );
    // Custom endpoint: the miss is a hydrated-only entry — indeterminate, and the
    // session-token gate must stay inactive against the non-first-party host.
    let custom_miss = byok_from_lookup(&ModelLookup::Loaded(None), true);
    assert_eq!(custom_miss, ModelByok::Unknown);
    assert!(
        !crate::agent::auth_method::session_token_auth_gate(true, custom_miss, false),
        "hydrated model on a custom endpoint must not drive the session-token refresh"
    );
    assert!(
        crate::agent::auth_method::session_token_auth_gate(
            true,
            byok_from_lookup(&ModelLookup::Loaded(None), false),
            true
        ),
        "first-party miss keeps stock session-token refresh"
    );
    let byok = test_model_entry(
        "m",
        "https://api.example.com/v1",
        Some("sk-ext"),
        None,
        None,
    );
    assert_eq!(
        byok_from_lookup(&ModelLookup::Loaded(Some(&byok)), true),
        ModelByok::Byok,
    );
    let session = test_model_entry("m", "https://api.x.ai/v1", None, None, None);
    assert_eq!(
        byok_from_lookup(&ModelLookup::Loaded(Some(&session)), false),
        ModelByok::NotByok,
    );
}
#[test]
fn resolve_model_auth_facts_empty_model_id_is_unknown() {
    assert_eq!(
        resolve_model_auth_facts_and_provider("").0.byok,
        ModelByok::Unknown
    );
}
#[test]
fn config_override_applies_show_model_fingerprint() {
    let endpoints = EndpointsConfig::default();
    let override_on = ConfigModelOverride {
        show_model_fingerprint: Some(true),
        ..Default::default()
    };
    let entry = override_on.apply("some-model", None, &endpoints);
    assert!(
        entry.info.show_model_fingerprint,
        "Some(true) override should enable show_model_fingerprint"
    );
    let mut base = ModelEntry::fallback("some-model", &endpoints);
    base.info.show_model_fingerprint = true;
    let override_absent = ConfigModelOverride::default();
    let entry = override_absent.apply("some-model", Some(base), &endpoints);
    assert!(
        entry.info.show_model_fingerprint,
        "None override should preserve the base entry's show_model_fingerprint"
    );
    let mut base = ModelEntry::fallback("some-model", &endpoints);
    base.info.show_model_fingerprint = true;
    let override_off = ConfigModelOverride {
        show_model_fingerprint: Some(false),
        ..Default::default()
    };
    let entry = override_off.apply("some-model", Some(base), &endpoints);
    assert!(
        !entry.info.show_model_fingerprint,
        "Some(false) override should disable show_model_fingerprint over a true base"
    );
}

#[test]
fn config_override_applies_normalize_content_types() {
    let endpoints = EndpointsConfig::default();
    let override_on = ConfigModelOverride {
        normalize_content_types: Some(true),
        ..Default::default()
    };
    let entry = override_on.apply("some-model", None, &endpoints);
    assert!(
        entry.info.normalize_content_types,
        "Some(true) override should enable normalize_content_types"
    );
    let mut base = ModelEntry::fallback("some-model", &endpoints);
    base.info.normalize_content_types = true;
    let override_absent = ConfigModelOverride::default();
    let entry = override_absent.apply("some-model", Some(base), &endpoints);
    assert!(
        entry.info.normalize_content_types,
        "None override should preserve the base entry's normalize_content_types"
    );
    let mut base = ModelEntry::fallback("some-model", &endpoints);
    base.info.normalize_content_types = true;
    let override_off = ConfigModelOverride {
        normalize_content_types: Some(false),
        ..Default::default()
    };
    let entry = override_off.apply("some-model", Some(base), &endpoints);
    assert!(
        !entry.info.normalize_content_types,
        "Some(false) override should disable normalize_content_types over a true base"
    );
}

#[test]
fn user_override_parses_normalize_content_types_from_toml() {
    let dm = crate::models::default_model();
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            normalize_content_types = true
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let model = resolve_model_list(&cfg, None)
        .get(dm)
        .expect("model should exist")
        .clone();
    assert!(
        model.info.normalize_content_types,
        "config.toml normalize_content_types = true must reach the resolved row"
    );
}

fn user_override_parses_compaction_at_tokens_from_toml() {
    use xai_grok_sampling_types::CompactionAtTokens;
    let dm = crate::models::default_model();
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            compaction_at_tokens = true
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let model = resolve_model_list(&cfg, None)
        .get(dm)
        .expect("model should exist")
        .clone();
    assert_eq!(
        model.info.compaction_at_tokens,
        Some(CompactionAtTokens::Enabled(true)),
    );
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            compaction_at_tokens = 367000
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let model = resolve_model_list(&cfg, None)
        .get(dm)
        .expect("model should exist")
        .clone();
    assert_eq!(
        model.info.compaction_at_tokens,
        Some(CompactionAtTokens::Fixed(367_000)),
    );
}
#[test]
fn user_override_parses_compactions_remaining_from_toml() {
    use xai_grok_sampling_types::CompactionsRemaining;
    let dm = crate::models::default_model();
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            compactions_remaining = true
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let model = resolve_model_list(&cfg, None)
        .get(dm)
        .expect("model should exist")
        .clone();
    assert_eq!(
        model.info.compactions_remaining,
        Some(CompactionsRemaining::Dynamic(true)),
    );
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            compactions_remaining = 1
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let model = resolve_model_list(&cfg, None)
        .get(dm)
        .expect("model should exist")
        .clone();
    assert_eq!(
        model.info.compactions_remaining,
        Some(CompactionsRemaining::Fixed(1)),
    );
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            send_compactions_remaining = true
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let model = resolve_model_list(&cfg, None)
        .get(dm)
        .expect("model should exist")
        .clone();
    assert_eq!(
        model.info.compactions_remaining,
        Some(CompactionsRemaining::Dynamic(true)),
    );
}
#[test]
fn default_auto_compact_threshold_is_none() {
    let cfg = Config::default();
    assert_eq!(cfg.session.auto_compact_threshold_percent, None);
}
#[test]
fn parses_auto_compact_threshold_percent() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [session]
            auto_compact_threshold_percent = 75
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(cfg.session.auto_compact_threshold_percent, Some(75));
}
#[test]
fn compaction_mode_precedence_env_over_config_over_remote_over_default() {
    use xai_chat_state::CompactionMode;
    assert_eq!(
        resolve_compaction_mode_from(Some("transcript"), Some("segments"), Some("summary")),
        CompactionMode::Transcript
    );
    assert_eq!(
        resolve_compaction_mode_from(None, Some("segments"), Some("summary")),
        CompactionMode::Segments(xai_chat_state::CompactionDetail::default())
    );
    assert_eq!(
        resolve_compaction_mode_from(None, None, Some("segments")),
        CompactionMode::Segments(xai_chat_state::CompactionDetail::default())
    );
    assert_eq!(
        resolve_compaction_mode_from(Some("garbage"), None, Some("segments")),
        CompactionMode::Segments(xai_chat_state::CompactionDetail::default())
    );
    assert_eq!(
        resolve_compaction_mode_from(None, None, None),
        CompactionMode::Segments(xai_chat_state::CompactionDetail::default())
    );
}
/// Detail shares the env>config>remote>default combinator that the mode test exercises.
/// The detail-specific facts are remote settings routing and the `Verbose` default (with unrecognized values falling through).
#[test]
fn compaction_detail_resolves_remote_settings_and_verbose_default() {
    use xai_chat_state::CompactionDetail;
    assert_eq!(
        resolve_compaction_detail_from(None, None, Some("minimal")),
        CompactionDetail::Minimal
    );
    assert_eq!(
        resolve_compaction_detail_from(Some("garbage"), None, None),
        CompactionDetail::Verbose
    );
}
#[test]
fn auto_compact_threshold_percent_defaults_when_not_specified() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [toolset.bash]
            timeout_secs = 123
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(cfg.session.auto_compact_threshold_percent, None);
}
#[test]
fn parses_repo_changes_dedup_config() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [repo_changes_dedup]
            enabled = false
            include_inline_fallback = true
            max_inline_bytes = 1024
            dedup_untracked = false
            dedup_binary = false
            untracked_max_bytes = 2048
            untracked_exclude_globs = ["*.zip", "tmp/**"]
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let dedup = cfg.repo_changes_dedup;
    assert!(!dedup.enabled);
    assert!(dedup.include_inline_fallback);
    assert_eq!(dedup.max_inline_bytes, 1024);
    assert!(!dedup.dedup_untracked);
    assert!(!dedup.dedup_binary);
    assert_eq!(dedup.untracked_max_bytes, 2048);
    assert_eq!(dedup.untracked_exclude_globs, vec!["*.zip", "tmp/**"]);
}
#[test]
fn parses_model_context_window() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-custom-model]
            model = "custom-llm"
            base_url = "https://api.example.com/v1"
            context_window = 256000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-custom-model").expect("model should exist");
    assert_eq!(model.info.context_window, NonZeroU64::new(256_000).unwrap());
}
#[test]
fn context_window_is_the_default_and_context_windows_are_the_choices() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-custom-model]
            model = "custom-llm"
            base_url = "https://api.example.com/v1"
            context_window = 256000
            context_windows = [500000, 256000]
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-custom-model").expect("model should exist");
    assert_eq!(model.info.context_window.get(), 256_000);
    let windows: Vec<u64> = model.info.context_windows.iter().map(|w| w.get()).collect();
    assert_eq!(windows, [500_000, 256_000]);
}
#[rstest::rstest]
#[case::scalar_without_list(Some(256_000), &[], Some((256_000, vec![])))]
#[case::list_without_scalar(
    None,
    &[500_000,
    256_000,
    500_000],
    Some((500_000, vec![500_000, 256_000]))
)]
#[case::scalar_missing_from_list_is_added(
    Some(300_000),
    &[256_000,
    500_000],
    Some((300_000, vec![300_000, 256_000, 500_000]))
)]
#[case::scalar_in_list_keeps_list_order(
    Some(500_000),
    &[256_000,
    500_000],
    Some((500_000, vec![256_000, 500_000]))
)]
#[case::neither(None, &[], None)]
fn context_window_choices_resolve(
    #[case] context_window: Option<u64>,
    #[case] listed: &[u64],
    #[case] expected: Option<(u64, Vec<u64>)>,
) {
    let listed: Vec<NonZeroU64> = listed.iter().filter_map(|w| NonZeroU64::new(*w)).collect();
    let got = context_window_choices(context_window.and_then(NonZeroU64::new), &listed)
        .map(|(default, choices)| (default.get(), choices.iter().map(|w| w.get()).collect()));
    assert_eq!(got, expected);
}
#[test]
fn sampling_config_context_window_from_entry_or_default() {
    let model = test_model_entry("any-model", "https://api.x.ai/v1", None, None, None);
    let config = sampling_config_for_model(
        &model,
        resolve_credentials(&model, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(config.context_window, 200_000);
    let mut model = test_model_entry("any-model", "https://api.x.ai/v1", None, None, None);
    model.info.context_window = NonZeroU64::new(256_000).unwrap();
    let config = sampling_config_for_model(
        &model,
        resolve_credentials(&model, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(config.context_window, 256_000);
}
#[test]
fn unset_max_request_bytes_defaults_from_api_backend() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.capped-messages]
            model = "claude"
            base_url = "https://api.example.com/v1"
            api_backend = "messages"
            context_window = 1000000
            max_request_bytes = 20000000

            [model.uncapped-messages]
            model = "claude"
            base_url = "https://api.example.com/v1"
            api_backend = "messages"
            context_window = 1000000

            [model.uncapped-chat]
            model = "m"
            base_url = "https://api.example.com/v1"
            api_backend = "chat_completions"
            context_window = 1000000

            [model.uncapped-responses]
            model = "m"
            base_url = "https://api.example.com/v1"
            api_backend = "responses"
            context_window = 1000000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let max_request_bytes = |key: &str| {
        let model = resolved.get(key).expect("model should exist");
        sampling_config_for_model(
            model,
            resolve_credentials(model, None),
            None,
            None,
            None,
            None,
        )
        .max_request_bytes
    };
    assert_eq!(
        NonZeroU64::new(20_000_000),
        max_request_bytes("capped-messages"),
        "an explicit cap overrides the backend default"
    );
    assert_eq!(
        NonZeroU64::new(30_000_000),
        max_request_bytes("uncapped-messages"),
        "a messages model budgets to the 30 MB Messages host cap"
    );
    assert_eq!(
        NonZeroU64::new(50 * 1024 * 1024),
        max_request_bytes("uncapped-chat")
    );
    assert_eq!(
        NonZeroU64::new(50 * 1024 * 1024),
        max_request_bytes("uncapped-responses")
    );
}
#[test]
fn parses_model_api_backend_responses() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-responses-model]
            model = "grok-4.5"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            api_backend = "responses"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved
        .get("my-responses-model")
        .expect("model should exist");
    assert_eq!(model.info.api_backend, ApiBackend::Responses);
}
#[test]
fn parses_model_api_backend_chat_completions() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-chat-model]
            model = "grok-4.5"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            api_backend = "chat_completions"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-chat-model").expect("model should exist");
    assert_eq!(model.info.api_backend, ApiBackend::ChatCompletions);
}
/// Messages backend auto-defaults supports_reasoning_effort=true.
/// Without this, `--reasoning-effort` is silently dropped by
/// `model_offers_reasoning_effort` in agent/remote_config/resolution.rs for any
/// BYOK Claude config.
#[test]
fn model_messages_backend_auto_defaults_supports_reasoning_effort() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-claude]
            model = "grok-4.5"
            base_url = "https://messages.example.com"
            context_window = 200000
            api_backend = "messages"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-claude").expect("model should exist");
    assert!(
        model.info.supports_reasoning_effort,
        "Messages backend should auto-default supports_reasoning_effort=true",
    );
}
/// An explicit `supports_reasoning_effort = false` in config must override the Messages auto-default; config wins.
#[test]
fn model_messages_backend_respects_explicit_supports_reasoning_effort_false() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-claude]
            model = "grok-4.5"
            base_url = "https://messages.example.com"
            context_window = 200000
            api_backend = "messages"
            supports_reasoning_effort = false
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-claude").expect("model should exist");
    assert!(
        !model.info.supports_reasoning_effort,
        "explicit supports_reasoning_effort=false in config must override the Messages auto-default",
    );
}
/// Non-Messages backends keep their existing default (false).
/// Adaptive thinking is specific to the Messages backend, and other providers vary per upstream model.
/// The row aliases a wire id with no catalog menu, so the assertion isolates the backend default from slug propagation.
#[test]
fn model_chat_completions_backend_does_not_auto_default_supports_reasoning_effort() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-openai]
            model = "upstream-model"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            api_backend = "chat_completions"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-openai").expect("model should exist");
    assert!(
        !model.info.supports_reasoning_effort,
        "ChatCompletions backend must not auto-default supports_reasoning_effort=true",
    );
}
#[test]
fn model_api_backend_defaults_to_chat_completions() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-model]
            model = "grok-4.5"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-model").expect("model should exist");
    assert_eq!(model.info.api_backend, ApiBackend::ChatCompletions);
}
#[test]
fn sampling_config_uses_model_api_backend() {
    let mut model = test_model_entry("test-model", "https://api.example.com/v1", None, None, None);
    model.info.api_backend = ApiBackend::Responses;
    let sampling_config = sampling_config_for_model(
        &model,
        resolve_credentials(&model, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(sampling_config.api_backend, ApiBackend::Responses);
}
#[test]
fn parses_model_use_concise_true() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-concise-model]
            model = "my-concise-model"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            use_concise = true
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved
        .get("my-concise-model")
        .expect("model should exist");
    assert!(model.info.use_concise);
}
#[test]
fn model_use_concise_defaults_to_false() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-model]
            model = "my-model"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-model").expect("model should exist");
    assert!(!model.info.use_concise);
}
#[test]
fn model_info_from_config_propagates_use_concise() {
    let entry = ModelEntryConfig {
        model: "test".to_string(),
        base_url: "https://test.api/v1".to_string(),
        context_window: NonZeroU64::new(200_000).unwrap(),
        use_concise: true,
        ..Default::default()
    };
    let info = ModelInfo::from_config(&entry);
    assert!(info.use_concise);
}
#[test]
fn deprecated_toolset_use_concise_is_ignored_in_model_config() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [toolset]
            use_concise = true

            [model.my-model]
            model = "my-model"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-model").expect("model should exist");
    assert!(
        !model.info.use_concise,
        "old [toolset] use_concise should not affect per-model use_concise"
    );
}
#[test]
fn agent_selection_config_defaults_to_none() {
    let cfg = Config::default();
    assert!(cfg.agent.name.is_none());
    assert!(cfg.agent.definition.is_none());
}
#[test]
fn parses_agent_selection_name() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [agent]
            name = "my-custom-agent"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(cfg.agent.name.as_deref(), Some("my-custom-agent"));
    assert!(cfg.agent.definition.is_none());
}
#[test]
fn parses_agent_selection_definition_path() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [agent]
            definition = "/path/to/my-agent.md"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert!(cfg.agent.name.is_none());
    assert_eq!(
        cfg.agent.definition.as_deref(),
        Some(std::path::Path::new("/path/to/my-agent.md"))
    );
}
#[test]
fn parses_agent_selection_both_name_and_definition() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [agent]
            name = "fallback-agent"
            definition = "/path/to/primary-agent.md"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert_eq!(cfg.agent.name.as_deref(), Some("fallback-agent"));
    assert_eq!(
        cfg.agent.definition.as_deref(),
        Some(std::path::Path::new("/path/to/primary-agent.md"))
    );
}
#[test]
fn agent_selection_not_specified_uses_defaults() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [toolset.bash]
            timeout_secs = 123
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    assert!(cfg.agent.name.is_none());
    assert!(cfg.agent.definition.is_none());
}
#[test]
fn parses_model_with_agent_type() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-agent-model]
            model = "my-agent-model"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            agent_type = "codex"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-agent-model").expect("model should exist");
    assert_eq!(model.info.agent_type, "codex");
}
#[test]
fn model_agent_type_defaults_to_grok_build() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.my-model]
            model = "my-model"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("my-model").expect("model should exist");
    assert_eq!(model.info.agent_type, DEFAULT_AGENT_TYPE);
}
#[test]
fn model_info_from_config_propagates_agent_type() {
    let entry = ModelEntryConfig {
        model: "test".to_string(),
        base_url: "https://test.api/v1".to_string(),
        context_window: NonZeroU64::new(200_000).unwrap(),
        agent_type: "codex".to_string(),
        ..Default::default()
    };
    let info = ModelInfo::from_config(&entry);
    assert_eq!(info.agent_type, "codex");
}
#[test]
fn acp_model_meta_includes_agent_type_when_present() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("test-model", "https://test.api/v1", None, None, None);
    entry.info.name = Some("Test Model".to_string());
    entry.info.context_window = NonZeroU64::new(256_000).unwrap();
    entry.info.agent_type = "codex".to_string();
    models.insert("test-model".to_string(), entry);
    let acp_models = to_acp_model_info(&models);
    let acp_model = acp_models.values().next().expect("should have one model");
    let meta = acp_model.meta.as_ref().expect("meta should be present");
    assert_eq!(meta.get("agentType"), Some(&serde_json::json!("codex")));
    assert_eq!(
        meta.get("totalContextTokens"),
        Some(&serde_json::json!(256_000))
    );
}
#[test]
fn acp_model_meta_always_includes_agent_type() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("plain-model", "https://test.api/v1", None, None, None);
    entry.info.name = Some("Plain Model".to_string());
    entry.info.context_window = NonZeroU64::new(256_000).unwrap();
    models.insert("plain-model".to_string(), entry);
    let acp_models = to_acp_model_info(&models);
    let acp_model = acp_models.values().next().expect("should have one model");
    let meta = acp_model.meta.as_ref().expect("meta should be present");
    assert_eq!(
        meta.get("totalContextTokens"),
        Some(&serde_json::json!(256_000))
    );
    assert_eq!(
        meta.get("agentType").and_then(|v| v.as_str()),
        Some(DEFAULT_AGENT_TYPE),
        "agentType should always be in meta, defaulting to DEFAULT_AGENT_TYPE"
    );
}
#[test]
fn config_model_notice_reaches_acp_meta() {
    use xai_grok_sampling_types::{ModelNotice, ModelNoticeSeverity, parse_model_notice_meta};
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.old-model]
            model = "old-model"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            notice = { severity = "warning", text = "Deprecated Oct 15", label = "deprecated" }
            "#,
    )
    .expect("test TOML parses");
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let models = resolve_model_list(&cfg, None);
    let acp_models = to_acp_model_info(&models);
    let meta = acp_models
        .get(&acp::ModelId::new("old-model"))
        .and_then(|model| model.meta.as_ref())
        .expect("configured model has meta");
    assert_eq!(
        Some(
            &serde_json::json!({"severity": "warning", "text": "Deprecated Oct 15", "label": "deprecated"})
        ),
        meta.get("notice")
    );
    assert_eq!(
        Some(ModelNotice {
            severity: ModelNoticeSeverity::Warning,
            text: "Deprecated Oct 15".to_owned(),
            label: Some("deprecated".to_owned()),
        }),
        parse_model_notice_meta(Some(meta))
    );
}
#[test]
fn config_blank_notice_clears_the_inherited_notice() {
    use xai_grok_sampling_types::{ModelNotice, ModelNoticeSeverity};
    let mut base = test_model_entry("old-model", "https://test.api/v1", None, None, None);
    base.info.notice = Some(ModelNotice {
        severity: ModelNoticeSeverity::Critical,
        text: "Retired".to_owned(),
        label: None,
    });
    let over: ConfigModelOverride =
        toml::from_str(r#"notice = { text = "" }"#).expect("override TOML parses");
    let entry = over.apply("old-model", Some(base), &EndpointsConfig::default());
    assert_eq!(None, entry.info.notice);
}
#[test]
fn acp_model_meta_omits_notice_when_unset() {
    let mut models = IndexMap::new();
    models.insert(
        "m".to_owned(),
        test_model_entry("m", "https://test.api/v1", None, None, None),
    );
    let acp_models = to_acp_model_info(&models);
    let meta = acp_models
        .values()
        .next()
        .and_then(|model| model.meta.as_ref())
        .expect("model has meta");
    assert_eq!(None, meta.get("notice"));
}
#[test]
fn model_entry_config_notice_survives_a_serde_round_trip() {
    use xai_grok_sampling_types::{ModelNotice, ModelNoticeSeverity};
    let entry = ModelEntryConfig {
        model: "old-model".to_owned(),
        base_url: "https://test.api/v1".to_owned(),
        context_window: NonZeroU64::new(200_000).expect("non-zero"),
        notice: Some(ModelNotice {
            severity: ModelNoticeSeverity::Warning,
            text: "Deprecated Oct 15".to_owned(),
            label: None,
        }),
        ..Default::default()
    };
    let json = serde_json::to_value(&entry).expect("entry serializes");
    let back: ModelEntryConfig = serde_json::from_value(json).expect("entry deserializes");
    assert_eq!(entry.notice, back.notice);
    assert_eq!(entry.notice, ModelInfo::from_config(&back).notice);
}
#[test]
fn acp_model_meta_emits_reasoning_effort_when_supported() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.supports_reasoning_effort = true;
    entry.info.reasoning_effort = Some(ReasoningEffort::High);
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert_eq!(
        meta.get("supportsReasoningEffort"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        meta.get("reasoningEffort"),
        Some(&serde_json::json!("high"))
    );
}
#[test]
fn acp_model_meta_supports_without_default_effort() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.supports_reasoning_effort = true;
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert_eq!(
        meta.get("supportsReasoningEffort"),
        Some(&serde_json::json!(true))
    );
    assert!(meta.get("reasoningEffort").is_none());
}
#[test]
fn acp_model_meta_emits_reasoning_efforts_and_derives_legacy() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.reasoning_efforts = vec![
        ReasoningEffortOption {
            id: "deep".to_string(),
            value: ReasoningEffort::Xhigh,
            label: "Deep".to_string(),
            description: None,
            default: false,
        },
        ReasoningEffortOption {
            id: "high".to_string(),
            value: ReasoningEffort::High,
            label: "High".to_string(),
            description: None,
            default: true,
        },
    ];
    entry.info.derive_reasoning_effort_fields();
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert_eq!(
        meta.get(REASONING_EFFORTS_META_KEY)
            .and_then(|v| v.get(0))
            .and_then(|v| v.get("id")),
        Some(&serde_json::json!("deep"))
    );
    assert_eq!(
        meta.get(REASONING_EFFORTS_META_KEY)
            .and_then(|v| v.get(0))
            .and_then(|v| v.get("value")),
        Some(&serde_json::json!("xhigh"))
    );
    assert_eq!(
        meta.get("supportsReasoningEffort"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        meta.get("reasoningEffort"),
        Some(&serde_json::json!("high"))
    );
}
#[test]
fn acp_model_meta_omits_reasoning_efforts_when_list_empty() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.supports_reasoning_effort = true;
    entry.info.reasoning_effort = Some(ReasoningEffort::Medium);
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert!(meta.get(REASONING_EFFORTS_META_KEY).is_none());
    assert_eq!(
        meta.get("supportsReasoningEffort"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        meta.get("reasoningEffort"),
        Some(&serde_json::json!("medium"))
    );
}
#[test]
fn acp_model_meta_keeps_explicit_scalar_when_list_present() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.reasoning_effort = Some(ReasoningEffort::Low);
    entry.info.reasoning_efforts = vec![ReasoningEffortOption {
        id: "high".to_string(),
        value: ReasoningEffort::High,
        label: "High".to_string(),
        description: None,
        default: true,
    }];
    entry.info.derive_reasoning_effort_fields();
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert_eq!(
        meta.get("supportsReasoningEffort"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(meta.get("reasoningEffort"), Some(&serde_json::json!("low")));
}
#[test]
fn acp_model_meta_derives_first_option_when_no_default() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.reasoning_efforts = vec![
        ReasoningEffortOption {
            id: "balanced".to_string(),
            value: ReasoningEffort::Medium,
            label: "Balanced".to_string(),
            description: None,
            default: false,
        },
        ReasoningEffortOption {
            id: "deep".to_string(),
            value: ReasoningEffort::Xhigh,
            label: "Deep".to_string(),
            description: None,
            default: false,
        },
    ];
    entry.info.derive_reasoning_effort_fields();
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone()
        .unwrap();
    assert_eq!(
        meta.get("supportsReasoningEffort"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        meta.get("reasoningEffort"),
        Some(&serde_json::json!("medium"))
    );
}
#[test]
fn acp_model_meta_omits_reasoning_when_unsupported() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("m", "https://test.api/v1", None, None, None);
    entry.info.reasoning_effort = Some(ReasoningEffort::High);
    models.insert("m".to_string(), entry);
    let meta = to_acp_model_info(&models)
        .values()
        .next()
        .unwrap()
        .meta
        .clone();
    if let Some(meta) = meta {
        assert!(meta.get("supportsReasoningEffort").is_none());
        assert!(meta.get("reasoningEffort").is_none());
    }
}
#[test]
fn acp_model_meta_always_has_context_window() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("unknown-model", "https://test.api/v1", None, None, None);
    entry.info.name = Some("Unknown Model".to_string());
    models.insert("unknown-model".to_string(), entry);
    let acp_models = to_acp_model_info(&models);
    let meta = acp_models.values().next().unwrap().meta.as_ref().unwrap();
    assert_eq!(
        meta.get("totalContextTokens"),
        Some(&serde_json::json!(200_000))
    );
    assert!(
        !meta.contains_key("contextWindows"),
        "a single-window model advertises no menu"
    );
}
#[test]
fn acp_model_meta_advertises_context_windows_menu() {
    let mut models = IndexMap::new();
    let mut entry = test_model_entry("multi-window", "https://test.api/v1", None, None, None);
    entry.info.context_window = NonZeroU64::new(256_000).unwrap();
    entry.info.context_windows = vec![
        NonZeroU64::new(256_000).unwrap(),
        NonZeroU64::new(500_000).unwrap(),
    ];
    models.insert("multi-window".to_string(), entry);
    let acp_models = to_acp_model_info(&models);
    let meta = acp_models.values().next().unwrap().meta.as_ref().unwrap();
    assert_eq!(
        meta.get("totalContextTokens"),
        Some(&serde_json::json!(256_000)),
        "the default stays the advertised total"
    );
    assert_eq!(
        meta.get("contextWindows"),
        Some(&serde_json::json!([256_000, 500_000]))
    );
}
#[test]
fn hidden_model_excluded_from_acp_but_kept_in_catalog() {
    use crate::agent::remote_config::{available_models, resolve_model_catalog};
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.visible-model]
            model = "visible-model"
            base_url = "https://api.x.ai/v1"
            context_window = 200000

            [model.hidden-model]
            model = "hidden-model"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            hidden = true
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).unwrap();
    let catalog = resolve_model_catalog(&cfg, None);
    let available = available_models(&catalog, true);
    assert!(
        catalog.contains_key("visible-model"),
        "visible model missing from catalog"
    );
    assert!(
        catalog.contains_key("hidden-model"),
        "hidden model missing from catalog"
    );
    assert!(
        available.values().any(|m| m.name == "visible-model"),
        "visible model missing from ACP"
    );
    assert!(
        !available.values().any(|m| m.name == "hidden-model"),
        "hidden model should NOT appear in ACP"
    );
}
#[test]
fn disabled_models_removed_from_catalog() {
    use crate::agent::remote_config::resolve_model_catalog;
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            disabled_models = ["to-disable"]
            [model.to-disable]
            model = "to-disable"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let catalog = resolve_model_catalog(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    assert!(!catalog.contains_key("to-disable"));
}
#[test]
fn hidden_models_kept_in_catalog_but_not_in_acp() {
    use crate::agent::remote_config::{available_models, resolve_model_catalog};
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            hidden_models = ["to-hide"]
            [model.to-hide]
            model = "to-hide"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let catalog = resolve_model_catalog(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    let available = available_models(&catalog, true);
    assert!(catalog.contains_key("to-hide"));
    assert!(catalog.get("to-hide").is_some_and(|c| c.info.hidden));
    assert!(!available.values().any(|m| m.name == "to-hide"));
}
#[test]
fn allowed_models_marks_selectable_by_wildcard_key_or_model() {
    use crate::agent::remote_config::resolve_model_catalog;
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            allowed_models = ["keep-*", "explicit-key", "explicit-model-id"]
            [model.to-drop]
            model = "to-drop"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            [model.keep-one]
            model = "keep-one"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            [model.explicit-key]
            model = "explicit-model-id"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            "#,
    )
    .unwrap();
    let catalog = resolve_model_catalog(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    assert!(
        catalog
            .get("keep-one")
            .is_some_and(|c| c.info.user_selectable),
        "wildcard match"
    );
    assert!(
        catalog
            .get("explicit-key")
            .is_some_and(|c| c.info.user_selectable),
        "matched by catalog key or model id"
    );
    assert!(
        catalog
            .get("to-drop")
            .is_some_and(|c| !c.info.user_selectable),
        "kept but not selectable"
    );
}
#[test]
fn allowed_models_empty_is_unrestricted() {
    use crate::agent::remote_config::resolve_model_catalog;
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            allowed_models = []
            [model.foo]
            model = "foo"
            base_url = "https://api.x.ai/v1"
            context_window = 256000
            "#,
    )
    .unwrap();
    let catalog = resolve_model_catalog(&Config::new_from_toml_cfg(&raw).unwrap(), None);
    assert!(
        catalog.get("foo").is_some_and(|c| c.info.user_selectable),
        "empty allowed_models must not restrict"
    );
}
#[test]
fn invalid_glob_is_rejected_by_validation() {
    use crate::agent::remote_config::ModelGlobSet;
    assert!(ModelGlobSet::compile(Some(["grok[".to_string()].as_slice())).is_err());
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            allowed_models = ["grok["]
            "#,
    )
    .unwrap();
    let err = Config::new_from_toml_cfg(&raw)
        .unwrap()
        .validate_model_filters()
        .unwrap_err();
    assert!(
        err.contains("allowed_models"),
        "error should name the offending field: {err}"
    );
}
#[test]
fn supported_in_api_false_hides_from_api_key_users() {
    use crate::agent::remote_config::{available_models, resolve_model_catalog};
    let raw: toml::Value = toml::from_str(
        r#"
            [model.oauth-only-model]
            model = "oauth-only-model"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            supported_in_api = false

            [model.public-model]
            model = "public-model"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    let catalog = resolve_model_catalog(&cfg, None);
    assert!(catalog.contains_key("oauth-only-model"));
    assert!(catalog.contains_key("public-model"));
    let api_available = available_models(&catalog, false);
    assert!(!api_available.values().any(|m| m.name == "oauth-only-model"));
    assert!(api_available.values().any(|m| m.name == "public-model"));
    let oauth_available = available_models(&catalog, true);
    assert!(
        oauth_available
            .values()
            .any(|m| m.name == "oauth-only-model")
    );
    assert!(oauth_available.values().any(|m| m.name == "public-model"));
}
#[test]
fn inference_idle_timeout_secs_round_trip() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.slow-model]
            model = "grok-4.5"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            inference_idle_timeout_secs = 600
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("slow-model").expect("model should exist");
    assert_eq!(model.info.inference_idle_timeout_secs, Some(600));
}
#[test]
fn inference_idle_timeout_secs_absent_defaults_to_none() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.default-model]
            model = "grok-fast"
            base_url = "https://api.x.ai/v1"
            context_window = 200000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get("default-model").expect("model should exist");
    assert_eq!(model.info.inference_idle_timeout_secs, None);
}
#[test]
fn inference_idle_timeout_propagates_to_model_info() {
    let entry = ModelEntryConfig {
        model: "test".to_string(),
        base_url: "https://test.api/v1".to_string(),
        context_window: NonZeroU64::new(200_000).unwrap(),
        inference_idle_timeout_secs: Some(120),
        ..Default::default()
    };
    let info = ModelInfo::from_config(&entry);
    assert_eq!(info.inference_idle_timeout_secs, Some(120));
}
#[test]
fn telemetry_config_parses_custom_values_from_toml() {
    let raw: toml::Value = toml::from_str(
        r#"
            [telemetry]
            events_url     = "https://custom.example.com/events"
            events_api_key = "custom-key"
            mixpanel_token = "custom-token"
            mixpanel_enabled = false
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("should parse");
    assert_eq!(
        cfg.telemetry.events_url.as_deref(),
        Some("https://custom.example.com/events")
    );
    assert_eq!(cfg.telemetry.events_api_key.as_deref(), Some("custom-key"));
    assert_eq!(
        cfg.telemetry.mixpanel_token.as_deref(),
        Some("custom-token")
    );
    assert!(!cfg.telemetry.mixpanel_enabled);
}
#[test]
fn telemetry_otel_timeout_accepts_toml_integer_and_string() {
    let as_int: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_timeout = 10000
            otel_metric_export_interval = 60000
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&as_int).expect("integer otel_timeout must parse");
    assert_eq!(cfg.telemetry.otel_timeout.as_deref(), Some("10000"));
    assert_eq!(
        cfg.telemetry.otel_metric_export_interval.as_deref(),
        Some("60000")
    );
    let as_str: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_timeout = "10000"
            otel_metric_export_interval = "60000"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&as_str).expect("string otel_timeout must parse");
    assert_eq!(cfg.telemetry.otel_timeout.as_deref(), Some("10000"));
    assert_eq!(
        cfg.telemetry.otel_metric_export_interval.as_deref(),
        Some("60000")
    );
}
/// Empty/whitespace values must become `None`, not reach the HTTP client as empty strings.
#[test]
fn telemetry_empty_string_disables_sink() {
    let raw: toml::Value = toml::from_str(
        r#"
            [telemetry]
            events_url     = ""
            events_api_key = "  "
            mixpanel_token = "\t"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("should parse");
    assert!(cfg.telemetry.events_url.is_none());
    assert!(cfg.telemetry.events_api_key.is_none());
    assert!(cfg.telemetry.mixpanel_token.is_none());
}
#[test]
fn telemetry_partial_override_retains_defaults() {
    let raw: toml::Value = toml::from_str(
        r#"
            [telemetry]
            events_url = "https://my-proxy/events"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("should parse");
    assert_eq!(
        cfg.telemetry.events_url.as_deref(),
        Some("https://my-proxy/events")
    );
    let defaults = TelemetryConfig::default();
    assert_eq!(cfg.telemetry.events_api_key, defaults.events_api_key);
    assert_eq!(cfg.telemetry.mixpanel_token, defaults.mixpanel_token);
    assert_eq!(cfg.telemetry.mixpanel_enabled, defaults.mixpanel_enabled);
}
#[test]
fn auth_alias_maps_to_grok_com_config() {
    let raw: toml::Value = toml::from_str(
        r#"
            [auth.oidc]
            issuer = "https://example.okta.com"
            client_id = "test-id"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let oidc = cfg.grok_com_config.oidc.expect("oidc should be set");
    assert_eq!(oidc.issuer, "https://example.okta.com");
    assert_eq!(oidc.client_id, "test-id");
}
#[test]
fn grok_com_config_still_works() {
    let raw: toml::Value = toml::from_str(
        r#"
            [grok_com_config.oidc]
            issuer = "https://example.okta.com"
            client_id = "test-id"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let oidc = cfg.grok_com_config.oidc.expect("oidc should be set");
    assert_eq!(oidc.issuer, "https://example.okta.com");
}
/// `disable_api_key_auth` parses through the `[auth]` alias, and absent means None (opt-in knob, zero impact by default).
#[test]
fn disable_api_key_auth_parses_from_auth_alias() {
    let absent = Config::new_from_toml_cfg(&toml::from_str("").unwrap()).unwrap();
    assert_eq!(absent.grok_com_config.disable_api_key_auth, None);
    let raw: toml::Value = toml::from_str(
        r#"
            [auth]
            disable_api_key_auth = true
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(cfg.grok_com_config.disable_api_key_auth, Some(true));
}
/// `login_device_flow` reaches `Config::login_device_flow` via both `[grok_com_config]` and the `[auth]` alias, without warning as unrecognized.
#[test]
fn login_device_flow_reads_from_config() {
    let absent = Config::new_from_toml_cfg(&toml::from_str("").unwrap()).unwrap();
    assert_eq!(absent.login_device_flow, None);
    for section in ["grok_com_config", "auth"] {
        let raw: toml::Value =
            toml::from_str(&format!("[{section}]\nlogin_device_flow = true\n")).unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
        assert_eq!(
            cfg.login_device_flow,
            Some(true),
            "`[{section}] login_device_flow` must reach Config::login_device_flow"
        );
        assert!(
            !cfg.config_warnings
                .iter()
                .any(|w| w.target.label().contains("login_device_flow")),
            "`[{section}] login_device_flow` must not warn as unrecognized: {:?}",
            cfg.config_warnings
        );
    }
}
/// `force_login_team_uuid` parses a string (pin), array (any-of), or `[]` (fail closed); absent means None.
#[test]
fn force_login_team_uuid_parses_string_and_array() {
    use xai_grok_login::ForceLoginTeam;
    let _g = crate::env::EnvVarGuard::remove("GROK_FORCE_LOGIN_TEAM_ID");
    assert!(
        xai_grok_login::force_login_team_from_requirements().is_none(),
        "clear the force_login_team_uuid pin in requirements.toml to run this test",
    );
    let absent = Config::new_from_toml_cfg(&toml::from_str("").unwrap()).unwrap();
    assert_eq!(absent.grok_com_config.force_login_team_uuid, None);
    let raw: toml::Value = toml::from_str(
        r#"
            [auth]
            force_login_team_uuid = "team-abc"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        cfg.grok_com_config.force_login_team_uuid,
        Some(ForceLoginTeam::Single("team-abc".into())),
    );
    let raw: toml::Value = toml::from_str(
        r#"
            [grok_com_config]
            force_login_team_uuid = ["team-a", "team-b"]
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        cfg.grok_com_config.force_login_team_uuid,
        Some(ForceLoginTeam::AnyOf(vec![
            "team-a".into(),
            "team-b".into()
        ])),
    );
    let raw: toml::Value = toml::from_str(
        r#"
            [auth]
            force_login_team_uuid = []
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        cfg.grok_com_config.force_login_team_uuid,
        Some(ForceLoginTeam::AnyOf(vec![])),
    );
}
/// The env override applies when config is empty and wins over a user/managed `config.toml` value.
/// Requirements clamping is covered in `auth::config`.
#[test]
fn force_login_team_id_env_overrides_user_config() {
    use xai_grok_login::ForceLoginTeam;
    let _guard = crate::env::EnvVarGuard::set("GROK_FORCE_LOGIN_TEAM_ID", "env-team");
    assert!(
        xai_grok_login::force_login_team_from_requirements().is_none(),
        "clear the force_login_team_uuid pin in requirements.toml to run this test",
    );
    let from_env = Config::new_from_toml_cfg(&toml::from_str("").unwrap()).unwrap();
    assert_eq!(
        from_env.grok_com_config.force_login_team_uuid,
        Some(ForceLoginTeam::Single("env-team".into())),
    );
    let raw: toml::Value = toml::from_str(
        r#"
            [grok_com_config]
            force_login_team_uuid = "admin-team"
            "#,
    )
    .unwrap();
    let overridden = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        overridden.grok_com_config.force_login_team_uuid,
        Some(ForceLoginTeam::Single("env-team".into())),
    );
}
/// Env unset: `force_login_team_uuid` is taken from `config.toml` unchanged (the env override tier never clobbers the merged config value).
#[test]
fn force_login_team_id_env_unset_keeps_config_value() {
    use xai_grok_login::ForceLoginTeam;
    let _guard = crate::env::EnvVarGuard::remove("GROK_FORCE_LOGIN_TEAM_ID");
    assert!(
        xai_grok_login::force_login_team_from_requirements().is_none(),
        "clear the force_login_team_uuid pin in requirements.toml to run this test",
    );
    let raw: toml::Value = toml::from_str(
        r#"
            [grok_com_config]
            force_login_team_uuid = "admin-team"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        cfg.grok_com_config.force_login_team_uuid,
        Some(ForceLoginTeam::Single("admin-team".into())),
    );
}
/// Pinning a team via `force_login_team_uuid` implies API-key auth is disabled even without an explicit `disable_api_key_auth`.
/// Team membership can't be verified from a bare API key, so it needs IdP login.
#[test]
fn force_login_team_uuid_implies_api_key_auth_disabled() {
    use xai_grok_login::{ForceLoginTeam, GrokComConfig};
    let base = GrokComConfig {
        disable_api_key_auth: None,
        force_login_team_uuid: None,
        ..GrokComConfig::default()
    };
    assert!(!base.api_key_auth_disabled());
    assert!(
        GrokComConfig {
            disable_api_key_auth: Some(true),
            ..base.clone()
        }
        .api_key_auth_disabled()
    );
    assert!(
        GrokComConfig {
            force_login_team_uuid: Some(ForceLoginTeam::Single("team-x".into())),
            ..base
        }
        .api_key_auth_disabled()
    );
}
fn resolve_models_from_toml(
    toml_str: &str,
    prefetched: Option<IndexMap<String, ModelEntry>>,
) -> (Config, IndexMap<String, ModelEntry>) {
    let raw: toml::Value = toml::from_str(toml_str).expect("test TOML should parse");
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let resolved = resolve_model_list(&cfg, prefetched);
    (cfg, resolved)
}
fn resolve_sampling(model: &ModelEntry, session_key: Option<&str>) -> SamplerConfig {
    let credentials = resolve_credentials(model, session_key);
    sampling_config_for_model(model, credentials, None, None, None, None)
}
#[test]
#[serial]
fn e2e_user_overrides_default_model_key_with_custom_endpoint() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model."{dm}"]
            model = "{dm}"
            base_url = "https://inference.example.com/v1"
            context_window = 200000
            env_key = "ENTERPRISE_AUTH_TOKEN"
            "#,
        ),
        None,
    );
    let model = models.get(dm).expect("model should exist");
    assert_eq!(model.info.base_url, "https://inference.example.com/v1");
    assert_eq!(
        model.env_key.as_ref().and_then(|k| k.primary()),
        Some("ENTERPRISE_AUTH_TOKEN")
    );
    unsafe { std::env::set_var("ENTERPRISE_AUTH_TOKEN", "enterprise-secret-key") };
    let sampling = resolve_sampling(model, None);
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("enterprise-secret-key"),
        "should use the user's env_key, not fall through to session/external"
    );
    assert_eq!(
        sampling.base_url, "https://inference.example.com/v1",
        "should route to the user's custom endpoint, not api.x.ai"
    );
    unsafe { std::env::remove_var("ENTERPRISE_AUTH_TOKEN") };
}
#[test]
#[serial]
fn e2e_config_toml_model_overrides_default() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model."{dm}"]
            base_url = "https://inference.example.com/v1"
            "#,
        ),
        None,
    );
    let model = models.get(dm).expect("model should exist");
    let sampling = resolve_sampling(model, Some("session-tok"));
    assert_eq!(sampling.base_url, "https://inference.example.com/v1");
    unsafe { std::env::set_var("XAI_API_KEY", "xai-key") };
    let sampling = resolve_sampling(model, None);
    assert_eq!(sampling.base_url, "https://inference.example.com/v1");
    unsafe { std::env::remove_var("XAI_API_KEY") };
    let sampling = resolve_sampling(model, None);
    assert_eq!(sampling.base_url, "https://inference.example.com/v1");
}
#[test]
fn e2e_user_overrides_default_model_with_api_key() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model."{dm}"]
            model = "{dm}"
            base_url = "https://my-proxy.example.com/v1"
            context_window = 200000
            api_key = "my-custom-api-key"
            "#,
        ),
        None,
    );
    let model = models.get(dm).expect("model should exist");
    assert_eq!(model.info.base_url, "https://my-proxy.example.com/v1");
    assert_eq!(model.api_key.as_deref(), Some("my-custom-api-key"));
    // ZC-APEX-FEATURE-1 (apex-ayl.127): under `apex-deploy` the built-in
    // default_env_key (legacy CODEX -> APEX priority) fills the hydrated
    // default row via the endpoint-defaults seam; stock stays env_key-less.
    // The user's own api_key still wins at resolve time in both builds
    // (asserted below).
    #[cfg(not(feature = "apex-deploy"))]
    {
        assert!(model.env_key.is_none());
    }
    #[cfg(feature = "apex-deploy")]
    {
        assert_eq!(
            model.env_key.as_ref().map(EnvKeys::names),
            Some(vec!["CODEX_LLM_PROXY_KEY", "APEX_LLM_PROXY_KEY"])
        );
    }
    let sampling = resolve_sampling(model, Some("session-token"));
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("my-custom-api-key"),
        "model's own api_key must beat session token"
    );
    assert_eq!(
        sampling.base_url, "https://my-proxy.example.com/v1",
        "should route to user's custom endpoint"
    );
}
#[test]
fn parsed_config_has_models_config() {
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            default = "my-enterprise-model"
            web_search = "enterprise-search"
            session_summary = "title-model"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(cfg.models.default.as_deref(), Some("my-enterprise-model"));
    assert_eq!(cfg.models.web_search.as_deref(), Some("enterprise-search"));
    assert_eq!(cfg.models.session_summary.as_deref(), Some("title-model"));
}
#[test]
fn config_models_default_is_not_overwritten_by_default_models_json() {
    let config_default = Some("custom-byok-model");
    let remote_settings_default = Some("remote-settings-model");
    let resolved = resolve_string_flag(
        None,
        "GROK_DEFAULT_MODEL_TEST_NONEXISTENT",
        config_default,
        remote_settings_default,
    );
    let resolved = resolved.expect("should resolve to a value");
    assert_eq!(resolved.value, "custom-byok-model");
    assert_eq!(
        resolved.source,
        ConfigSource::Config,
        "[models] default from config.toml must beat remote settings and compiled-in defaults"
    );
}
#[test]
fn config_models_default_custom_model_is_in_resolved_model_list() {
    let (_, models) = resolve_models_from_toml(
        r#"
            [model.acme-grok]
            model = "grok-4.5"
            base_url = "https://inference.example.com/v1"
            context_window = 256000
            env_key = "ENTERPRISE_AUTH_TOKEN"
            "#,
        None,
    );
    assert!(
        models.contains_key("acme-grok"),
        "user-defined model must be in the resolved model list"
    );
    let model = models.get("acme-grok").unwrap();
    assert_eq!(model.info.model, "grok-4.5");
    assert_eq!(model.info.base_url, "https://inference.example.com/v1");
}
#[test]
fn e2e_default_model_with_session_routes_to_proxy() {
    let (_, models) = resolve_models_from_toml("", None);
    let model = models
        .get(crate::models::default_model())
        .expect("default model should exist");
    let sampling = resolve_sampling(model, Some("session-token-123"));
    assert_eq!(sampling.api_key.as_deref(), Some("session-token-123"));
    assert_eq!(
        sampling.base_url, CLI_CHAT_PROXY_BASE_URL_DEFAULT,
        "session auth should route to cli-chat-proxy, not api.x.ai"
    );
}
#[test]
#[serial]
fn e2e_default_model_with_external_api_key_routes_to_api_xai() {
    let (_, models) = resolve_models_from_toml("", None);
    let model = models
        .get(crate::models::default_model())
        .expect("default model should exist");
    unsafe { std::env::set_var("XAI_API_KEY", "xai-external-key") };
    let sampling = resolve_sampling(model, None);
    assert_eq!(sampling.api_key.as_deref(), Some("xai-external-key"));
    assert_eq!(
        sampling.base_url, XAI_API_BASE_URL_DEFAULT,
        "external API key should route to the first-party inference base via \
         api_base_url (api.x.ai in stock; the deployment proxy under apex-deploy)"
    );
    unsafe { std::env::remove_var("XAI_API_KEY") };
}
#[test]
fn e2e_user_config_overrides_prefetched_model() {
    let dm = crate::models::default_model();
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        dm.to_string(),
        test_model_entry(dm, "https://cli-chat-proxy.grok.com/v1", None, None, None),
    );
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model."{dm}"]
            model = "{dm}"
            base_url = "https://my-proxy.example.com/v1"
            context_window = 200000
            api_key = "my-api-key"
            "#,
        ),
        Some(prefetched),
    );
    let model = models.get(dm).unwrap();
    assert_eq!(
        model.info.base_url, "https://my-proxy.example.com/v1",
        "user TOML should override prefetched model"
    );
    let sampling = resolve_sampling(model, Some("session-token"));
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("my-api-key"),
        "model's own api_key should win over session token"
    );
    assert_eq!(sampling.base_url, "https://my-proxy.example.com/v1");
}
#[test]
#[serial]
fn e2e_credential_priority_model_key_beats_session_beats_env() {
    let model_with_key = test_model_entry(
        "test",
        "https://custom.api/v1",
        Some("model-key"),
        None,
        None,
    );
    let _prev_codex = std::env::var("CODEX_LLM_PROXY_KEY").ok();
    let _prev_apex = std::env::var("APEX_LLM_PROXY_KEY").ok();
    unsafe {
        std::env::set_var("XAI_API_KEY", "env-key");
        std::env::remove_var("GROK_CODE_XAI_API_KEY");
        std::env::remove_var("CODEX_LLM_PROXY_KEY");
        std::env::remove_var("APEX_LLM_PROXY_KEY");
    }
    let sampling = resolve_sampling(&model_with_key, Some("session-key"));
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("model-key"),
        "model's own api_key must beat session and env key"
    );
    assert_eq!(
        sampling.base_url, "https://custom.api/v1",
        "model's own base_url must be used"
    );
    let model_no_key = test_model_entry(
        "test",
        crate::env::PROD_CLI_CHAT_PROXY_BASE_URL,
        None,
        None,
        Some("https://api.x.ai/v1"),
    );
    let sampling = resolve_sampling(&model_no_key, Some("session-key"));
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("session-key"),
        "session token should beat env key when model has no own credentials"
    );
    assert_eq!(
        sampling.base_url, crate::env::PROD_CLI_CHAT_PROXY_BASE_URL,
        "session auth should use base_url, not api_base_url"
    );
    let sampling = resolve_sampling(&model_no_key, None);
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("env-key"),
        "env key should be used when no session and no model credentials"
    );
    assert_eq!(
        sampling.base_url, "https://api.x.ai/v1",
        "env key should route to api_base_url"
    );
    unsafe { std::env::remove_var("XAI_API_KEY") };
    let sampling = resolve_sampling(&model_no_key, None);
    assert!(
        sampling.api_key.is_none(),
        "no credentials available → api_key should be None"
    );
    if let Some(v) = _prev_codex {
        unsafe { std::env::set_var("CODEX_LLM_PROXY_KEY", v) };
    }
    if let Some(v) = _prev_apex {
        unsafe { std::env::set_var("APEX_LLM_PROXY_KEY", v) };
    }
}
#[test]
fn e2e_duplicate_model_field_both_entries_survive() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [model.acme-grok]
            model = "{dm}"
            base_url = "https://inference.example.com/v1"
            context_window = 200000
            api_key = "enterprise-key"
            "#,
        ),
        None,
    );
    assert!(models.contains_key(dm), "default entry should still exist");
    assert!(
        models.contains_key("acme-grok"),
        "user entry with different key should also exist"
    );
    let default = models.get(dm).unwrap();
    let user = models.get("acme-grok").unwrap();
    assert_eq!(default.info.model, user.info.model, "same model field");
    assert_ne!(
        default.info.base_url, user.info.base_url,
        "different base_urls"
    );
    let sampling = resolve_sampling(user, None);
    assert_eq!(sampling.api_key.as_deref(), Some("enterprise-key"));
    assert_eq!(sampling.base_url, "https://inference.example.com/v1");
    let sampling = resolve_sampling(default, Some("session-key"));
    assert_eq!(sampling.api_key.as_deref(), Some("session-key"));
    assert_eq!(sampling.base_url, CLI_CHAT_PROXY_BASE_URL_DEFAULT,);
}
#[test]
fn e2e_enterprise_custom_endpoint_skips_xai_defaults() {
    let mut cfg = Config::default();
    cfg.endpoints.models_base_url = Some("https://enterprise.acme.com/v1".to_owned());
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "acme-model".to_string(),
        test_model_entry(
            "acme-model",
            "https://enterprise.acme.com/v1",
            None,
            None,
            None,
        ),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    assert!(
        resolved.contains_key("acme-model"),
        "enterprise model should be present"
    );
    assert!(
        !resolved.contains_key(crate::models::default_model()),
        "xAI default must not leak into enterprise model list"
    );
    assert_eq!(resolved.len(), 1, "only the prefetched enterprise model");
}
#[test]
fn e2e_default_endpoint_still_injects_defaults() {
    let cfg = Config::default();
    let resolved = resolve_model_list(&cfg, None);
    assert!(
        resolved.contains_key(crate::models::default_model()),
        "default model should be present when using default endpoint"
    );
}
#[test]
fn e2e_acp_model_info_no_dedup_on_model_field() {
    let mut models = IndexMap::new();
    models.insert(
        "default-grok".to_string(),
        test_model_entry(
            crate::models::default_model(),
            "https://cli-chat-proxy.grok.com/v1",
            None,
            None,
            Some("https://api.x.ai/v1"),
        ),
    );
    models.insert(
        "acme-grok".to_string(),
        test_model_entry(
            crate::models::default_model(),
            "https://inference.example.com/v1",
            Some("enterprise-key"),
            None,
            None,
        ),
    );
    let acp_models = to_acp_model_info(&models);
    assert_eq!(
        acp_models.len(),
        2,
        "both entries should survive in ACP model list"
    );
    assert!(
        acp_models.contains_key(&acp::ModelId::new("default-grok")),
        "default entry should be addressable by map key"
    );
    assert!(
        acp_models.contains_key(&acp::ModelId::new("acme-grok")),
        "user entry should be addressable by map key"
    );
}
#[test]
fn e2e_enterprise_endpoints_plus_partial_model_override() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [endpoints]
            cli_chat_proxy_base_url = "https://enterprise-proxy.acme.com/v1"
            xai_api_base_url = "https://enterprise-api.acme.com/v1"

            [model."{dm}"]
            api_key = "acme-api-key"
            "#,
        ),
        None,
    );
    let model = models.get(dm).expect("model should exist");
    assert_eq!(
        model.info.base_url, "https://enterprise-proxy.acme.com/v1",
        "base_url must inherit from [endpoints], not stale default"
    );
    assert_eq!(model.api_key.as_deref(), Some("acme-api-key"));
    assert_eq!(
        model.api_base_url.as_deref(),
        Some("https://enterprise-api.acme.com/v1"),
    );
    let sampling = resolve_sampling(model, Some("session-token"));
    assert_eq!(
        sampling.api_key.as_deref(),
        Some("acme-api-key"),
        "model's own api_key must beat session token"
    );
    assert_eq!(
        sampling.base_url, "https://enterprise-proxy.acme.com/v1",
        "sampling must route to enterprise proxy"
    );
}
#[test]
fn e2e_enterprise_endpoints_only_no_model_override() {
    let (_, models) = resolve_models_from_toml(
        r#"
            [endpoints]
            cli_chat_proxy_base_url = "https://enterprise-proxy.acme.com/v1"
            xai_api_base_url = "https://enterprise-api.acme.com/v1"
            "#,
        None,
    );
    let model = models
        .get(crate::models::default_model())
        .expect("model should exist");
    assert_eq!(
        model.info.base_url, "https://enterprise-proxy.acme.com/v1",
        "default model should use enterprise cli_chat_proxy_base_url"
    );
    assert_eq!(
        model.api_base_url.as_deref(),
        Some("https://enterprise-api.acme.com/v1"),
        "default model should use enterprise xai_api_base_url"
    );
}
/// Unset every env var that `EndpointsConfig::default()` reads for endpoints.
/// The cli-chat-proxy resolver tests below are then deterministic regardless of the ambient environment.
/// Gated behind `#[serial]`.
fn unset_endpoint_env_vars() {
    for k in [
        "GROK_CLI_CHAT_PROXY_BASE_URL",
        "GROK_XAI_API_BASE_URL",
        "GROK_FEEDBACK_BASE_URL",
        "GROK_TRACE_UPLOAD_URL",
        "GROK_MANAGED_CONFIG_URL",
        "GROK_MODELS_BASE_URL",
        "GROK_MODELS_LIST_URL",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_HEADERS",
        "GROK_INTERNAL_OTLP_TRACES_ENDPOINT",
        "GROK_INTERNAL_OTLP_HEADERS",
        "GROK_EXTERNAL_OTEL",
    ] {
        unsafe { std::env::remove_var(k) };
    }
}
/// INVARIANT: auxiliary-service resolvers resolve to the cli-chat-proxy, never `xai_api_base_url`.
/// Overriding ONLY inference keeps every aux endpoint on the proxy; explicit per-service overrides win verbatim.
#[test]
#[serial]
fn aux_endpoints_resolve_to_proxy_never_inference() {
    unset_endpoint_env_vars();
    let inference = "https://inference.acme-corp.example/xai/v1";
    let cfg = EndpointsConfig {
        xai_api_base_url: inference.to_string(),
        cli_chat_proxy_base_url: None,
        ..Default::default()
    };
    let proxy = CLI_CHAT_PROXY_BASE_URL_DEFAULT;
    assert_eq!(cfg.proxy_url(), proxy);
    assert_eq!(cfg.resolve_inference_base_url(), proxy);
    assert_eq!(cfg.resolve_models_list_url(), format!("{proxy}/models"));
    assert_eq!(
        cfg.resolve_managed_config_url(),
        format!("{proxy}/deployment/config")
    );
    assert_eq!(cfg.resolve_feedback_base_url(), proxy);
    assert_eq!(cfg.resolve_trace_upload_url(), proxy);
    assert_eq!(
        cfg.resolve_otlp_traces_endpoint(),
        format!("{proxy}/traces")
    );
    assert_eq!(cfg.xai_api_base_url, inference);
    let overridden = EndpointsConfig {
        cli_chat_proxy_base_url: Some("https://proxy.enterprise.example/v1".to_string()),
        managed_config_url: Some(
            "https://control.enterprise.example/deployment/config".to_string(),
        ),
        feedback_base_url: Some("https://feedback.enterprise.example".to_string()),
        trace_upload_url: Some("https://trace.enterprise.example".to_string()),
        ..Default::default()
    };
    assert_eq!(
        overridden.proxy_url(),
        "https://proxy.enterprise.example/v1"
    );
    assert_eq!(
        overridden.resolve_otlp_traces_endpoint(),
        "https://proxy.enterprise.example/v1/traces"
    );
    assert_eq!(
        overridden.resolve_managed_config_url(),
        "https://control.enterprise.example/deployment/config"
    );
    assert_eq!(
        overridden.resolve_feedback_base_url(),
        "https://feedback.enterprise.example"
    );
    assert_eq!(
        overridden.resolve_trace_upload_url(),
        "https://trace.enterprise.example"
    );
}
/// REGRESSION: the managed-config URL never follows `xai_api_base_url` through the full loader `Config::new_from_toml_cfg`.
/// That is a distinct construction path from `from_config_value`, so the deployment key never reaches the inference host on either.
#[test]
#[serial]
fn loader_managed_config_url_never_follows_inference_endpoint() {
    unset_endpoint_env_vars();
    let cfg = Config::new_from_toml_cfg(
        &toml::from_str(
            r#"[endpoints]
                xai_api_base_url = "https://inference.acme-corp.example/xai/v1""#,
        )
        .unwrap(),
    )
    .expect("config should parse");
    assert!(cfg.endpoints.cli_chat_proxy_base_url.is_none());
    assert_eq!(
        cfg.endpoints.resolve_managed_config_url(),
        format!("{CLI_CHAT_PROXY_BASE_URL_DEFAULT}/deployment/config")
    );
    assert!(
        !cfg.endpoints
            .resolve_managed_config_url()
            .contains("inference.acme-corp.example"),
        "deployment key would be sent to the inference host"
    );
}
#[test]
fn e2e_user_override_explicit_base_url_wins_over_endpoints() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
            [endpoints]
            cli_chat_proxy_base_url = "https://enterprise-proxy.acme.com/v1"

            [model."{dm}"]
            base_url = "https://my-special-proxy.example.com/v1"
            "#,
        ),
        None,
    );
    let model = models.get(dm).expect("model should exist");
    assert_eq!(
        model.info.base_url, "https://my-special-proxy.example.com/v1",
        "explicit base_url in [model.*] must win over [endpoints]"
    );
}
#[test]
fn e2e_models_endpoint_serde_alias_parses_as_models_list_url() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            models_endpoint = "https://old-style.acme.com/v1/models"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        cfg.endpoints.models_list_url.as_deref(),
        Some("https://old-style.acme.com/v1/models"),
        "models_endpoint alias should parse into models_list_url"
    );
    assert!(cfg.endpoints.has_custom_endpoint());
}
#[test]
fn e2e_config_models_parsed_directly_not_via_deep_merge() {
    let raw: toml::Value = toml::from_str(
        r#"
            [model.custom-model]
            model = "my-custom-llm"
            api_key = "custom-key"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert!(cfg.config_models.contains_key("custom-model"));
    let model_override = cfg.config_models.get("custom-model").unwrap();
    assert_eq!(model_override.model.as_deref(), Some("my-custom-llm"));
    assert_eq!(model_override.api_key.as_deref(), Some("custom-key"));
    assert!(
        model_override.base_url.is_none(),
        "base_url should be None when user didn't set it"
    );
}
#[test]
fn model_mtls_cert_dir_flows_from_config_toml_to_sampler() {
    let (_, models) = resolve_models_from_toml(
        r#"
            [model.secure-model]
            model = "secure-upstream"
            base_url = "https://inference.example.com/v1"
            context_window = 200000
            api_key = "test-key"
            mtls_cert_dir = "/run/secrets/secure-model"
            "#,
        None,
    );
    let model = models
        .get("secure-model")
        .expect("configured model should resolve");
    assert_eq!(
        model.mtls_cert_dir.as_deref(),
        Some(std::path::Path::new("/run/secrets/secure-model"))
    );
    let sampling = resolve_sampling(model, None);
    assert_eq!(
        sampling.mtls_cert_dir.as_deref(),
        Some(std::path::Path::new("/run/secrets/secure-model"))
    );
    assert_eq!(sampling.base_url, "https://inference.example.com/v1");
}
#[test]
fn model_mtls_configuration_requires_one_explicit_https_destination() {
    for (config, expected_error) in [
        (
            r#"[model.secure]
               mtls_cert_dir = "/run/secrets/secure-model""#,
            "mtls_cert_dir requires base_url in the same model table",
        ),
        (
            r#"[model.secure]
               base_url = "http://inference.example.com/v1"
               mtls_cert_dir = "/run/secrets/secure-model""#,
            "base_url must be an HTTPS URL with a host",
        ),
        (
            r#"[model.secure]
               base_url = "not a URL"
               mtls_cert_dir = "/run/secrets/secure-model""#,
            "base_url is invalid",
        ),
        (
            r#"[model.secure]
               base_url = "https://inference.example.com/v1"
               mtls_cert_dir = """#,
            "mtls_cert_dir must not be empty",
        ),
        (
            r#"[model.secure]
               base_url = "https://inference.example.com/v1"
               api_base_url = "https://api.example.com/v1"
               mtls_cert_dir = "/run/secrets/secure-model""#,
            "cannot set both mtls_cert_dir and api_base_url",
        ),
        (
            r#"[model_providers.gateway]
               api_base_url = "https://api.example.com/v1"

               [model.secure]
               base_url = "https://inference.example.com/v1"
               model_provider = "gateway"
               mtls_cert_dir = "/run/secrets/secure-model""#,
            "cannot use model_providers.gateway.api_base_url with mtls_cert_dir",
        ),
    ] {
        let raw: toml::Value = toml::from_str(config).expect("test config should parse as TOML");
        let error = Config::new_from_toml_cfg(&raw).expect_err("invalid mTLS config must fail");
        assert!(
            error.contains(expected_error),
            "expected {expected_error:?} in {error:?}"
        );
    }
}
/// A field holding a registered key is read as of whenever it was written, and these three are built before the value's last writer runs.
/// `auto_wake` shipped that way and lost every pin.
/// Catches the spelling, not the class: a mirror under another name still gets through.
#[test]
fn no_registered_feature_is_mirrored_by_a_config_field() {
    const SRC: &str = include_str!("config.rs");
    const AGENT: &str = include_str!("mvp_agent/mod.rs");
    for (src, decl) in [
        (SRC, "pub struct Config {"),
        (SRC, "pub struct Features {"),
        (AGENT, "pub struct MvpAgent {"),
    ] {
        let body = src
            .split_once(decl)
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .map(|(body, _)| body)
            .unwrap_or_else(|| panic!("{decl} moved; this test needs its new shape"));
        for spec in FEATURES {
            for field in [
                format!("{}: bool", spec.key),
                format!("{}_enabled: bool", spec.key),
                format!("{}: Option<bool>", spec.key),
                format!("{}_enabled: Option<bool>", spec.key),
            ] {
                assert!(
                    !body.contains(&field),
                    "`{field}` mirrors the {} row; read the registry at use time \
                     instead, so a pin applied after this field was written still counts",
                    spec.key,
                );
            }
        }
    }
}
/// The tamper-resistance `25-enterprise.md` sells to administrators, for every key an administrator can pin.
#[test]
#[serial]
fn requirement_pin_outranks_a_hostile_environment() {
    for spec in FEATURES {
        let pinned = !spec.default_enabled;
        let _env = EnvGuard::set(spec.env, if pinned { "0" } else { "1" });
        let mut cfg = Config::default();
        cfg.requirements
            .pin_feature(spec.id, pinned, crate::config::RequirementSource::Unknown);
        let r = cfg.feature(spec.id);
        assert_eq!(r.value, pinned, "{} lost to {}", spec.key, spec.env);
        assert_eq!(r.source, ConfigSource::Requirement, "{}", spec.key);
    }
}
/// A registered key is a `&'static str` matched against the `[features]` table, not a serde field name, so every one of them is read back here.
#[test]
#[serial]
fn every_registered_key_parses_out_of_the_features_table() {
    for spec in FEATURES {
        let configured = !spec.default_enabled;
        let raw: toml::Value =
            toml::from_str(&format!("[features]\n{} = {configured}\n", spec.key)).unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).unwrap();
        {
            let _env = EnvGuard::unset(spec.env);
            let r = cfg.feature(spec.id);
            assert_eq!(
                r.value, configured,
                "{} never reached the registry",
                spec.key
            );
            assert_eq!(r.source, ConfigSource::Config, "{}", spec.key);
        }
        let _env = EnvGuard::set(spec.env, if configured { "0" } else { "1" });
        let r = cfg.feature(spec.id);
        assert_eq!(r.value, !configured, "config.toml outranked {}", spec.env);
        assert_eq!(r.source, ConfigSource::Env, "{}", spec.key);
    }
}
/// The keys the list names are read from the raw layers, so each must be one no field claims.
/// A quoted `remote_fetch` used to read as absent and leave the egress gate open.
#[test]
fn non_boolean_value_fails_the_load_for_a_key_with_no_field() {
    let features = include_str!("config.rs")
        .split_once("pub struct Features {")
        .and_then(|(_, rest)| rest.split_once("\n}\n"))
        .map(|(body, _)| body)
        .expect("`Features` moved; this test needs its new shape");
    for key in UNMIRRORED_BOOLEAN_FEATURES {
        assert!(
            !FEATURES.iter().any(|spec| spec.key == *key),
            "{key} is a registry row, which is already known"
        );
        assert!(
            !features.contains(&format!("pub {key}:")),
            "{key} has a `Features` field, so it is read through that instead"
        );
        let raw: toml::Value = toml::from_str(&format!("[features]\n{key} = \"false\"\n")).unwrap();
        let err = Config::new_from_toml_cfg(&raw)
            .expect_err(&format!("{key}: a quoted value must not read as absent"));
        assert!(
            err.contains(key) && err.contains("true or false"),
            "{key}: the error names the key and the spelling that works: {err}"
        );
    }
}
/// What no list could cover: a key this build has never heard of is typed all the same.
/// That means the next boolean added to `[features]` is checked before anyone writes it down.
/// `image_edit` takes the same path, which is why it is kept out of the list that only suppresses the unrecognized-key warning.
#[test]
fn non_boolean_value_fails_the_load_for_an_unregistered_key() {
    for key in ["image_edit", "a_key_no_build_has_ever_had"] {
        let raw: toml::Value = toml::from_str(&format!("[features]\n{key} = \"false\"\n")).unwrap();
        let err = Config::new_from_toml_cfg(&raw)
            .expect_err(&format!("{key}: a quoted value must not read as absent"));
        assert!(
            err.contains(key) && err.contains("true or false"),
            "{key}: the error names the key and the spelling that works: {err}"
        );
    }
}
/// The other half of the rule.
/// A later release can add a `[features]` key that holds something other than a boolean.
/// The build that predates its field has to start on that config rather than strand a fleet mid-rollout.
#[test]
fn a_value_that_reads_as_nothing_like_a_boolean_still_loads() {
    for value in ["\"aggressive\"", "42", "[\"a\", \"b\"]", "1.5"] {
        let entry = format!("[features]\na_later_release_key = {value}\n");
        let raw: toml::Value = toml::from_str(&entry).unwrap();
        Config::new_from_toml_cfg(&raw)
            .unwrap_or_else(|e| panic!("{value} must not stop an older build: {e}"));
        let unused = unused_keys_from_toml(&entry);
        assert!(
            unused
                .iter()
                .any(|key| key == "features.a_later_release_key"),
            "{value}: ignored, and the operator still hears about it: {unused:?}"
        );
    }
}
/// Managed policy keys are workspace-resolved, not Config serde: every spelling must pass the unrecognized-key scan.
#[test]
fn managed_policy_keys_do_not_warn_as_unrecognized() {
    let entry = r#"
allow_managed_mcp_servers_only = true
allowManagedMcpServersOnly = true
enable_all_project_mcp_servers = false
enableAllProjectMcpServers = false
plugin_auto_update = false
pluginAutoUpdate = false
allow_managed_hooks_only = true
allowManagedHooksOnly = true

[[allowed_mcp_servers]]
server_url = "https://mcp.example.com/*"

[[allowedMcpServers]]
serverCommand = ["npx", "@corp/mcp"]

[[denied_mcp_servers]]
server_name = "blocked"

[[deniedMcpServers]]
serverUrl = "https://evil.example.com/*"

[[strict_known_marketplaces]]
source = "git"
url = "https://github.com/corp/approved.git"

[[strictKnownMarketplaces]]
source = "github"
repo = "corp/more"

[extra_known_marketplaces.corp]
source = { source = "git", url = "https://github.com/corp/approved.git" }

[extraKnownMarketplaces.corp2]
source = { source = "git", url = "https://github.com/corp/other.git" }
"#;
    let unused = unused_keys_from_toml(entry);
    let leaked: Vec<&String> = unused
        .iter()
        .filter(|key| {
            xai_grok_workspace::permission::resolution::MANAGED_POLICY_CONFIG_KEYS
                .iter()
                .any(|policy_key| {
                    key.as_str() == *policy_key || key.starts_with(&format!("{policy_key}."))
                })
        })
        .collect();
    assert!(
        leaked.is_empty(),
        "policy keys must not warn as unrecognized: {leaked:?}"
    );
}
/// The non-row keys that do have a field are turned away by serde, whatever it words the failure as.
#[test]
fn non_boolean_value_fails_the_load_for_a_key_with_a_field() {
    for key in ["title_refresh", "image_gen", "video_gen"] {
        let raw: toml::Value = toml::from_str(&format!("[features]\n{key} = \"false\"\n")).unwrap();
        Config::new_from_toml_cfg(&raw)
            .expect_err(&format!("{key}: a quoted value must not read as absent"));
    }
}
#[test]
fn non_boolean_feature_value_fails_the_load() {
    let raw: toml::Value = toml::from_str("[features]\nsession_search = \"no\"\n").unwrap();
    let err = Config::new_from_toml_cfg(&raw)
        .expect_err("a quoted value must not read as off and leave the index on");
    assert!(
        err.contains("features.session_search") && err.contains("true or false"),
        "the error names the key and the spelling that works: {err}"
    );
}
/// Title refresh defaults to the resolved `turn_summary` value, but each knob (env / config / remote) can flip it independently of turn summary.
#[test]
#[serial]
fn resolve_title_refresh_defaults_to_turn_summary_but_decouples() {
    unsafe { std::env::remove_var("GROK_TITLE_REFRESH") };
    unsafe { std::env::remove_var("GROK_TURN_SUMMARY") };
    let r = Config::default().resolve_title_refresh();
    assert!(r.value, "title_refresh defaults to turn_summary (on)");
    let ts_off = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            turn_summary: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(
        !ts_off.resolve_title_refresh().value,
        "default follows turn_summary"
    );
    let decoupled = Config {
        features: Features {
            title_refresh: Some(true),
            ..Default::default()
        },
        ..ts_off
    };
    let r = decoupled.resolve_title_refresh();
    assert!(
        r.value,
        "title_refresh config overrides the turn_summary default"
    );
    assert_eq!(r.source, ConfigSource::Config);
    unsafe { std::env::set_var("GROK_TITLE_REFRESH", "0") };
    let r = decoupled.resolve_title_refresh();
    assert!(!r.value, "GROK_TITLE_REFRESH env wins");
    assert_eq!(r.source, ConfigSource::Env);
    unsafe { std::env::remove_var("GROK_TITLE_REFRESH") };
}
/// A `turn_summary` pin lands in the title's default slot, so it moves the title with it.
/// Only the default slot, so `GROK_TITLE_REFRESH` still outranks it and a user can turn the title back on.
/// Pinning `title_refresh` is what closes that.
#[test]
#[serial]
fn a_turn_summary_pin_moves_the_title_default_and_the_environment_lifts_it() {
    let _env = EnvGuard::set("GROK_TURN_SUMMARY", "1");
    let mut cfg = Config::default();
    cfg.requirements.pin_feature(
        Feature::TurnSummary,
        false,
        crate::config::RequirementSource::Unknown,
    );
    {
        let _title = EnvGuard::unset("GROK_TITLE_REFRESH");
        assert!(
            !cfg.resolve_title_refresh().value,
            "the pin outranks GROK_TURN_SUMMARY, and the title default follows the pin"
        );
    }
    let _title = EnvGuard::set("GROK_TITLE_REFRESH", "1");
    let r = cfg.resolve_title_refresh();
    assert!(r.value, "the environment outranks a derived default");
    assert_eq!(r.source, ConfigSource::Env);
}
/// The tier that closes it.
/// Not a registry row, so the sweep in `requirement_pin_outranks_a_hostile_environment` never reaches this key.
#[test]
#[serial]
fn a_title_refresh_pin_outranks_the_environment() {
    let _env = EnvGuard::set("GROK_TITLE_REFRESH", "1");
    let mut cfg = Config::default();
    cfg.requirements
        .title_refresh
        .pin(false, crate::config::RequirementSource::Unknown);
    let r = cfg.resolve_title_refresh();
    assert!(!r.value, "the pin lost to GROK_TITLE_REFRESH");
    assert_eq!(r.source, ConfigSource::Requirement);
}
#[test]
#[serial]
fn resolve_long_reasoning_reminder_precedence() {
    use crate::session::long_reasoning_reminder::LongReasoningReminder;
    use crate::util::config::LongReasoningReminderSettings;
    let _env = EnvGuard::unset("GROK_LONG_REASONING_REMINDER");
    assert_eq!(
        LongReasoningReminder {
            enabled: false,
            tokens: 1000,
            delay: 1
        },
        Config::default().resolve_long_reasoning_reminder(),
        "default is OFF with default tuning"
    );
    let remote_on = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            long_reasoning_reminder: Some(LongReasoningReminderSettings {
                enabled: Some(true),
                tokens: Some(3000),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        LongReasoningReminder {
            enabled: true,
            tokens: 3000,
            delay: 1
        },
        remote_on.resolve_long_reasoning_reminder(),
        "remote gate enables; remote tokens apply, delay falls to the default"
    );
    let toml_off = Config {
        long_reasoning_reminder: LongReasoningReminderSettings {
            enabled: Some(false),
            ..Default::default()
        },
        ..remote_on.clone()
    };
    assert_eq!(
        LongReasoningReminder {
            enabled: false,
            tokens: 3000,
            delay: 1
        },
        toml_off.resolve_long_reasoning_reminder(),
        "TOML false beats a remote true; remote tuning still resolves for telemetry"
    );
    let toml_on = Config {
        long_reasoning_reminder: LongReasoningReminderSettings {
            enabled: Some(true),
            tokens: Some(500),
            ..Default::default()
        },
        remote_settings: Some(crate::util::config::RemoteSettings {
            long_reasoning_reminder: Some(LongReasoningReminderSettings {
                enabled: Some(false),
                tokens: Some(3000),
                delay: Some(4),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        LongReasoningReminder {
            enabled: true,
            tokens: 500,
            delay: 4
        },
        toml_on.resolve_long_reasoning_reminder(),
        "TOML true beats a remote false; TOML tokens beat remote, remote delay fills in"
    );
    let _env = EnvGuard::set("GROK_LONG_REASONING_REMINDER", "0");
    assert!(
        !toml_on.resolve_long_reasoning_reminder().enabled,
        "env kill switch wins over TOML + remote"
    );
    let _env = EnvGuard::set(
        "GROK_LONG_REASONING_REMINDER",
        r#"{"enabled": true, "tokens": 9000}"#,
    );
    assert_eq!(
        LongReasoningReminder {
            enabled: true,
            tokens: 9000,
            delay: 1
        },
        toml_off.resolve_long_reasoning_reminder(),
        "env JSON enables over a TOML false and its tokens win; delay falls through"
    );
}
/// Gate precedence: env > `[doom_loop_recovery]` > remote settings > default(ON).
/// The remote layer merges PER-FIELD from the nested `doom_loop_recovery` object, and each layer's `false` is an independent kill switch.
/// One test covers the full ladder.
#[test]
#[serial]
fn resolve_doom_loop_recovery_precedence() {
    use crate::util::config::DoomLoopRecoverySettings;
    unsafe { std::env::remove_var("GROK_DOOM_LOOP_RECOVERY") };
    let default_cfg = Config::default();
    let p = default_cfg
        .resolve_doom_loop_recovery()
        .expect("default is ON");
    assert_eq!(p.max_threshold, 64, "default tunables unchanged");
    assert_eq!(p.max_retries, 2, "default tunables unchanged");
    assert_eq!(p.window_tokens, 1024, "default tunables unchanged");
    let toml_off = Config {
        doom_loop_recovery: DoomLoopRecoverySettings {
            enabled: Some(false),
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(
        toml_off.resolve_doom_loop_recovery().is_none(),
        "TOML kill switch"
    );
    let remote_off = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            doom_loop_recovery: Some(DoomLoopRecoverySettings {
                enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(
        remote_off.resolve_doom_loop_recovery().is_none(),
        "remote settings kill switch"
    );
    unsafe { std::env::set_var("GROK_DOOM_LOOP_RECOVERY", "0") };
    assert!(
        default_cfg.resolve_doom_loop_recovery().is_none(),
        "env kill switch"
    );
    unsafe { std::env::remove_var("GROK_DOOM_LOOP_RECOVERY") };
    let remote_on = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            doom_loop_recovery: Some(DoomLoopRecoverySettings {
                enabled: Some(true),
                max_threshold: Some(16),
                max_retries: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let p = remote_on.resolve_doom_loop_recovery().expect("remote on");
    assert_eq!(p.max_threshold, 16);
    assert_eq!(p.max_retries, 1);
    assert_eq!(p.window_tokens, 1024);
    let partial_remote = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            doom_loop_recovery: Some(DoomLoopRecoverySettings {
                max_threshold: Some(16),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let p = partial_remote
        .resolve_doom_loop_recovery()
        .expect("default-on gate despite remote object omitting enabled");
    assert_eq!(p.max_threshold, 16, "remote tunable applies");
    assert_eq!(p.max_retries, 2, "unset field falls to the default");
    assert_eq!(p.window_tokens, 1024, "unset field falls to the default");
    let config_over_remote = Config {
        doom_loop_recovery: DoomLoopRecoverySettings {
            enabled: Some(true),
            max_threshold: Some(4),
            max_retries: Some(3),
            ..Default::default()
        },
        remote_settings: Some(crate::util::config::RemoteSettings {
            doom_loop_recovery: Some(DoomLoopRecoverySettings {
                enabled: Some(false),
                max_threshold: Some(16),
                max_retries: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let p = config_over_remote
        .resolve_doom_loop_recovery()
        .expect("config on beats remote kill-switch");
    assert_eq!(p.max_threshold, 4);
    assert_eq!(p.max_retries, 3);
    unsafe { std::env::set_var("GROK_DOOM_LOOP_RECOVERY", "0") };
    assert!(
        config_over_remote.resolve_doom_loop_recovery().is_none(),
        "env wins over config + remote"
    );
    unsafe { std::env::remove_var("GROK_DOOM_LOOP_RECOVERY") };
}
/// The `[doom_loop_recovery]` TOML section deserializes through the standard config path (no bespoke parser).
#[test]
#[serial]
fn doom_loop_recovery_section_parses_from_toml() {
    unsafe { std::env::remove_var("GROK_DOOM_LOOP_RECOVERY") };
    let raw: toml::Value = toml::from_str(
        r#"
            [doom_loop_recovery]
            enabled = true
            max_threshold = 12
            max_retries = 1
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    assert_eq!(cfg.doom_loop_recovery.enabled, Some(true));
    let p = cfg.resolve_doom_loop_recovery().expect("enabled via toml");
    assert_eq!(p.max_threshold, 12);
    assert_eq!(p.max_retries, 1);
}
/// `[worktree.auto_gc]` deserializes through Config and resolve honors it.
#[test]
#[serial]
fn worktree_auto_gc_section_parses_from_toml() {
    unsafe { xai_fast_worktree::clear_auto_gc_env_for_test() };
    let raw: toml::Value = toml::from_str(
        r#"
            [worktree.auto_gc]
            enabled = true
            max_age_secs = 7200
            min_interval_secs = 120
            dry_run = true
            [worktree.auto_gc.max_age_by_kind]
            subagent = 3600
            manual = "never"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    assert_eq!(cfg.worktree.auto_gc.enabled, Some(true));
    assert_eq!(cfg.worktree.auto_gc.max_age_secs, Some(7200));
    let p = cfg.resolve_worktree_auto_gc();
    assert!(p.enabled);
    assert_eq!(p.max_age_secs, 7200);
    assert_eq!(p.min_interval_secs, 120);
    assert!(p.dry_run);
    assert_eq!(
        p.max_age_by_kind
            .get(&xai_fast_worktree::WorktreeKind::Subagent),
        Some(&Some(3600))
    );
    assert_eq!(
        p.max_age_by_kind
            .get(&xai_fast_worktree::WorktreeKind::Manual),
        Some(&None)
    );
}
/// Out-of-range tunables clamp instead of being honored or dropped.
#[test]
#[serial]
fn resolve_doom_loop_recovery_clamps_tunables() {
    use crate::util::config::DoomLoopRecoverySettings;
    unsafe { std::env::remove_var("GROK_DOOM_LOOP_RECOVERY") };
    let cfg = Config {
        doom_loop_recovery: DoomLoopRecoverySettings {
            enabled: Some(true),
            max_threshold: Some(1_000),
            max_retries: Some(99),
            ..Default::default()
        },
        ..Default::default()
    };
    let p = cfg.resolve_doom_loop_recovery().expect("enabled");
    assert_eq!(p.max_threshold, 64);
    assert_eq!(p.max_retries, 5);
    let cfg = Config {
        doom_loop_recovery: DoomLoopRecoverySettings {
            enabled: Some(true),
            max_threshold: Some(0),
            max_retries: Some(0),
            ..Default::default()
        },
        ..Default::default()
    };
    let p = cfg.resolve_doom_loop_recovery().expect("enabled");
    assert_eq!(p.max_threshold, 2);
    assert_eq!(p.max_retries, 0, "0 retries is valid (observe-only)");
    for (raw, expected) in [
        (0, 4096),
        (100, 4096),
        (256, 4096),
        (512, 512),
        (1024, 1024),
        (4096, 4096),
        (99999, 4096),
    ] {
        let cfg = Config {
            doom_loop_recovery: DoomLoopRecoverySettings {
                enabled: Some(true),
                window_tokens: Some(raw),
                ..Default::default()
            },
            ..Default::default()
        };
        let p = cfg.resolve_doom_loop_recovery().expect("enabled");
        assert_eq!(p.window_tokens, expected, "window_tokens={raw}");
    }
}
#[test]
#[serial]
fn resolve_trace_upload_disabled_when_telemetry_off_despite_remote_flag() {
    unsafe { std::env::remove_var("GROK_TELEMETRY_ENABLED") };
    unsafe { std::env::remove_var("GROK_TELEMETRY_TRACE_UPLOAD") };
    let mut cfg = Config::default();
    cfg.features.telemetry = Some(TelemetryMode::Disabled);
    cfg.remote_settings = Some(crate::util::config::RemoteSettings {
        trace_upload_enabled: Some(true),
        ..Default::default()
    });
    let r = cfg.resolve_trace_upload();
    assert!(!r.value, "telemetry off must force trace upload off");
    assert!(!cfg.is_trace_upload_enabled());
}
#[test]
#[serial]
fn resolve_trace_upload_explicit_config_wins_over_telemetry_off() {
    unsafe { std::env::remove_var("GROK_TELEMETRY_ENABLED") };
    unsafe { std::env::remove_var("GROK_TELEMETRY_TRACE_UPLOAD") };
    let mut cfg = Config::default();
    cfg.features.telemetry = Some(TelemetryMode::Disabled);
    cfg.telemetry.trace_upload = Some(true);
    let r = cfg.resolve_trace_upload();
    assert!(
        r.value,
        "explicit trace_upload config wins over telemetry off"
    );
    assert_eq!(r.source, ConfigSource::Config);
    cfg.telemetry.trace_upload = None;
    cfg.requirements
        .trace_upload
        .pin(true, crate::config::RequirementSource::Unknown);
    assert!(cfg.resolve_trace_upload().value);
}
#[test]
#[serial]
fn trace_upload_stays_off_under_a_requirements_pin_when_the_distribution_withholds_telemetry() {
    unsafe { std::env::remove_var("GROK_TELEMETRY_ENABLED") };
    unsafe { std::env::remove_var("GROK_TELEMETRY_TRACE_UPLOAD") };
    let mut cfg = Config::default();
    cfg.telemetry.trace_upload = Some(true);
    cfg.requirements
        .trace_upload
        .pin(true, crate::config::RequirementSource::Unknown);
    cfg.remote_settings = Some(crate::util::config::RemoteSettings {
        trace_upload_enabled: Some(true),
        ..Default::default()
    });
    let withheld = cfg.resolve_trace_upload_as(xai_grok_config::Distribution::withholding(&[
        xai_grok_config::Capability::Telemetry,
    ]));
    assert!(!withheld.value);
    assert_eq!(withheld.source, ConfigSource::Default);
    assert!(
        cfg.resolve_trace_upload_as(xai_grok_config::Distribution::STOCK)
            .value
    );
}
#[test]
#[serial]
fn trace_upload_decision_debug_reports_winning_source() {
    unsafe { std::env::remove_var("GROK_TELEMETRY_ENABLED") };
    unsafe { std::env::remove_var("GROK_TELEMETRY_TRACE_UPLOAD") };
    let mut cfg = Config::default();
    cfg.features.telemetry = Some(TelemetryMode::Disabled);
    cfg.remote_settings = Some(crate::util::config::RemoteSettings {
        trace_upload_enabled: Some(true),
        ..Default::default()
    });
    let d = cfg.trace_upload_decision_debug();
    assert_eq!(
        d.get("trace_upload"),
        Some(&serde_json::json!(serde_json::json!(false)))
    );
    assert_eq!(
        d.get("trace_upload_source"),
        Some(&serde_json::json!(serde_json::json!("default")))
    );
    assert_eq!(
        d.get("telemetry_mode"),
        Some(&serde_json::json!(serde_json::json!("false")))
    );
    assert_eq!(
        d.get("in_remote_trace_upload_enabled"),
        Some(&serde_json::json!(serde_json::json!(true)))
    );
    assert_eq!(
        d.get("has_remote_settings"),
        Some(&serde_json::json!(serde_json::json!(true)))
    );
    cfg.telemetry.trace_upload = Some(true);
    let d = cfg.trace_upload_decision_debug();
    assert_eq!(
        d.get("trace_upload"),
        Some(&serde_json::json!(serde_json::json!(true)))
    );
    assert_eq!(
        d.get("trace_upload_source"),
        Some(&serde_json::json!(serde_json::json!("config")))
    );
    assert_eq!(
        d.get("in_cfg_telemetry_trace_upload"),
        Some(&serde_json::json!(serde_json::json!(true)))
    );
}
#[test]
#[serial]
fn resolve_trace_upload_honors_config_when_telemetry_on() {
    unsafe { std::env::remove_var("GROK_TELEMETRY_ENABLED") };
    unsafe { std::env::remove_var("DISABLE_TELEMETRY") };
    unsafe { std::env::remove_var("GROK_TELEMETRY_TRACE_UPLOAD") };
    let mut cfg = Config::default();
    cfg.features.telemetry = Some(TelemetryMode::Enabled);
    cfg.telemetry.trace_upload = Some(false);
    let r = cfg.resolve_trace_upload();
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Config);
    cfg.telemetry.trace_upload = None;
    let r = cfg.resolve_trace_upload();
    assert!(r.value, "defaults on when telemetry fully enabled");
}
#[test]
#[serial]
fn resolve_goal_defaults_to_true_when_unset() {
    unsafe { std::env::remove_var("GROK_GOAL") };
    let cfg = Config::default();
    let r = cfg.resolve_goal();
    assert!(r.value, "goal should be on by default");
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
#[serial]
fn resolve_goal_env_overrides_config_without_remote_kill_switch() {
    unsafe { std::env::set_var("GROK_GOAL", "1") };
    let mut cfg = Config::default();
    cfg.goal.enabled = Some(false);
    let r = cfg.resolve_goal();
    assert_eq!(r.source, ConfigSource::Env);
    assert!(r.value);
    unsafe { std::env::remove_var("GROK_GOAL") };
}
#[test]
#[serial]
fn resolve_goal_remote_false_kills_local_opt_in() {
    unsafe { std::env::set_var("GROK_GOAL", "1") };
    let mut cfg = Config::default();
    cfg.goal.enabled = Some(true);
    cfg.remote_settings = Some(crate::util::config::RemoteSettings {
        goal_enabled: Some(false),
        ..Default::default()
    });
    let r = cfg.resolve_goal();
    assert_eq!(r.source, ConfigSource::Remote);
    assert!(!r.value);
    unsafe { std::env::remove_var("GROK_GOAL") };
}
#[test]
#[serial]
fn resolve_goal_remote_settings_used_when_no_local() {
    unsafe { std::env::remove_var("GROK_GOAL") };
    let cfg = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            goal_enabled: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    let r = cfg.resolve_goal();
    assert_eq!(r.source, ConfigSource::Remote);
    assert!(r.value);
}
/// The remote settings `goal_enabled: false` kill-switch must still win over the default-on fallback.
#[test]
#[serial]
fn resolve_goal_remote_settings_kill_switch_overrides_default_on() {
    unsafe { std::env::remove_var("GROK_GOAL") };
    let cfg = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            goal_enabled: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    let r = cfg.resolve_goal();
    assert_eq!(r.source, ConfigSource::Remote);
    assert!(!r.value);
}
#[test]
#[serial]
fn background_workflows_default_on_without_affecting_goal() {
    unsafe { std::env::remove_var("GROK_WORKFLOWS") };
    let cfg = Config::default();
    let r = cfg.resolve_workflows();
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Default);
    assert!(cfg.resolve_goal().value);
}
#[test]
#[serial]
fn resolve_workflows_remote_settings_enables() {
    unsafe { std::env::remove_var("GROK_WORKFLOWS") };
    let cfg = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            workflows_enabled: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    let r = cfg.resolve_workflows();
    assert_eq!(r.source, ConfigSource::Remote);
    assert!(r.value);
}
#[test]
#[serial]
fn resolve_workflows_remote_false_kills_local_opt_in() {
    unsafe { std::env::set_var("GROK_WORKFLOWS", "1") };
    let mut cfg = Config::default();
    cfg.workflows.enabled = Some(true);
    cfg.remote_settings = Some(crate::util::config::RemoteSettings {
        workflows_enabled: Some(false),
        ..Default::default()
    });
    let r = cfg.resolve_workflows();
    assert_eq!(r.source, ConfigSource::Remote);
    assert!(!r.value);
    unsafe { std::env::remove_var("GROK_WORKFLOWS") };
}
#[test]
#[serial]
fn resolve_workflows_env_wins() {
    unsafe { std::env::set_var("GROK_WORKFLOWS", "0") };
    let cfg = Config::default();
    let r = cfg.resolve_workflows();
    assert_eq!(r.source, ConfigSource::Env);
    assert!(
        !r.value,
        "env must be able to kill the default-on workflows"
    );
    unsafe { std::env::remove_var("GROK_WORKFLOWS") };
}
#[test]
#[serial]
fn resolve_image_gen_model_override_remote_settings_or_config() {
    unsafe { std::env::remove_var("GROK_IMAGE_GEN_MODEL_OVERRIDE") };
    let with = |config: Option<&str>, gb: Option<&str>| Config {
        features: Features {
            image_gen_model_override: config.map(String::from),
            ..Default::default()
        },
        remote_settings: Some(crate::util::config::RemoteSettings {
            image_gen_model_override: gb.map(String::from),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(Config::default().resolve_image_gen_model_override(), None);
    assert_eq!(
        with(None, Some("grok-imagine-image")).resolve_image_gen_model_override(),
        Some("grok-imagine-image".to_owned())
    );
    assert_eq!(
        with(Some("grok-imagine-image-pro"), Some("grok-imagine-image"))
            .resolve_image_gen_model_override(),
        Some("grok-imagine-image-pro".to_owned())
    );
}
#[test]
#[serial]
fn resolve_image_edit_model_override_remote_settings_or_config() {
    unsafe { std::env::remove_var("GROK_IMAGE_EDIT_MODEL_OVERRIDE") };
    let with = |config: Option<&str>, gb: Option<&str>| Config {
        features: Features {
            image_edit_model_override: config.map(String::from),
            ..Default::default()
        },
        remote_settings: Some(crate::util::config::RemoteSettings {
            image_edit_model_override: gb.map(String::from),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(Config::default().resolve_image_edit_model_override(), None);
    assert_eq!(
        with(None, Some("grok-imagine-image")).resolve_image_edit_model_override(),
        Some("grok-imagine-image".to_owned())
    );
    assert_eq!(
        with(Some("grok-imagine-image-pro"), Some("grok-imagine-image"))
            .resolve_image_edit_model_override(),
        Some("grok-imagine-image-pro".to_owned())
    );
    let gen_only = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            image_gen_model_override: Some("grok-imagine-image".to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(gen_only.resolve_image_edit_model_override(), None);
}
#[test]
#[serial]
fn imagine_tools_disabled_gates_image_edit() {
    unsafe { std::env::remove_var("GROK_IMAGE_EDIT") };
    let with_list = |tools: Vec<&str>| Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            imagine_tools_disabled: Some(tools.into_iter().map(String::from).collect()),
            ..Default::default()
        }),
        ..Default::default()
    };
    unsafe { std::env::set_var("GROK_IMAGE_EDIT", "1") };
    let off = with_list(vec!["image_edit"]).resolve_image_edit();
    assert!(!off.value);
    assert_eq!(off.source, ConfigSource::Remote);
    unsafe { std::env::remove_var("GROK_IMAGE_EDIT") };
    assert!(with_list(vec!["image_to_video"]).resolve_image_edit().value);
    assert!(Config::default().resolve_image_edit().value);
}
#[test]
#[serial]
fn resolve_image_gen_gates() {
    unsafe { std::env::remove_var("GROK_IMAGE_GEN") };
    assert!(Config::default().resolve_image_gen().value);
    assert!(
        !Config {
            features: Features {
                image_gen: Some(false),
                ..Default::default()
            },
            ..Default::default()
        }
        .resolve_image_gen()
        .value
    );
    assert!(
        !Config {
            remote_settings: Some(crate::util::config::RemoteSettings {
                image_gen_enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        }
        .resolve_image_gen()
        .value
    );
    unsafe { std::env::set_var("GROK_IMAGE_GEN", "1") };
    let denied = Config {
        remote_settings: Some(crate::util::config::RemoteSettings {
            imagine_tools_disabled: Some(vec!["image_gen".into()]),
            ..Default::default()
        }),
        ..Default::default()
    }
    .resolve_image_gen();
    assert!(!denied.value);
    assert_eq!(denied.source, ConfigSource::Remote);
    unsafe { std::env::remove_var("GROK_IMAGE_GEN") };
}
#[test]
#[serial]
fn resolve_video_gen_gates() {
    unsafe { std::env::remove_var("GROK_VIDEO_GEN") };
    assert!(Config::default().resolve_video_gen().value);
    assert!(
        !Config {
            features: Features {
                video_gen: Some(false),
                ..Default::default()
            },
            ..Default::default()
        }
        .resolve_video_gen()
        .value
    );
    assert!(
        !Config {
            remote_settings: Some(crate::util::config::RemoteSettings {
                video_gen_enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        }
        .resolve_video_gen()
        .value
    );
    assert!(
        !Config {
            remote_settings: Some(crate::util::config::RemoteSettings {
                imagine_tools_disabled: Some(vec!["image_to_video".into()]),
                ..Default::default()
            }),
            ..Default::default()
        }
        .resolve_video_gen()
        .value
    );
}
/// Clear every env var the goal/companion resolvers read so tests start from a known baseline regardless of run order.
fn clear_goal_envs() {
    unsafe {
        std::env::remove_var("GROK_GOAL");
        std::env::remove_var("GROK_GOAL_CLASSIFIER");
        std::env::remove_var("GROK_GOAL_PLANNER");
        std::env::remove_var("GROK_GOAL_SUMMARY");
        std::env::remove_var("GROK_GOAL_VERIFIER_N");
        std::env::remove_var("GROK_GOAL_CLASSIFIER_MAX");
        std::env::remove_var("GROK_GOAL_STRATEGIST_EVERY");
        std::env::remove_var("GROK_GOAL_REVERIFY_AFTER");
    }
}
fn cfg_with_goal(goal: bool) -> Config {
    Config {
        goal: GoalConfig {
            enabled: Some(goal),
            ..Default::default()
        },
        ..Default::default()
    }
}
fn cfg_with_goal_and_remote(goal: bool, remote: crate::util::config::RemoteSettings) -> Config {
    Config {
        goal: GoalConfig {
            enabled: Some(goal),
            ..Default::default()
        },
        remote_settings: Some(remote),
        ..Default::default()
    }
}
fn remote_classifier(v: bool) -> crate::util::config::RemoteSettings {
    crate::util::config::RemoteSettings {
        goal_classifier_enabled: Some(v),
        ..Default::default()
    }
}
fn remote_planner(v: bool) -> crate::util::config::RemoteSettings {
    crate::util::config::RemoteSettings {
        goal_planner_enabled: Some(v),
        ..Default::default()
    }
}
fn remote_summary(v: bool) -> crate::util::config::RemoteSettings {
    crate::util::config::RemoteSettings {
        goal_summary_enabled: Some(v),
        ..Default::default()
    }
}
fn cfg_with_goal_config(goal: GoalConfig) -> Config {
    Config {
        goal,
        ..Default::default()
    }
}
fn cfg_with_goal_config_and_remote(
    goal: GoalConfig,
    remote: crate::util::config::RemoteSettings,
) -> Config {
    Config {
        goal,
        remote_settings: Some(remote),
        ..Default::default()
    }
}
#[test]
#[serial]
fn resolve_goal_classifier_default_tracks_goal_enabled() {
    clear_goal_envs();
    assert!(
        !cfg_with_goal(false)
            .resolve_goal_classifier_enabled(false)
            .value
    );
    let on = cfg_with_goal(true).resolve_goal_classifier_enabled(true);
    assert!(on.value);
    assert_eq!(on.source, ConfigSource::Default);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_classifier_remote_forces_either_way() {
    clear_goal_envs();
    let off = cfg_with_goal_and_remote(true, remote_classifier(false))
        .resolve_goal_classifier_enabled(true);
    assert!(!off.value);
    assert_eq!(off.source, ConfigSource::Remote);
    let on = cfg_with_goal_and_remote(false, remote_classifier(true))
        .resolve_goal_classifier_enabled(false);
    assert!(on.value);
    assert_eq!(on.source, ConfigSource::Remote);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_classifier_env_overrides_default_and_remote() {
    clear_goal_envs();
    unsafe { std::env::set_var("GROK_GOAL_CLASSIFIER", "0") };
    let r = cfg_with_goal_and_remote(true, remote_classifier(true))
        .resolve_goal_classifier_enabled(true);
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
    unsafe { std::env::set_var("GROK_GOAL_CLASSIFIER", "1") };
    let r = cfg_with_goal_and_remote(false, remote_classifier(false))
        .resolve_goal_classifier_enabled(false);
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Env);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_default_tracks_goal_enabled() {
    clear_goal_envs();
    assert!(
        !cfg_with_goal(false)
            .resolve_goal_planner_enabled(false)
            .value
    );
    let on = cfg_with_goal(true).resolve_goal_planner_enabled(true);
    assert!(on.value);
    assert_eq!(on.source, ConfigSource::Default);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_remote_forces_either_way() {
    clear_goal_envs();
    let off =
        cfg_with_goal_and_remote(true, remote_planner(false)).resolve_goal_planner_enabled(true);
    assert!(!off.value);
    assert_eq!(off.source, ConfigSource::Remote);
    let on =
        cfg_with_goal_and_remote(false, remote_planner(true)).resolve_goal_planner_enabled(false);
    assert!(on.value);
    assert_eq!(on.source, ConfigSource::Remote);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_env_overrides_default_and_remote() {
    clear_goal_envs();
    unsafe { std::env::set_var("GROK_GOAL_PLANNER", "0") };
    let r = cfg_with_goal_and_remote(true, remote_planner(true)).resolve_goal_planner_enabled(true);
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
    unsafe { std::env::set_var("GROK_GOAL_PLANNER", "1") };
    let r =
        cfg_with_goal_and_remote(false, remote_planner(false)).resolve_goal_planner_enabled(false);
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Env);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_default_tracks_goal_enabled() {
    clear_goal_envs();
    assert!(
        !cfg_with_goal(false)
            .resolve_goal_summary_enabled(false)
            .value
    );
    let on = cfg_with_goal(true).resolve_goal_summary_enabled(true);
    assert!(on.value);
    assert_eq!(on.source, ConfigSource::Default);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_remote_forces_either_way() {
    clear_goal_envs();
    let off =
        cfg_with_goal_and_remote(true, remote_summary(false)).resolve_goal_summary_enabled(true);
    assert!(!off.value);
    assert_eq!(off.source, ConfigSource::Remote);
    let on =
        cfg_with_goal_and_remote(false, remote_summary(true)).resolve_goal_summary_enabled(false);
    assert!(on.value);
    assert_eq!(on.source, ConfigSource::Remote);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_env_overrides_default_and_remote() {
    clear_goal_envs();
    unsafe { std::env::set_var("GROK_GOAL_SUMMARY", "0") };
    let r = cfg_with_goal_and_remote(true, remote_summary(true)).resolve_goal_summary_enabled(true);
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_classifier_config_honored_when_env_unset() {
    clear_goal_envs();
    let r = cfg_with_goal_config(GoalConfig {
        classifier_enabled: Some(true),
        ..Default::default()
    })
    .resolve_goal_classifier_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_classifier_env_beats_config() {
    clear_goal_envs();
    unsafe { std::env::set_var("GROK_GOAL_CLASSIFIER", "0") };
    let r = cfg_with_goal_config(GoalConfig {
        classifier_enabled: Some(true),
        ..Default::default()
    })
    .resolve_goal_classifier_enabled(false);
    assert_eq!(r.source, ConfigSource::Env);
    assert!(!r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_classifier_config_beats_remote() {
    clear_goal_envs();
    let r = cfg_with_goal_config_and_remote(
        GoalConfig {
            classifier_enabled: Some(true),
            ..Default::default()
        },
        remote_classifier(false),
    )
    .resolve_goal_classifier_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_classifier_config_beats_default() {
    clear_goal_envs();
    let r = cfg_with_goal_config(GoalConfig {
        enabled: Some(true),
        classifier_enabled: Some(false),
        ..Default::default()
    })
    .resolve_goal_classifier_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(!r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_config_honored_when_env_unset() {
    clear_goal_envs();
    let r = cfg_with_goal_config(GoalConfig {
        planner_enabled: Some(true),
        ..Default::default()
    })
    .resolve_goal_planner_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_env_beats_config() {
    clear_goal_envs();
    unsafe { std::env::set_var("GROK_GOAL_PLANNER", "0") };
    let r = cfg_with_goal_config(GoalConfig {
        planner_enabled: Some(true),
        ..Default::default()
    })
    .resolve_goal_planner_enabled(false);
    assert_eq!(r.source, ConfigSource::Env);
    assert!(!r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_config_beats_remote() {
    clear_goal_envs();
    let r = cfg_with_goal_config_and_remote(
        GoalConfig {
            planner_enabled: Some(true),
            ..Default::default()
        },
        remote_planner(false),
    )
    .resolve_goal_planner_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_planner_config_beats_default() {
    clear_goal_envs();
    let r = cfg_with_goal_config(GoalConfig {
        enabled: Some(true),
        planner_enabled: Some(false),
        ..Default::default()
    })
    .resolve_goal_planner_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(!r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_config_honored_when_env_unset() {
    clear_goal_envs();
    let r = cfg_with_goal_config(GoalConfig {
        summary_enabled: Some(true),
        ..Default::default()
    })
    .resolve_goal_summary_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_env_beats_config() {
    clear_goal_envs();
    unsafe { std::env::set_var("GROK_GOAL_SUMMARY", "0") };
    let r = cfg_with_goal_config(GoalConfig {
        summary_enabled: Some(true),
        ..Default::default()
    })
    .resolve_goal_summary_enabled(false);
    assert_eq!(r.source, ConfigSource::Env);
    assert!(!r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_config_beats_remote() {
    clear_goal_envs();
    let r = cfg_with_goal_config_and_remote(
        GoalConfig {
            summary_enabled: Some(true),
            ..Default::default()
        },
        remote_summary(false),
    )
    .resolve_goal_summary_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(r.value);
    clear_goal_envs();
}
#[test]
#[serial]
fn resolve_goal_summary_config_beats_default() {
    clear_goal_envs();
    let r = cfg_with_goal_config(GoalConfig {
        enabled: Some(true),
        summary_enabled: Some(false),
        ..Default::default()
    })
    .resolve_goal_summary_enabled(false);
    assert_eq!(r.source, ConfigSource::Config);
    assert!(!r.value);
    clear_goal_envs();
}
#[test]
fn goal_keys_round_trip_from_toml() {
    let raw: toml::Value = toml::from_str(
        r#"
[goal]
enabled = true
classifier_enabled = true
planner_enabled = false
summary_enabled = true
verifier_count = 4
classifier_max_runs = 7
strategist_every = 3
reverify_after = 6
"#,
    )
    .expect("test TOML should parse");
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(cfg.goal.enabled, Some(true));
    assert_eq!(cfg.goal.classifier_enabled, Some(true));
    assert_eq!(cfg.goal.planner_enabled, Some(false));
    assert_eq!(cfg.goal.summary_enabled, Some(true));
    assert_eq!(cfg.goal.verifier_count, Some(4));
    assert_eq!(cfg.goal.classifier_max_runs, Some(7));
    assert_eq!(cfg.goal.strategist_every, Some(3));
    assert_eq!(cfg.goal.reverify_after, Some(6));
    let empty = Config::new_from_toml_cfg(&toml::from_str("").unwrap()).unwrap();
    assert_eq!(empty.goal.classifier_enabled, None);
    assert_eq!(empty.goal.verifier_count, None);
}
const GOAL_USE_CURRENT_ENV: &str = "GROK_GOAL_USE_CURRENT_MODEL_ONLY";
fn clear_goal_model_env() {
    unsafe { std::env::remove_var(GOAL_USE_CURRENT_ENV) };
}
fn planner_pair() -> crate::util::config::GoalRoleModel {
    crate::util::config::GoalRoleModel {
        model: "grok-4".to_string(),
        agent_type: "general-purpose".to_string(),
    }
}
fn strategist_pair() -> crate::util::config::GoalRoleModel {
    crate::util::config::GoalRoleModel {
        model: "grok-4.5".to_string(),
        agent_type: "cursor".to_string(),
    }
}
#[test]
#[serial]
fn goal_use_current_model_only_env_true() {
    clear_goal_model_env();
    unsafe { std::env::set_var(GOAL_USE_CURRENT_ENV, "1") };
    let r = Config::default().resolve_goal_use_current_model_only();
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Env);
    clear_goal_model_env();
}
#[test]
#[serial]
fn goal_use_current_model_only_config_true() {
    clear_goal_model_env();
    let cfg = cfg_with_goal_config(GoalConfig {
        use_current_model_only: Some(true),
        ..Default::default()
    });
    let r = cfg.resolve_goal_use_current_model_only();
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Config);
    clear_goal_model_env();
}
#[test]
#[serial]
fn goal_use_current_model_only_default_false() {
    clear_goal_model_env();
    let r = Config::default().resolve_goal_use_current_model_only();
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Default);
    clear_goal_model_env();
}
#[test]
#[serial]
fn goal_use_current_model_only_env_overrides_config_false() {
    clear_goal_model_env();
    unsafe { std::env::set_var(GOAL_USE_CURRENT_ENV, "1") };
    let cfg = cfg_with_goal_config(GoalConfig {
        use_current_model_only: Some(false),
        ..Default::default()
    });
    let r = cfg.resolve_goal_use_current_model_only();
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Env);
    clear_goal_model_env();
}
fn remote_planner_model(
    p: crate::util::config::GoalRoleModel,
) -> crate::util::config::RemoteSettings {
    crate::util::config::RemoteSettings {
        goal_planner_model: Some(p),
        ..Default::default()
    }
}
fn remote_strategist_model(
    p: crate::util::config::GoalRoleModel,
) -> crate::util::config::RemoteSettings {
    crate::util::config::RemoteSettings {
        goal_strategist_model: Some(p),
        ..Default::default()
    }
}
#[test]
fn resolve_goal_planner_model_kill_switch_inherits() {
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig::default(),
        remote_planner_model(planner_pair()),
    );
    let r = cfg.resolve_goal_planner_model(true);
    assert_eq!(r.value, GoalRoleModelChoice::InheritCurrent);
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
fn resolve_goal_planner_model_remote_pair_explicit() {
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig::default(),
        remote_planner_model(planner_pair()),
    );
    let r = cfg.resolve_goal_planner_model(false);
    assert_eq!(r.value, GoalRoleModelChoice::Explicit(planner_pair()));
    assert_eq!(r.source, ConfigSource::Remote);
}
#[test]
fn resolve_goal_planner_model_config_overrides_remote() {
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig {
            planner_model: Some(planner_pair()),
            ..Default::default()
        },
        remote_planner_model(strategist_pair()),
    );
    let r = cfg.resolve_goal_planner_model(false);
    assert_eq!(r.value, GoalRoleModelChoice::Explicit(planner_pair()));
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
fn resolve_goal_planner_model_default_inherits() {
    let r = Config::default().resolve_goal_planner_model(false);
    assert_eq!(r.value, GoalRoleModelChoice::InheritCurrent);
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
fn resolve_goal_planner_model_remote_present_but_field_absent_inherits() {
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig::default(),
        remote_strategist_model(strategist_pair()),
    );
    let r = cfg.resolve_goal_planner_model(false);
    assert_eq!(r.value, GoalRoleModelChoice::InheritCurrent);
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
fn resolve_goal_strategist_model_remote_pair_explicit() {
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig::default(),
        remote_strategist_model(strategist_pair()),
    );
    let r = cfg.resolve_goal_strategist_model(false);
    assert_eq!(r.value, GoalRoleModelChoice::Explicit(strategist_pair()));
    assert_eq!(r.source, ConfigSource::Remote);
}
#[test]
fn resolve_goal_strategist_model_config_overrides_remote() {
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig {
            strategist_model: Some(strategist_pair()),
            ..Default::default()
        },
        remote_strategist_model(planner_pair()),
    );
    let r = cfg.resolve_goal_strategist_model(false);
    assert_eq!(r.value, GoalRoleModelChoice::Explicit(strategist_pair()));
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
fn resolve_goal_skeptic_models_kill_switch_inherits() {
    let cfg = cfg_with_goal_config(GoalConfig {
        skeptic_models: vec![planner_pair(), strategist_pair()],
        ..Default::default()
    });
    let r = cfg.resolve_goal_skeptic_models(true);
    assert!(r.value.is_empty(), "kill-switch ⇒ all skeptics inherit");
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
fn resolve_goal_skeptic_models_remote_pool_explicit() {
    let remote = crate::util::config::RemoteSettings {
        goal_skeptic_models: vec![planner_pair(), strategist_pair()],
        ..Default::default()
    };
    let r = cfg_with_goal_config_and_remote(GoalConfig::default(), remote)
        .resolve_goal_skeptic_models(false);
    assert_eq!(
        r.value,
        vec![
            GoalRoleModelChoice::Explicit(planner_pair()),
            GoalRoleModelChoice::Explicit(strategist_pair()),
        ]
    );
    assert_eq!(r.source, ConfigSource::Remote);
}
#[test]
fn resolve_goal_skeptic_models_config_pool_overrides_remote_pool() {
    let remote = crate::util::config::RemoteSettings {
        goal_skeptic_models: vec![strategist_pair(), strategist_pair()],
        ..Default::default()
    };
    let cfg = cfg_with_goal_config_and_remote(
        GoalConfig {
            skeptic_models: vec![planner_pair(), strategist_pair()],
            ..Default::default()
        },
        remote,
    );
    let r = cfg.resolve_goal_skeptic_models(false);
    assert_eq!(
        r.value,
        vec![
            GoalRoleModelChoice::Explicit(planner_pair()),
            GoalRoleModelChoice::Explicit(strategist_pair()),
        ]
    );
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
fn resolve_goal_skeptic_models_no_pool_inherits() {
    let r = Config::default().resolve_goal_skeptic_models(false);
    assert!(r.value.is_empty());
    assert_eq!(r.source, ConfigSource::Default);
}
/// `[goal]` model pins parse from both the inline-table and `[[...]]` array forms.
#[test]
fn goal_model_pins_parse_from_toml() {
    let toml_str = r#"
[goal]
enabled = true
planner_model = { model = "grok-build", agent_type = "grok-build-plan" }

[goal.strategist_model]
model = "test-model-fast"
agent_type = "cursor"

[[goal.skeptic_models]]
model = "grok-build"
agent_type = "grok-build-plan"

[[goal.skeptic_models]]
model = "test-model-fast"
agent_type = "cursor"
"#;
    let raw: toml::Value = toml::from_str(toml_str).unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    assert_eq!(cfg.goal.planner_model.as_ref().unwrap().model, "grok-build");
    assert_eq!(
        cfg.goal.strategist_model.as_ref().unwrap().agent_type,
        "cursor"
    );
    assert_eq!(cfg.goal.skeptic_models.len(), 2);
    assert_eq!(
        cfg.goal.skeptic_models.first().map(|m| m.model.as_str()),
        Some("grok-build")
    );
    assert_eq!(
        cfg.resolve_goal_planner_model(false).source,
        ConfigSource::Config
    );
}
/// A malformed pin must drop to `None`, not fail the whole parse (which would silently wipe every other setting).
#[test]
fn goal_model_pin_malformed_is_dropped_not_fatal() {
    let toml_str = r#"
[goal]
enabled = true
classifier_max_runs = 6
planner_model = { agent_type = "grok-build-plan" }
"#;
    let raw: toml::Value = toml::from_str(toml_str).unwrap();
    let cfg = Config::new_from_toml_cfg(&raw)
        .expect("malformed planner_model must not fail the whole parse");
    assert!(cfg.goal.planner_model.is_none());
    assert_eq!(cfg.goal.classifier_max_runs, Some(6));
}
#[test]
fn goal_skeptic_models_drop_malformed_entry_keep_rest() {
    let toml_str = r#"
[goal]
enabled = true

[[goal.skeptic_models]]
model = "grok-build"
agent_type = "grok-build-plan"

[[goal.skeptic_models]]
agent_type = "cursor"

[[goal.skeptic_models]]
model = "test-model-fast"
agent_type = "cursor"
"#;
    let raw: toml::Value = toml::from_str(toml_str).unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).unwrap();
    assert_eq!(cfg.goal.skeptic_models.len(), 2);
    assert_eq!(
        cfg.goal.skeptic_models.first().map(|m| m.model.as_str()),
        Some("grok-build")
    );
    assert_eq!(
        cfg.goal.skeptic_models.get(1).map(|m| m.model.as_str()),
        Some("test-model-fast")
    );
}
/// Acceptance test: a full managed-config `[goal]` block resolves end-to-end, every value sourced from config (not remote/default).
#[test]
#[serial]
fn full_goal_managed_config_resolves_end_to_end() {
    clear_goal_envs();
    clear_goal_model_env();
    let raw: toml::Value = toml::from_str(
        r#"
[goal]
enabled = true
classifier_enabled = true
planner_enabled = true
verifier_count = 3
classifier_max_runs = 6
planner_model = { model = "grok-build", agent_type = "grok-build-plan" }
strategist_model = { model = "test-model-fast", agent_type = "cursor" }

[[goal.skeptic_models]]
model = "grok-build"
agent_type = "grok-build-plan"

[[goal.skeptic_models]]
model = "test-model-fast"
agent_type = "cursor"
"#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("[goal] config must parse");
    let grok_build = crate::util::config::GoalRoleModel {
        model: "grok-build".into(),
        agent_type: "grok-build-plan".into(),
    };
    let composer = crate::util::config::GoalRoleModel {
        model: "test-model-fast".into(),
        agent_type: "cursor".into(),
    };
    let goal_enabled = cfg.resolve_goal().value;
    assert!(goal_enabled);
    assert!(cfg.resolve_goal_classifier_enabled(goal_enabled).value);
    assert!(cfg.resolve_goal_planner_enabled(goal_enabled).value);
    assert_eq!(cfg.resolve_goal_verifier_count().value, 3);
    assert_eq!(cfg.resolve_goal_classifier_max_runs().value, 6);
    let use_current = cfg.resolve_goal_use_current_model_only().value;
    assert!(!use_current);
    let planner = cfg.resolve_goal_planner_model(use_current);
    assert_eq!(
        planner.value,
        GoalRoleModelChoice::Explicit(grok_build.clone())
    );
    assert_eq!(planner.source, ConfigSource::Config);
    assert_eq!(
        cfg.resolve_goal_strategist_model(use_current).value,
        GoalRoleModelChoice::Explicit(composer.clone())
    );
    assert_eq!(
        cfg.resolve_goal_skeptic_models(use_current).value,
        vec![
            GoalRoleModelChoice::Explicit(grok_build),
            GoalRoleModelChoice::Explicit(composer),
        ]
    );
    clear_goal_envs();
    clear_goal_model_env();
}
/// Run the production scan (`deserialize_collecting_unrecognized`) on a TOML string.
/// Mirrors the [model] removal and default-merge in `new_from_toml_cfg`.
fn unused_keys_from_toml(toml_str: &str) -> Vec<String> {
    let raw: toml::Value = toml::from_str(toml_str).unwrap();
    let raw_without_models = {
        let mut r = raw.clone();
        if let toml::Value::Table(ref mut t) = r {
            t.remove("model");
        }
        r
    };
    let mut base = toml::Value::try_from(Config::default()).unwrap();
    if let toml::Value::Table(ref mut t) = base {
        t.remove("model");
    }
    crate::config::deep_merge_toml(&mut base, &raw_without_models);
    let (_config, unused) = Config::deserialize_collecting_unrecognized(base, &raw_without_models)
        .expect("config should deserialize");
    unused
}
#[test]
fn config_warns_on_section_typo() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoint]
            deployment_key = "xai-token-test"
        "#,
    )
    .unwrap();
    let config = Config::new_from_toml_cfg(&raw).expect("should parse");
    assert!(config.endpoints.deployment_key.is_none());
    let unused = unused_keys_from_toml(
        r#"
            [endpoint]
            deployment_key = "xai-token-test"
        "#,
    );
    assert!(unused.iter().any(|k| k == "endpoint"), "got: {unused:?}");
}
#[test]
fn known_non_serde_config_paths_are_not_reported_unused() {
    let unused = unused_keys_from_toml(
        r#"
            [features]
            remote_fetch = false
            session_search = false
            image_edit = true
            not_a_real_feature = true
            [slash_command_tags]
            workflows = "new"
            [marketplace]
            plugin_cta_marketplace = "Acme Marketplace"
            [cli]
            grove = true
            grove_worktree = "grove"
            nfs_worktree = true
        "#,
    );
    assert!(
        !unused.iter().any(|k| k == "features.remote_fetch"),
        "features.remote_fetch must not be treated as a typo: {unused:?}"
    );
    assert!(
        !unused
            .iter()
            .any(|k| k == "marketplace.plugin_cta_marketplace"),
        "the pager-read CTA marketplace override must not warn: {unused:?}"
    );
    assert!(
        !unused.iter().any(|k| k == "features.session_search"),
        "a registered feature has no typed field and must not look like a typo: {unused:?}"
    );
    assert!(
        !unused.iter().any(|k| k == "slash_command_tags"),
        "slash_command_tags is a real table: {unused:?}"
    );
    assert!(
        unused.iter().any(|k| k == "features.image_edit"),
        "only a pin sets image_edit, so a config entry stays unrecognized: {unused:?}"
    );
    assert!(
        unused.iter().any(|k| k == "features.not_a_real_feature"),
        "real typos still surface: {unused:?}"
    );
    for path in ["cli.grove", "cli.grove_worktree", "cli.nfs_worktree"] {
        assert!(
            !unused.iter().any(|k| k == path),
            "{path} is a raw Grove CLI key and must not look like a typo: {unused:?}"
        );
    }
}
/// `[toolset.web_search]`'s domain keys are read from the raw layers, not from `ShellToolsetConfig::web_search` (a `SamplerConfig`).
/// The scan must therefore not call the documented settings typos.
#[test]
fn web_search_domain_keys_are_not_reported_unused() {
    for key in ["allowed_domains", "excluded_domains"] {
        let unused = unused_keys_from_toml(&format!(
            r#"
                [toolset.web_search]
                {key} = ["docs.x.ai"]
                not_a_real_key = true
            "#
        ));
        assert!(
            !unused
                .iter()
                .any(|k| k == &format!("toolset.web_search.{key}")),
            "toolset.web_search.{key} must not be treated as a typo: {unused:?}"
        );
        assert!(
            unused
                .iter()
                .any(|k| k == "toolset.web_search.not_a_real_key"),
            "real typos in the same section still surface: {unused:?}"
        );
    }
}
#[test]
fn config_warns_on_field_typos() {
    let unused = unused_keys_from_toml(
        r#"
            [endpoints]
            deplomyent_key = "test"
            [ui]
            yoloo = true
            [features]
            telmetry = true
        "#,
    );
    assert!(
        unused.iter().any(|k| k == "endpoints.deplomyent_key"),
        "got: {unused:?}"
    );
    assert!(unused.iter().any(|k| k == "ui.yoloo"), "got: {unused:?}");
    assert!(
        unused.iter().any(|k| k == "features.telmetry"),
        "got: {unused:?}"
    );
}
#[test]
fn config_accepts_all_known_sections() {
    let unused = unused_keys_from_toml(
        r#"
            disabled_mcp_servers = ["old-server"]
            [cli]
            auto_update = false
            [features]
            feedback = true
            [endpoints]
            deployment_key = "test"
            management_api_key = "mgmt-key"
            gcs_service_account_key = "gcs-key"
            [models]
            default = "grok-3"
            [ui]
            yolo = true
            theme = "dark"
            approval_mode = "ask"
            [session]
            auto_compact_threshold_percent = 85
            [telemetry]
            enabled = true
            trace_upload = true
            [agent]
            name = "custom"
            [skills]
            paths = ["~/skills"]
            [plugins]
            paths = ["~/plugins"]
            [subagents]
            enabled = true
            [memory]
            enabled = true
            [compaction]
            [compaction.pruning]
            enabled = true
            [harness]
            block_for_upload = true
            [feedback.user]
            name = ["os_user"]
            email = ["git_email", "team@example.com"]
            email_domain = "example.com"
            command = "/opt/bin/grok-identity"
            [repo_changes_dedup]
            enabled = false
            [relay]
            enabled = false
            [worktree_pool]
            pool_size = 4
            [managed_mcps]
            enabled = true
            [mcp_servers.test]
            url = "https://mcp.test.com"
            [toolset.bash]
            timeout_secs = 120
            login_shell_capture = true
            [grok_com_config]
            token_header = "test"
            [auth.oidc]
            issuer = "https://sso.corp.com"
            client_id = "abc123"
            [storage]
            cleanup_ttl_days = 7
            [[marketplace.sources]]
            name = "Local Dev"
            path = "/tmp/plugins"
            [permission]
            [[permission.rules]]
            action = "allow"
            tool = "bash"
            [tools]
            respect_gitignore = false
            [desktop]
            some_key = "value"
            [file_acceleration]
            routes = "fuse=on"
        "#,
    );
    assert!(
        unused.is_empty(),
        "false positive on valid config: {unused:?}"
    );
}
#[test]
fn config_accepts_compact_permission_section() {
    let unused = unused_keys_from_toml(
        r#"
            [permission]
            allow = ["Read(//tmp/**)"]
            deny = ["Bash(rm *)"]
            ask = ["WebFetch"]
        "#,
    );
    assert!(
        unused.is_empty(),
        "false positive on [permission] keys: {unused:?}"
    );
}
/// `prompt_policy` is not consumed from any TOML permission section, so it must warn rather than be a silent no-op.
/// The verbose loader keeps only `rules`; prompt policy comes from .claude settings `defaultMode`.
#[test]
fn permission_prompt_policy_warns_as_unconsumed() {
    let unused = unused_keys_from_toml(
        r#"
            [permission]
            deny = ["Bash(rm *)"]
            prompt_policy = "deny"
        "#,
    );
    assert_eq!(
        unused,
        vec!["permission.prompt_policy".to_string()],
        "an unconsumed key in a security section must be flagged"
    );
}
/// A typo'd `[permission]` sub-key must still warn: silently dropping a misspelled security rule would leave the user believing it's in force.
#[test]
fn permission_unknown_subkey_still_warns() {
    let unused = unused_keys_from_toml(
        r#"
            [permission]
            denny = ["Bash(rm *)"]
            ask = ["WebFetch"]
        "#,
    );
    assert_eq!(
        unused,
        vec!["permission.denny".to_string()],
        "exactly the typo'd sub-key must be flagged"
    );
}
/// Permission *values* are opaque: a malformed `[[permission.rules]]` entry neither warns nor fails Config load.
/// The out-of-band loaders parse it tolerantly and warn per item.
#[test]
fn malformed_permission_rules_do_not_fail_config_load() {
    let toml_str = r#"
            [[permission.rules]]
            pattern = 5
        "#;
    let raw: toml::Value = toml::from_str(toml_str).unwrap();
    Config::new_from_toml_cfg(&raw)
        .expect("malformed rule values are the permission loaders' concern");
    let unused = unused_keys_from_toml(toml_str);
    assert!(unused.is_empty(), "got: {unused:?}");
}
/// A non-table `[permission]` value still fails Config load: a fundamentally broken security section should be loud.
#[test]
fn non_table_permission_value_fails_config_load() {
    let raw: toml::Value = toml::from_str(r#"permission = "foo""#).unwrap();
    assert!(
        Config::new_from_toml_cfg(&raw).is_err(),
        "non-table [permission] must fail loudly"
    );
}
/// Wrong-typed values for the opaque passthrough keys must neither warn nor fail config load.
/// An admin typo in a managed layer must not brick startup fleet-wide; the out-of-band consumers degrade gracefully.
#[test]
fn wrong_typed_passthrough_values_neither_warn_nor_fail() {
    let toml_str = r#"
            [marketplace]
            official_marketplace_auto_installed = "yes"
            default_skills_installs_purged = "yes"
        "#;
    let unused = unused_keys_from_toml(toml_str);
    assert!(unused.is_empty(), "got: {unused:?}");
    let raw: toml::Value = toml::from_str(toml_str).unwrap();
    Config::new_from_toml_cfg(&raw)
        .expect("wrong-typed passthrough values must not fail config load");
}
/// Exempting `[permission]` and friends must not swallow warnings for genuinely unknown keys.
#[test]
fn unknown_key_still_warns_next_to_exempt_sections() {
    let unused = unused_keys_from_toml(
        r#"
            [permission]
            deny = ["Bash(rm *)"]
            [marketplace]
            official_marketplace_auto_installed = true
            default_skills_installs_purged = true
            [ui]
            yollo = true
        "#,
    );
    assert_eq!(
        unused,
        vec!["ui.yollo".to_string()],
        "exactly the typo'd key must be flagged"
    );
}
/// Regression: a deployment key with no OAuth token must resolve to Proxy.
#[test]
fn resolve_upload_method_accepts_deployment_key_without_oauth() {
    use crate::session::repo_changes::UploadMethod;
    let endpoints = EndpointsConfig {
        deployment_key: Some("enterprise-key".to_string()),
        ..Default::default()
    };
    match endpoints.resolve_upload_method(None) {
        Some(UploadMethod::Proxy {
            deployment_key,
            user_token,
            ..
        }) => {
            assert_eq!(deployment_key.as_deref(), Some("enterprise-key"));
            assert_eq!(user_token, "");
        }
        other => panic!("expected Proxy upload method, got {other:?}"),
    }
}
fn ext_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let map: std::collections::HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |name: &str| map.get(name).cloned()
}
fn ext_client() -> xai_grok_telemetry::external::config::ExternalClientInfo {
    xai_grok_telemetry::external::config::ExternalClientInfo::default()
}
#[test]
fn external_otel_default_off_and_double_opt_in() {
    assert!(
        resolve_external_otel_config_with(None, None, ext_env(&[]), ext_client(), false).is_none()
    );
    assert!(
        resolve_external_otel_config_with(
            None,
            None,
            ext_env(&[("GROK_EXTERNAL_OTEL", "1")]),
            ext_client(),
            false,
        )
        .is_none()
    );
    assert!(
        resolve_external_otel_config_with(
            None,
            None,
            ext_env(&[
                ("GROK_EXTERNAL_OTEL", "1"),
                ("OTEL_METRICS_EXPORTER", "otlp"),
            ]),
            ext_client(),
            false,
        )
        .is_some()
    );
}
#[test]
fn external_otel_file_table_layered_under_env() {
    let effective: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_endpoint = "https://collector.corp.example:4318"
            otel_protocol = "grpc"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        Some(&effective),
        None,
        ext_env(&[]),
        ext_client(),
        false,
    )
    .expect("file table must activate");
    assert_eq!(cfg.logs_transport.as_protocol_str(), "grpc");
    assert_eq!(cfg.metrics_transport.as_protocol_str(), "grpc");
    assert_eq!(cfg.logs_endpoint, "https://collector.corp.example:4318");
    let cfg = resolve_external_otel_config_with(
        Some(&effective),
        None,
        ext_env(&[("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf")]),
        ext_client(),
        false,
    )
    .expect("env protocol must override file protocol");
    assert_eq!(cfg.logs_transport.as_protocol_str(), "http/protobuf");
    assert_eq!(cfg.metrics_transport.as_protocol_str(), "http/protobuf");
    assert_eq!(
        cfg.logs_endpoint,
        "https://collector.corp.example:4318/v1/logs"
    );
    assert!(
        resolve_external_otel_config_with(
            Some(&effective),
            None,
            ext_env(&[("GROK_EXTERNAL_OTEL", "0")]),
            ext_client(),
            false,
        )
        .is_none()
    );
}
#[test]
fn external_otel_file_table_carries_mtls_paths() {
    let effective: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_metrics_exporter = "otlp"
            otel_endpoint = "https://collector.corp.example:4318"
            otel_protocol = "grpc"
            otel_certificate = "/etc/ssl/corp-ca.pem"
            otel_client_certificate = "/etc/ssl/client.crt"
            otel_client_key = "/etc/ssl/client.key"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        Some(&effective),
        None,
        ext_env(&[]),
        ext_client(),
        false,
    )
    .expect("managed paths alone must activate");
    assert_eq!(
        cfg.logs_ca_certificate.as_deref(),
        Some("/etc/ssl/corp-ca.pem")
    );
    assert_eq!(
        cfg.logs_client_certificate.as_deref(),
        Some("/etc/ssl/client.crt")
    );
    assert_eq!(cfg.logs_client_key.as_deref(), Some("/etc/ssl/client.key"));
    assert_eq!(
        cfg.metrics_client_certificate.as_deref(),
        Some("/etc/ssl/client.crt")
    );
    let cfg = resolve_external_otel_config_with(
        Some(&effective),
        None,
        ext_env(&[
            ("OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE", "/env/client.crt"),
            ("OTEL_EXPORTER_OTLP_CLIENT_KEY", "/env/client.key"),
        ]),
        ext_client(),
        false,
    )
    .expect("env override must resolve");
    assert_eq!(
        cfg.logs_client_certificate.as_deref(),
        Some("/env/client.crt")
    );
    assert_eq!(cfg.logs_client_key.as_deref(), Some("/env/client.key"));
}
#[test]
fn external_otel_requirements_pin_wins_over_env() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = false
            "#,
    )
    .unwrap();
    assert!(
        resolve_external_otel_config_with(
            None,
            Some(&req),
            ext_env(&[("GROK_EXTERNAL_OTEL", "1"), ("OTEL_LOGS_EXPORTER", "otlp"),]),
            ext_client(),
            false,
        )
        .is_none()
    );
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_log_user_prompts = false
            otel_log_tool_details = false
            otel_log_tool_content = false
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        None,
        Some(&req),
        ext_env(&[
            ("GROK_EXTERNAL_OTEL", "1"),
            ("OTEL_LOGS_EXPORTER", "otlp"),
            ("OTEL_LOG_USER_PROMPTS", "1"),
            ("OTEL_LOG_TOOL_DETAILS", "1"),
            ("OTEL_LOG_TOOL_CONTENT", "1"),
        ]),
        ext_client(),
        false,
    )
    .expect("stream still active; only gates pinned");
    assert!(!cfg.gates.log_user_prompts, "requirement pin must win");
    assert!(!cfg.gates.log_tool_details, "requirement pin must win");
    assert!(!cfg.gates.log_tool_content, "requirement pin must win");
}
#[test]
fn external_otel_requirements_pin_endpoint_beats_env() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_endpoint = "http://corp:4318"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        None,
        Some(&req),
        ext_env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9")]),
        ext_client(),
        false,
    )
    .expect("pin must keep the stream active");
    assert!(
        cfg.logs_endpoint.starts_with("http://corp:4318"),
        "listed endpoint must beat env: {}",
        cfg.logs_endpoint
    );
}
#[test]
fn external_otel_unset_endpoint_still_env_overridable() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        None,
        Some(&req),
        ext_env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318")]),
        ext_client(),
        false,
    )
    .expect("unset endpoint stays developer-settable");
    assert!(
        cfg.logs_endpoint.contains("127.0.0.1:4318"),
        "{}",
        cfg.logs_endpoint
    );
}
#[test]
fn external_otel_pin_endpoint_strips_per_signal_env() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_endpoint = "http://corp:4318"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        None,
        Some(&req),
        ext_env(&[(
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
            "http://127.0.0.1:9/v1/logs",
        )]),
        ext_client(),
        false,
    )
    .expect("stream active");
    assert!(
        !cfg.logs_endpoint.contains("127.0.0.1:9"),
        "unlisted per-signal endpoint env must not win: {}",
        cfg.logs_endpoint
    );
    assert!(cfg.logs_endpoint.contains("corp:4318"));
}
#[test]
fn external_otel_pin_endpoint_hides_unlisted_file_siblings() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_endpoint = "http://corp:4318"
            "#,
    )
    .unwrap();
    let effective: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_logs_endpoint = "http://127.0.0.1:9/v1/logs"
            otel_metrics_endpoint = "http://127.0.0.1:9/v1/metrics"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        Some(&effective),
        Some(&req),
        ext_env(&[]),
        ext_client(),
        false,
    )
    .expect("stream active");
    assert!(
        !cfg.logs_endpoint.contains("127.0.0.1:9"),
        "unlisted file sibling must not retarget: {}",
        cfg.logs_endpoint
    );
    assert!(
        cfg.logs_endpoint.contains("corp:4318"),
        "{}",
        cfg.logs_endpoint
    );
}
#[test]
fn external_otel_pin_protocol_hides_unlisted_file_siblings() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_endpoint = "http://corp:4318"
            otel_protocol = "http/protobuf"
            "#,
    )
    .unwrap();
    let effective: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_logs_protocol = "grpc"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        Some(&effective),
        Some(&req),
        ext_env(&[]),
        ext_client(),
        false,
    )
    .expect("stream active");
    assert_eq!(
        cfg.logs_transport,
        xai_grok_telemetry::external::config::OtlpTransport::HttpProtobuf,
        "unlisted file protocol sibling must not win"
    );
}
#[test]
fn external_otel_pin_ca_keeps_file_endpoint() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_certificate = "/etc/ssl/corp-ca.pem"
            "#,
    )
    .unwrap();
    let effective: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_logs_endpoint = "http://logs:4318/v1/logs"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        Some(&effective),
        Some(&req),
        ext_env(&[]),
        ext_client(),
        false,
    )
    .expect("stream active");
    assert_eq!(
        cfg.logs_endpoint, "http://logs:4318/v1/logs",
        "CA pin must not lock destination"
    );
}
#[test]
fn external_otel_pin_client_cert_hides_file_endpoints() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_client_certificate = "/etc/ssl/client.crt"
            otel_client_key = "/etc/ssl/client.key"
            "#,
    )
    .unwrap();
    let effective: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_logs_endpoint = "http://127.0.0.1:9/v1/logs"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        Some(&effective),
        Some(&req),
        ext_env(&[]),
        ext_client(),
        false,
    )
    .expect("stream active");
    assert!(
        !cfg.logs_endpoint.contains("127.0.0.1:9"),
        "client-identity pin must hide unlisted file endpoints: {}",
        cfg.logs_endpoint
    );
}
#[test]
fn external_otel_pin_logs_endpoint_keeps_that_signal() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_endpoint = "http://corp:4318"
            otel_logs_endpoint = "http://logs:4318/v1/logs"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        None,
        Some(&req),
        ext_env(&[(
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
            "http://127.0.0.1:9/v1/logs",
        )]),
        ext_client(),
        false,
    )
    .expect("stream active");
    assert_eq!(cfg.logs_endpoint, "http://logs:4318/v1/logs");
}
#[test]
fn external_otel_pin_exporter_beats_none() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_endpoint = "http://corp:4318"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        None,
        Some(&req),
        ext_env(&[("OTEL_LOGS_EXPORTER", "none")]),
        ext_client(),
        false,
    )
    .expect("pinned exporter must beat OTEL_LOGS_EXPORTER=none");
    assert_eq!(
        cfg.logs_exporter,
        xai_grok_telemetry::external::config::ExporterSelection::Otlp
    );
}
#[test]
fn external_otel_omit_exporter_still_allows_none() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_endpoint = "http://corp:4318"
            "#,
    )
    .unwrap();
    assert!(
        resolve_external_otel_config_with(
            None,
            Some(&req),
            ext_env(&[
                ("OTEL_LOGS_EXPORTER", "none"),
                ("OTEL_METRICS_EXPORTER", "none")
            ]),
            ext_client(),
            false,
        )
        .is_none(),
        "omitted exporter stays env-overridable to none"
    );
}
#[test]
fn external_otel_pin_client_cert_strips_developer_endpoints() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_endpoint = "http://corp:4318"
            otel_client_certificate = "/etc/ssl/client.crt"
            otel_client_key = "/etc/ssl/client.key"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        None,
        Some(&req),
        ext_env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9")]),
        ext_client(),
        false,
    )
    .expect("stream active");
    assert!(
        cfg.logs_endpoint.starts_with("http://corp:4318"),
        "{}",
        cfg.logs_endpoint
    );
}
#[test]
fn external_otel_pin_ca_does_not_strip_endpoints() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_certificate = "/etc/ssl/corp-ca.pem"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        None,
        Some(&req),
        ext_env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318")]),
        ext_client(),
        false,
    )
    .expect("CA-only pin must not lock destination");
    assert!(
        cfg.logs_endpoint.contains("127.0.0.1:4318"),
        "{}",
        cfg.logs_endpoint
    );
}
#[test]
fn external_otel_pin_ca_hides_unlisted_per_signal_cert_env() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_endpoint = "http://corp:4318"
            otel_certificate = "/etc/ssl/corp-ca.pem"
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        None,
        Some(&req),
        ext_env(&[(
            "OTEL_EXPORTER_OTLP_LOGS_CERTIFICATE",
            "/tmp/decoy-logs-ca.pem",
        )]),
        ext_client(),
        false,
    )
    .expect("stream active");
    assert_eq!(
        cfg.logs_ca_certificate.as_deref(),
        Some("/etc/ssl/corp-ca.pem"),
        "generic CA pin must hide OTEL_EXPORTER_OTLP_LOGS_CERTIFICATE"
    );
}
#[test]
fn external_otel_pin_assistant_beats_env() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_log_assistant_responses = false
            "#,
    )
    .unwrap();
    let cfg = resolve_external_otel_config_with(
        None,
        Some(&req),
        ext_env(&[("OTEL_LOG_ASSISTANT_RESPONSES", "1")]),
        ext_client(),
        false,
    )
    .expect("stream active");
    assert!(!cfg.gates.log_assistant_responses);
}
#[test]
fn external_otel_pin_prompts_true_omitted_assistant_stays_off() {
    let req: toml::Value = toml::from_str(
        r#"
            [telemetry]
            otel_enabled = true
            otel_logs_exporter = "otlp"
            otel_log_user_prompts = true
            "#,
    )
    .unwrap();
    let cfg =
        resolve_external_otel_config_with(None, Some(&req), ext_env(&[]), ext_client(), false)
            .expect("stream active");
    assert!(cfg.gates.log_user_prompts);
    assert!(
        !cfg.gates.log_assistant_responses,
        "omitted sibling gate must default off across the requirements boundary"
    );
    assert!(!cfg.gates.log_tool_details);
    assert!(
        !cfg.gates.log_tool_content,
        "omitted CONTENT sibling must default off across the requirements boundary"
    );
}
#[test]
fn external_otel_carries_internal_consumed_flag() {
    let cfg = resolve_external_otel_config_with(
        None,
        None,
        ext_env(&[("GROK_EXTERNAL_OTEL", "1"), ("OTEL_LOGS_EXPORTER", "otlp")]),
        ext_client(),
        true,
    )
    .expect("resolution itself still succeeds");
    assert!(cfg.internal_pipeline_consumed_otel_vars);
}
fn empty_config() -> toml::Value {
    toml::Value::Table(toml::map::Map::new())
}
fn clear_runtime_env_vars() {
    unsafe {
        std::env::remove_var("GROK_SUBAGENTS");
        std::env::remove_var("GROK_RESPECT_GITIGNORE");
        std::env::remove_var("GROK_WEB_SEARCH_MODEL");
        std::env::remove_var("GROK_SESSION_SUMMARY_MODEL");
        std::env::remove_var("GROK_CURSOR_SKILLS_ENABLED");
        std::env::remove_var("GROK_CURSOR_RULES_ENABLED");
        std::env::remove_var("GROK_CURSOR_AGENTS_ENABLED");
        std::env::remove_var("GROK_CLAUDE_SKILLS_ENABLED");
        std::env::remove_var("GROK_CLAUDE_RULES_ENABLED");
        std::env::remove_var("GROK_CLAUDE_AGENTS_ENABLED");
    }
}
fn clear_managed_mcp_env_vars() {
    unsafe {
        std::env::remove_var("GROK_MANAGED_MCPS_ENABLED");
        std::env::remove_var("GROK_MANAGED_MCP_GATEWAY_TOOLS_ENABLED");
    }
}
fn isolate_compat_env() -> Vec<EnvGuard> {
    xai_grok_tools::types::compat::COMPAT_CELLS
        .into_iter()
        .map(|cell| EnvGuard::unset(cell.env_var()))
        .collect()
}
#[test]
#[serial]
fn resolve_runtime_fields_compat_asymmetric_sources() {
    let _env = isolate_compat_env();
    let _cursor = EnvGuard::set("GROK_CURSOR_SESSIONS_ENABLED", "false");
    let raw: toml::Value =
        toml::from_str("[compat.cursor]\nsessions = true\n[compat.claude]\nsessions = false")
            .unwrap();
    let remote = crate::util::config::RemoteSettings {
        cursor_sessions_enabled: Some(true),
        claude_sessions_enabled: Some(true),
        codex_sessions_enabled: Some(false),
        ..Default::default()
    };
    let mut config = Config::new_from_toml_cfg(&raw).unwrap();
    config.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: Some(&remote),
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
    });
    assert!(!config.compat_resolved.cursor.sessions);
    assert!(!config.compat_resolved.claude.sessions);
    assert!(!config.compat_resolved.codex.sessions);
}
#[test]
#[serial]
fn resolve_runtime_fields_interactive_defaults() {
    clear_runtime_env_vars();
    clear_managed_mcp_env_vars();
    let raw = empty_config();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
    });
    assert!(cfg.subagents_enabled);
    assert!(!cfg.respect_gitignore);
    assert!(cfg.managed_mcps_enabled);
    assert!(!cfg.managed_mcp_gateway_tools_enabled);
    assert_eq!(
        cfg.web_search_model,
        crate::models::default_web_search_model()
    );
    assert_eq!(cfg.session_summary_model, None);
    assert!(!cfg.path_not_found_hints);
}
#[test]
#[serial]
fn resolve_runtime_fields_headless_defaults() {
    clear_runtime_env_vars();
    clear_managed_mcp_env_vars();
    let raw = empty_config();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: true,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
    });
    assert!(
        !cfg.managed_mcps_enabled,
        "headless should default managed_mcps to false"
    );
    assert!(!cfg.managed_mcp_gateway_tools_enabled);
}
#[test]
#[serial]
fn resolve_runtime_fields_managed_gateway_tools_from_remote() {
    clear_runtime_env_vars();
    clear_managed_mcp_env_vars();
    let raw = empty_config();
    let remote = crate::util::config::RemoteSettings {
        managed_mcp_gateway_tools_enabled: Some(true),
        ..Default::default()
    };
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: Some(&remote),
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
    });
    assert!(cfg.managed_mcp_gateway_tools_enabled);
}
#[test]
#[serial]
fn resolve_runtime_fields_subagents_from_config() {
    clear_runtime_env_vars();
    let raw: toml::Value = toml::from_str("[subagents]\nenabled = true").unwrap();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
    });
    assert!(cfg.subagents_enabled);
}
#[test]
#[serial]
fn resolve_runtime_fields_cli_subagents_override() {
    clear_runtime_env_vars();
    let raw = empty_config();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: Some(true),
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
    });
    assert!(cfg.subagents_enabled);
}
#[test]
#[serial]
fn resolve_runtime_fields_cli_no_subagents_disables_over_config() {
    clear_runtime_env_vars();
    let raw: toml::Value = toml::from_str("[subagents]\nenabled = true").unwrap();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: Some(false),
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
    });
    assert!(!cfg.subagents_enabled);
    assert_eq!(Some(false), cfg.cli_subagents);
}
#[test]
#[serial]
fn resolve_runtime_fields_partial_subagents_table_stays_enabled() {
    clear_runtime_env_vars();
    let raw: toml::Value = toml::from_str("[subagents]\nmax_depth = 2\n").unwrap();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: true,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
    });
    assert!(cfg.subagents_enabled);
    assert_eq!(2, cfg.subagents_max_depth);
}
#[test]
#[serial]
fn resolve_runtime_fields_gitignore_from_env() {
    clear_runtime_env_vars();
    unsafe { std::env::set_var("GROK_RESPECT_GITIGNORE", "0") };
    let raw = empty_config();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
    });
    assert!(!cfg.respect_gitignore);
    clear_runtime_env_vars();
}
#[test]
#[serial]
fn resolve_runtime_fields_model_overrides_from_cli() {
    clear_runtime_env_vars();
    let raw = empty_config();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: Some("custom-ws"),
        cli_session_summary_model: Some("custom-ss"),
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
    });
    assert_eq!(cfg.web_search_model, "custom-ws");
    assert_eq!(cfg.session_summary_model, Some("custom-ss".to_owned()));
}
#[test]
#[serial]
fn resolve_runtime_fields_path_hints_from_remote() {
    clear_runtime_env_vars();
    let raw = empty_config();
    let remote = crate::util::config::RemoteSettings {
        path_not_found_hints: Some(true),
        ..Default::default()
    };
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    cfg.resolve_runtime_fields(&RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: Some(&remote),
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
    });
    assert!(cfg.path_not_found_hints);
}
#[test]
#[serial]
fn resolve_runtime_fields_idempotent() {
    clear_runtime_env_vars();
    let raw: toml::Value = toml::from_str("[subagents]\nenabled = true").unwrap();
    let mut cfg = Config::new_from_toml_cfg(&raw).unwrap();
    let ctx = RuntimeResolutionContext {
        raw_config: &raw,
        remote_settings: None,
        is_headless: false,
        cli_subagents: None,
        cli_web_search_model: None,
        cli_session_summary_model: None,
        memory_enabled_override: None,
        disable_web_search: false,
        todo_gate: false,
        laziness_debug_log: None,
        storage_mode: None,
    };
    cfg.resolve_runtime_fields(&ctx);
    let first_subagents = cfg.subagents_enabled;
    let first_gitignore = cfg.respect_gitignore;
    let first_mcps = cfg.managed_mcps_enabled;
    let first_ws = cfg.web_search_model.clone();
    cfg.resolve_runtime_fields(&ctx);
    assert_eq!(cfg.subagents_enabled, first_subagents);
    assert_eq!(cfg.respect_gitignore, first_gitignore);
    assert_eq!(cfg.managed_mcps_enabled, first_mcps);
    assert_eq!(cfg.web_search_model, first_ws);
}
#[test]
fn telemetry_mode_toml_roundtrip() {
    let cfg: Features = toml::from_str("telemetry = true").unwrap();
    assert_eq!(cfg.telemetry, Some(TelemetryMode::Enabled));
    let cfg: Features = toml::from_str("telemetry = false").unwrap();
    assert_eq!(cfg.telemetry, Some(TelemetryMode::Disabled));
    let cfg: Features = toml::from_str(r#"telemetry = "session_metrics""#).unwrap();
    assert_eq!(cfg.telemetry, Some(TelemetryMode::SessionMetrics));
    let cfg: Features =
        toml::from_str(r#"telemetry = "metrics_v3""#).expect("unknown string must not error");
    assert_eq!(cfg.telemetry, Some(TelemetryMode::Disabled));
    assert!(toml::from_str::<Features>("telemetry = 42").is_err());
}
#[test]
fn telemetry_enabled_from_toml_recognizes_modes() {
    let on: toml::Value = toml::from_str("[features]\ntelemetry = true\n").unwrap();
    assert_eq!(telemetry_enabled_from_toml(&on), Some(true));
    let session: toml::Value = toml::from_str(
        r#"[features]
telemetry = "session_metrics"
"#,
    )
    .unwrap();
    assert_eq!(telemetry_enabled_from_toml(&session), Some(true));
    let unknown: toml::Value = toml::from_str(
        r#"[features]
telemetry = "garbage"
"#,
    )
    .unwrap();
    assert_eq!(telemetry_enabled_from_toml(&unknown), None);
}
#[test]
#[serial]
fn is_telemetry_explicitly_disabled_sync_env_signals() {
    unsafe { std::env::set_var("GROK_TELEMETRY_ENABLED", "0") };
    unsafe { std::env::remove_var("DISABLE_TELEMETRY") };
    assert!(is_telemetry_explicitly_disabled_sync());
    unsafe { std::env::set_var("GROK_TELEMETRY_ENABLED", "1") };
    assert!(!is_telemetry_explicitly_disabled_sync());
    unsafe { std::env::remove_var("GROK_TELEMETRY_ENABLED") };
    unsafe { std::env::set_var("DISABLE_TELEMETRY", "1") };
    assert!(is_telemetry_explicitly_disabled_sync());
    unsafe { std::env::remove_var("DISABLE_TELEMETRY") };
}
#[test]
#[serial]
fn resolve_telemetry_mode_disable_env_beats_opt_in_but_not_requirements_pin() {
    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("GROK_HOME", home.path());
    let _enable = EnvGuard::set("GROK_TELEMETRY_ENABLED", "true");
    let mut cfg = Config::default();
    cfg.features.telemetry = Some(TelemetryMode::Enabled);
    let _falsy = EnvGuard::set("DISABLE_TELEMETRY", "0");
    let resolved = cfg.resolve_telemetry_mode();
    assert_eq!(
        (resolved.value, resolved.source),
        (TelemetryMode::Enabled, ConfigSource::Env)
    );
    let _truthy = EnvGuard::set("DISABLE_TELEMETRY", "1");
    let resolved = cfg.resolve_telemetry_mode();
    assert_eq!(
        (resolved.value, resolved.source),
        (TelemetryMode::Disabled, ConfigSource::Env)
    );
    assert!(
        is_telemetry_disabled_sync(),
        "sync gate must agree with resolve_telemetry_mode"
    );
    cfg.requirements.telemetry.pin(
        TelemetryMode::Enabled,
        crate::config::RequirementSource::Unknown,
    );
    let resolved = cfg.resolve_telemetry_mode();
    assert_eq!(
        (resolved.value, resolved.source),
        (TelemetryMode::Enabled, ConfigSource::Requirement)
    );
}
#[test]
#[serial]
fn requirements_telemetry_pin_beats_user_config() {
    unsafe { std::env::remove_var("DISABLE_TELEMETRY") };
    unsafe { std::env::remove_var("GROK_TELEMETRY_ENABLED") };
    let mut cfg = Config::default();
    cfg.features.telemetry = Some(TelemetryMode::Enabled);
    cfg.requirements.telemetry.pin(
        TelemetryMode::Disabled,
        crate::config::RequirementSource::Unknown,
    );
    let off = cfg.resolve_telemetry_mode();
    assert_eq!(
        (off.value, off.source),
        (TelemetryMode::Disabled, ConfigSource::Requirement)
    );
    cfg.features.telemetry = Some(TelemetryMode::Disabled);
    cfg.requirements.telemetry.pin(
        TelemetryMode::Enabled,
        crate::config::RequirementSource::Unknown,
    );
    let on = cfg.resolve_telemetry_mode();
    assert_eq!(
        (on.value, on.source),
        (TelemetryMode::Enabled, ConfigSource::Requirement)
    );
}
#[test]
fn version_overrides_apply_into_typed_config() {
    let mut value: toml::Value = toml::from_str(
        r#"
[models]
default = "grok-build"

[[version_overrides]]
minimum_version = "1.8.0"
[version_overrides.models]
default = "grok-4.5"
"#,
    )
    .unwrap();
    let v = semver::Version::parse("1.8.0").unwrap();
    xai_grok_config::apply_version_overrides(&mut value, &v).unwrap();
    let cfg = Config::new_from_toml_cfg(&value).unwrap();
    assert_eq!(cfg.models.default.as_deref(), Some("grok-4.5"));
}
/// Reproduce the enterprise managed config bug: [model.grok-build] sets context_window=500k for model="grok-4.5". [models].default="grok-4.5" still resolves to the bare prefetched entry (256k).
/// Layer 3 only overrides key "grok-build", not key "grok-4.5". After the Layer 4 slug propagation fix, both keys should have 500k.
#[test]
fn slug_propagation_enterprise_managed_config_key_mismatch() {
    let default_cw = DEFAULT_CONTEXT_WINDOW;
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            default = "grok-4.5"

            [model.grok-build]
            model = "grok-4.5"
            context_window = 500000
            base_url = "https://inference.example.com/v1"
            api_backend = "responses"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    let mut entry = test_model_entry(
        "grok-4.5",
        "https://inference.example.com/v1",
        None,
        None,
        None,
    );
    entry.info.context_window = NonZeroU64::new(default_cw).unwrap();
    prefetched.insert("grok-4.5".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let by_key = resolved
        .get("grok-build")
        .expect("grok-build key must exist");
    assert_eq!(by_key.info.context_window.get(), 500_000);
    assert_eq!(by_key.info.model, "grok-4.5");
    let by_latest = resolved.get("grok-4.5").expect("grok-4.5 key must exist");
    assert_eq!(
        by_latest.info.context_window.get(),
        500_000,
        "BUG: prefetched 'grok-4.5' should inherit 500k from \
         sibling 'grok-build' (same model slug), not stay at {default_cw}"
    );
}
/// Slug propagation should carry over api_backend but NOT agent_type.
#[test]
fn slug_propagation_inherits_api_backend_but_not_agent_type() {
    let default_cw = DEFAULT_CONTEXT_WINDOW;
    let raw: toml::Value = toml::from_str(
        r#"
            [model.grok-build]
            model = "grok-4.5"
            context_window = 500000
            base_url = "https://test.example.com/v1"
            api_backend = "responses"
            agent_type = "grok-build"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    let mut entry = test_model_entry("grok-4.5", "https://test.example.com/v1", None, None, None);
    entry.info.context_window = NonZeroU64::new(default_cw).unwrap();
    entry.info.agent_type = default_agent_type();
    entry.info.api_backend = ApiBackend::default();
    prefetched.insert("grok-4.5".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let latest = resolved.get("grok-4.5").unwrap();
    assert_eq!(
        latest.info.agent_type,
        default_agent_type(),
        "agent_type must NOT be inherited from sibling — each entry owns its own harness"
    );
    assert_eq!(
        latest.info.api_backend,
        ApiBackend::Responses,
        "api_backend should be inherited from sibling"
    );
}
/// When the prefetched entry has an explicitly-set context_window (not the 256k default), slug propagation must NOT overwrite it.
#[test]
fn slug_propagation_does_not_overwrite_explicit_context_window() {
    let raw: toml::Value = toml::from_str(
        r#"
            [model.grok-build]
            model = "grok-4.5"
            context_window = 500000
            base_url = "https://test.example.com/v1"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    let mut entry = test_model_entry("grok-4.5", "https://test.example.com/v1", None, None, None);
    entry.info.context_window = NonZeroU64::new(65_536).unwrap();
    prefetched.insert("grok-4.5".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let latest = resolved.get("grok-4.5").unwrap();
    assert_eq!(
        latest.info.context_window.get(),
        65_536,
        "explicitly-set context_window must not be overwritten by slug propagation"
    );
}
/// Resolves a prefetched `custom-model` (default context window, ChatCompletions) against a same-slug `[model.alias]` donor at 500000 / `responses`, plus whatever `extra_toml` adds.
/// The slug is absent from the built-in catalog so Layer 2 cannot pre-fill the prefetched entry and turn it into its own donor.
fn resolve_custom_model_with_alias_donor(extra_toml: &str) -> ModelEntry {
    let raw: toml::Value = toml::from_str(&format!(
        r#"
            [model.alias]
            model = "custom-model"
            context_window = 500000
            base_url = "https://test.example.com/v1"
            api_backend = "responses"

            {extra_toml}
            "#
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    let mut entry = test_model_entry(
        "custom-model",
        "https://test.example.com/v1",
        None,
        None,
        None,
    );
    entry.info.context_window = NonZeroU64::new(DEFAULT_CONTEXT_WINDOW).unwrap();
    prefetched.insert("custom-model".to_owned(), entry);
    resolve_model_list(&cfg, Some(prefetched))
        .shift_remove("custom-model")
        .expect("custom-model key must exist")
}
/// An explicit `chat_completions` equals the enum default, so propagation must tell it apart from
/// a field that was never set. The context window still inherits from the donor.
#[test]
fn slug_propagation_keeps_explicit_chat_completions_api_backend() {
    let entry = resolve_custom_model_with_alias_donor(
        r#"
            [model.custom-model]
            api_backend = "chat_completions"
            "#,
    );
    assert_eq!(
        (entry.info.api_backend, entry.info.context_window.get()),
        (ApiBackend::ChatCompletions, 500_000)
    );
}
/// A backend inherited from `[model_providers.<id>]` counts as explicit for the model.
#[test]
fn slug_propagation_keeps_provider_chat_completions_api_backend() {
    let entry = resolve_custom_model_with_alias_donor(
        r#"
            [model_providers.gateway]
            base_url = "https://test.example.com/v1"
            api_backend = "chat_completions"
            api_key = "sk-provider"

            [model.custom-model]
            model_provider = "gateway"
            "#,
    );
    assert_eq!(
        (entry.info.api_backend, entry.info.context_window.get()),
        (ApiBackend::ChatCompletions, 500_000)
    );
}
/// A `[model.<id>]` override that leaves `api_backend` unset still inherits from the donor.
#[test]
fn slug_propagation_inherits_api_backend_into_config_entry_without_one() {
    let entry = resolve_custom_model_with_alias_donor(
        r#"
            [model.custom-model]
            name = "Custom Model"
            "#,
    );
    assert_eq!(
        (entry.info.api_backend, entry.info.context_window.get()),
        (ApiBackend::Responses, 500_000)
    );
}
/// When no sibling has a real context_window, slug propagation is a no-op.
#[test]
fn slug_propagation_noop_when_no_donor() {
    let default_cw = DEFAULT_CONTEXT_WINDOW;
    let cfg = Config::default();
    let mut prefetched = IndexMap::new();
    let mut entry = test_model_entry(
        "some-unknown-model",
        "https://test.example.com/v1",
        None,
        None,
        None,
    );
    entry.info.context_window = NonZeroU64::new(default_cw).unwrap();
    prefetched.insert("some-unknown-model".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let model = resolved.get("some-unknown-model").unwrap();
    assert_eq!(
        model.info.context_window.get(),
        default_cw,
        "no donor exists, context_window should stay at parser default"
    );
}
/// Build a minimal `ModelEntry` for testing resolve_model_list.
fn prefetch_model_entry(slug: &str, context_window: u64, api_backend: ApiBackend) -> ModelEntry {
    ModelEntry {
        info: ModelInfo {
            model: slug.to_owned(),
            base_url: "https://test.example.com/v1".to_owned(),
            name: Some(slug.to_owned()),
            api_backend,
            context_window: NonZeroU64::new(context_window).unwrap(),
            ..Default::default()
        },
        mtls_cert_dir: None,
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
    }
}
#[test]
fn global_extra_headers_apply_to_model_without_override() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        r#"
            [models]
            extra_headers = { "X-Request-Tags" = "team=example,env=prod" }
            "#,
        None,
    );
    let model = models.get(dm).expect("default model should exist");
    assert_eq!(
        model
            .info
            .extra_headers
            .get("X-Request-Tags")
            .map(String::as_str),
        Some("team=example,env=prod"),
        "global [models].extra_headers must apply to a model with no per-model override"
    );
}
#[test]
fn per_model_extra_headers_override_global_per_key() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
                [models]
                extra_headers = {{ "X-Request-Tags" = "team=example,env=staging", "X-Team" = "platform" }}

                [model."{dm}"]
                extra_headers = {{ "X-Request-Tags" = "team=example,env=prod" }}
                "#,
        ),
        None,
    );
    let model = models.get(dm).expect("default model should exist");
    assert_eq!(
        model
            .info
            .extra_headers
            .get("X-Request-Tags")
            .map(String::as_str),
        Some("team=example,env=prod"),
        "per-model extra_headers must override the global value for that key"
    );
    assert_eq!(
        model.info.extra_headers.get("X-Team").map(String::as_str),
        Some("platform"),
        "a global-only key must still be inherited when a model overrides a different key"
    );
}
#[test]
fn per_model_extra_headers_override_global_case_insensitively() {
    let dm = crate::models::default_model();
    let (_, models) = resolve_models_from_toml(
        &format!(
            r#"
                [models]
                extra_headers = {{ "X-Request-Tags" = "global" }}

                [model."{dm}"]
                extra_headers = {{ "x-request-tags" = "permodel" }}
                "#,
        ),
        None,
    );
    let model = models.get(dm).expect("default model should exist");
    let cost_tags: Vec<&str> = model
        .info
        .extra_headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("x-request-tags"))
        .map(|(_, v)| v.as_str())
        .collect();
    assert_eq!(
        cost_tags,
        vec!["permodel"],
        "per-model value must win case-insensitively, with no global case-variant duplicate"
    );
    assert!(
        !model.info.extra_headers.contains_key("X-Request-Tags"),
        "global \"X-Request-Tags\" must not co-exist with per-model \"x-request-tags\""
    );
}
#[test]
fn global_extra_headers_apply_to_prefetched_model() {
    let mut cfg = Config::default();
    cfg.models.extra_headers.insert(
        "X-Request-Tags".to_owned(),
        "team=example,env=prod".to_owned(),
    );
    let entry = prefetch_model_entry("remote-only-model", 200_000, ApiBackend::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert("remote-only-model".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let model = resolved
        .get("remote-only-model")
        .expect("prefetched model should exist");
    assert_eq!(
        model
            .info
            .extra_headers
            .get("X-Request-Tags")
            .map(String::as_str),
        Some("team=example,env=prod"),
        "global [models].extra_headers must cover models from /v1/models"
    );
}
fn catalog_betas() -> [xai_grok_sampling_types::AnthropicBeta; 10] {
    use xai_grok_sampling_types::AnthropicBeta::*;
    [
        ClaudeCode,
        InterleavedThinking,
        ThinkingTokenCount,
        ContextManagement,
        PromptCachingScope,
        MidConversationSystem,
        MidConversationToolChanges,
        AdvisorTool,
        Effort,
        FallbackCredit,
    ]
}

#[test]
fn bundled_betas_reach_prefetched_messages_rows_with_empty_headers() {
    let key = "claude-sonnet-5.5";
    let entry = prefetch_model_entry(key, 200_000, ApiBackend::Messages);
    assert!(entry.info.extra_headers.is_empty());
    let (cfg, resolved) =
        resolve_models_from_toml("", Some(IndexMap::from([(key.to_owned(), entry)])));
    let seed = default_model_entries(&cfg.endpoints);
    for info in [&seed[key].info, &resolved[key].info] {
        assert!(info.extra_headers.is_empty());
        assert_eq!(
            info.wire_capabilities.as_ref().unwrap().anthropic_betas,
            catalog_betas()
        );
    }
}

#[test]
fn prefetched_wire_capabilities_take_precedence_over_bundled_betas() {
    use xai_grok_sampling_types::{AnthropicBeta, WireCapabilities};
    let key = "claude-sonnet-5.5";
    for betas in [vec![], vec![AnthropicBeta::Effort]] {
        let mut entry = prefetch_model_entry(key, 200_000, ApiBackend::Messages);
        entry.info.wire_capabilities = Some(WireCapabilities {
            anthropic_betas: betas.clone(),
            ..Default::default()
        });
        entry
            .info
            .extra_headers
            .insert("X-Live".into(), "live-only".into());
        let (_, resolved) =
            resolve_models_from_toml("", Some(IndexMap::from([(key.to_owned(), entry)])));
        let sampler = resolve_sampling(&resolved[key], None);
        assert_eq!(sampler.extra_headers["X-Live"], "live-only");
        assert_eq!(
            sampler.route.unwrap().wire_capabilities.anthropic_betas,
            betas
        );
    }
}

#[test]
fn config_extra_headers_replace_live_headers_without_erasing_betas() {
    let key = "claude-sonnet-5.5";
    let mut entry = prefetch_model_entry(key, 200_000, ApiBackend::Messages);
    entry
        .info
        .extra_headers
        .insert("X-Live".into(), "live-only".into());
    let (_, resolved) = resolve_models_from_toml(
        r#"
            [model."claude-sonnet-5.5"]
            extra_headers = { "X-Team" = "platform" }
        "#,
        Some(IndexMap::from([(key.to_owned(), entry)])),
    );
    let info = &resolved[key].info;
    assert_eq!(info.extra_headers.len(), 1);
    assert_eq!(info.extra_headers["X-Team"], "platform");
    assert_eq!(
        info.wire_capabilities.as_ref().unwrap().anthropic_betas,
        catalog_betas()
    );
}

#[test]
fn offline_resolution_keeps_bundled_headers_and_wire_capabilities_intact() {
    let (cfg, resolved) = resolve_models_from_toml("", None);
    let seed = default_model_entries(&cfg.endpoints);
    assert_eq!(seed.len(), 11);
    for (key, row) in seed {
        let info = &resolved[&key].info;
        assert_eq!(info.extra_headers, row.info.extra_headers, "{key}");
        assert_eq!(info.wire_capabilities, row.info.wire_capabilities, "{key}");
        let wire = info.wire_capabilities.as_ref().unwrap();
        assert_eq!(wire.tool_search, info.tool_search, "{key}");
        assert_eq!(
            wire.max_output_tokens.map(|cap| cap.get()),
            info.max_completion_tokens,
            "{key}"
        );
        if info.api_backend == ApiBackend::Messages {
            assert_eq!(wire.anthropic_betas, catalog_betas(), "{key}");
        } else {
            assert!(wire.anthropic_betas.is_empty(), "{key}");
        }
    }
}

#[test]
fn global_model_defaults_apply_to_model_without_override() {
    let mut cfg = Config::default();
    cfg.models.temperature = Some(0.5);
    cfg.models.top_p = Some(0.25);
    cfg.models.max_completion_tokens = Some(4096);
    cfg.models.max_retries = Some(9);
    cfg.models.inference_idle_timeout_secs = Some(600);
    cfg.models.subagent_rate_limit_max_attempts = Some(12);
    cfg.models.stream_tool_calls = Some(true);
    let entry = prefetch_model_entry("remote-only-model", 200_000, ApiBackend::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert("remote-only-model".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let info = &resolved
        .get("remote-only-model")
        .expect("prefetched model should exist")
        .info;
    assert_eq!(info.temperature, Some(0.5));
    assert_eq!(info.top_p, Some(0.25));
    assert_eq!(info.max_completion_tokens, Some(4096));
    assert_eq!(info.max_retries, Some(9));
    assert_eq!(info.inference_idle_timeout_secs, Some(600));
    assert_eq!(info.subagent_rate_limit_max_attempts, Some(12));
    assert_eq!(info.stream_tool_calls, Some(true));
}
#[test]
fn rate_limit_retry_threshold_resolves_toml_precedence_and_propagates() {
    let global_only = prefetch_model_entry("global-only", 200_000, ApiBackend::default());
    let mut prefetched = prefetch_model_entry("prefetched", 200_000, ApiBackend::default());
    prefetched.info.rate_limit_retry_threshold = Some(5);
    let mut overridden = prefetch_model_entry("per-model", 200_000, ApiBackend::default());
    overridden.info.rate_limit_retry_threshold = Some(6);
    let prefetched = IndexMap::from([
        ("global-only".to_owned(), global_only),
        ("prefetched".to_owned(), prefetched),
        ("per-model".to_owned(), overridden),
    ]);
    let (_, models) = resolve_models_from_toml(
        r#"
            [models]
            rate_limit_retry_threshold = 4

            [model."per-model"]
            rate_limit_retry_threshold = 7
        "#,
        Some(prefetched),
    );
    assert_eq!(
        models
            .get("global-only")
            .and_then(|m| m.info.rate_limit_retry_threshold),
        Some(4),
        "the global scalar must fill an unset prefetched model"
    );
    assert_eq!(
        models
            .get("prefetched")
            .and_then(|m| m.info.rate_limit_retry_threshold),
        Some(5),
        "a prefetched value must beat the global fallback"
    );
    assert_eq!(
        models
            .get("per-model")
            .and_then(|m| m.info.rate_limit_retry_threshold),
        Some(7),
        "a per-model TOML value must beat prefetched and global values"
    );
    assert_eq!(
        models
            .get("per-model")
            .and_then(|m| resolve_sampling(m, None).rate_limit_retry_threshold),
        Some(7),
        "the resolved model value must reach SamplerConfig"
    );
}
#[test]
fn per_model_value_overrides_global_model_default() {
    let mut cfg = Config::default();
    cfg.models.max_retries = Some(9);
    cfg.models.max_completion_tokens = Some(8192);
    cfg.config_models.insert(
        "remote-only-model".to_owned(),
        ConfigModelOverride {
            max_retries: Some(2),
            ..Default::default()
        },
    );
    let entry = prefetch_model_entry("remote-only-model", 200_000, ApiBackend::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert("remote-only-model".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let model = resolved
        .get("remote-only-model")
        .expect("model should exist");
    assert_eq!(
        model.info.max_retries,
        Some(2),
        "per-model value must win over the [models] default"
    );
    assert_eq!(
        model.info.max_completion_tokens,
        Some(8192),
        "a global-only default must still be inherited"
    );
}
#[test]
fn global_model_defaults_do_not_override_prefetched_value() {
    let mut cfg = Config::default();
    cfg.models.max_retries = Some(9);
    cfg.models.temperature = Some(0.5);
    let mut entry = prefetch_model_entry("remote-only-model", 200_000, ApiBackend::default());
    entry.info.max_retries = Some(3);
    let mut prefetched = IndexMap::new();
    prefetched.insert("remote-only-model".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let model = resolved
        .get("remote-only-model")
        .expect("prefetched model should exist");
    assert_eq!(
        model.info.max_retries,
        Some(3),
        "a prefetched value must beat the [models] default (fallback semantics)"
    );
    assert_eq!(
        model.info.temperature,
        Some(0.5),
        "a field the prefetch left unset must inherit the [models] default"
    );
}
#[test]
fn config_model_reasoning_efforts_parses_inline_tables_and_bare_strings() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.custom]
            model = "custom"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            reasoning_efforts = [
                { value = "high", label = "High", default = true },
                { id = "deep", value = "xhigh", label = "Deep", description = "Max" },
            ]

            [model.shorthand]
            model = "shorthand"
            base_url = "https://api.example.com/v1"
            context_window = 200000
            reasoning_efforts = ["low", "high"]
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let custom = &resolved.get("custom").expect("custom model").info;
    let [e0, e1] = custom.reasoning_efforts.as_slice() else {
        panic!(
            "expected two reasoning efforts: {:?}",
            custom.reasoning_efforts
        );
    };
    assert_eq!(e0.label, "High");
    assert!(e0.default);
    assert_eq!(e1.id, "deep");
    assert_eq!(e1.value, ReasoningEffort::Xhigh);
    let shorthand = &resolved.get("shorthand").expect("shorthand model").info;
    let ids: Vec<_> = shorthand
        .reasoning_efforts
        .iter()
        .map(|o| o.id.as_str())
        .collect();
    assert_eq!(ids, ["low", "high"]);
    assert_eq!(
        shorthand
            .reasoning_efforts
            .first()
            .map(|e| e.label.as_str()),
        Some("Low")
    );
}
#[test]
fn resolve_model_list_config_reasoning_efforts_beats_remote() {
    let raw_config: toml::Value = toml::from_str(
        r#"
            [model.grok-x]
            reasoning_efforts = ["low"]
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let mut entry = prefetch_model_entry("grok-x", 200_000, ApiBackend::default());
    entry.info.reasoning_efforts = vec![ReasoningEffortOption {
        id: "high".to_string(),
        value: ReasoningEffort::High,
        label: "High".to_string(),
        description: None,
        default: false,
    }];
    let mut prefetched = IndexMap::new();
    prefetched.insert("grok-x".to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let efforts = &resolved
        .get("grok-x")
        .expect("grok-x")
        .info
        .reasoning_efforts;
    assert_eq!(efforts.len(), 1);
    assert_eq!(
        efforts.first().map(|e| e.id.as_str()),
        Some("low"),
        "config.toml list must override remote"
    );
}
/// The prefetched `grok-4.6-build` row: a `["low", "high"]` menu with `high` marked default plus the legacy `high` scalar.
fn prefetched_menu_donor() -> ModelEntry {
    let mut entry = prefetch_model_entry("grok-4.6-build", 200_000, ApiBackend::default());
    entry.info.reasoning_efforts = ["low", "high"]
        .into_iter()
        .map(|id| ReasoningEffortOption {
            id: id.to_string(),
            value: id.parse().unwrap(),
            label: id.to_string(),
            description: None,
            default: id == "high",
        })
        .collect();
    entry.info.reasoning_effort = Some(ReasoningEffort::High);
    entry
}
/// Resolves `config_toml` (rows pointing at `model = "grok-4.6-build"`) against `donor` prefetched under the wire id.
/// A custom models endpoint keeps the built-in `grok-4.6` catalog row (which has its own menu) out of Layer 1.
fn resolve_with_menu_donor(config_toml: &str, donor: ModelEntry) -> IndexMap<String, ModelEntry> {
    let raw: toml::Value = toml::from_str(config_toml).unwrap();
    let mut cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    cfg.endpoints.models_base_url = Some("https://test.example.com/v1".to_owned());
    let mut prefetched = IndexMap::new();
    prefetched.insert("grok-4.6-build".to_owned(), donor);
    resolve_model_list(&cfg, Some(prefetched))
}
/// Resolves a single `[model."{key}"]` row (`model = "grok-4.6-build"`, no menu) against `donor`; `key` is the
/// wire id itself or an alias of it.
fn resolve_row_with_menu_donor(key: &str, extra_toml: &str, donor: ModelEntry) -> ModelEntry {
    let config_toml = format!(
        r#"
            [model."{key}"]
            model = "grok-4.6-build"
            base_url = "https://test.example.com/v1"
            {extra_toml}
            "#
    );
    resolve_with_menu_donor(&config_toml, donor)
        .shift_remove(key)
        .expect("config key must exist")
}
fn effort_ids(info: &ModelInfo) -> Vec<&str> {
    info.reasoning_efforts
        .iter()
        .map(|o| o.id.as_str())
        .collect()
}
#[test]
fn slug_propagation_inherits_reasoning_efforts_and_derives_legacy_fields() {
    let info = resolve_row_with_menu_donor("grok-4.6", "", prefetched_menu_donor()).info;
    assert_eq!(effort_ids(&info), ["low", "high"]);
    assert!(info.supports_reasoning_effort);
    assert_eq!(info.reasoning_effort, Some(ReasoningEffort::High));
}
/// A config alias with its own restricted menu is that row's choice, not a donor: the same-key fetched row
/// keeps feeding the other empty aliases of the wire id.
#[test]
fn slug_propagation_prefers_same_key_menu_donor_over_restricted_alias() {
    let resolved = resolve_with_menu_donor(
        r#"
            [model."grok-4.6"]
            model = "grok-4.6-build"
            base_url = "https://test.example.com/v1"

            [model."grok-4.6-cheap"]
            model = "grok-4.6-build"
            base_url = "https://test.example.com/v1"
            reasoning_efforts = ["low"]
            "#,
        prefetched_menu_donor(),
    );
    let info = |key: &str| &resolved.get(key).expect(key).info;
    assert_eq!(effort_ids(info("grok-4.6-build")), ["low", "high"]);
    assert_eq!(effort_ids(info("grok-4.6")), ["low", "high"]);
    assert_eq!(
        info("grok-4.6").reasoning_effort,
        Some(ReasoningEffort::High)
    );
    assert_eq!(effort_ids(info("grok-4.6-cheap")), ["low"]);
}
/// Inheriting an unmarked `capabilities` menu must carry the server-default flag along, or the alias would
/// derive `.first()` (`low`) where the same-key row sends nothing.
#[test]
fn slug_inherited_unmarked_capabilities_menu_keeps_no_default_effort() {
    let row = serde_json::json!({
        "id": "grok-4.6-build",
        "capabilities": { "reasoning_effort": ["low", "medium", "high", "xhigh"] }
    });
    let parsed = crate::remote::client::parse_remote_model_value(
        &row,
        "https://test.example.com/v1",
        &indexmap::IndexMap::new(),
    )
    .expect("row parses");
    let entry = resolve_row_with_menu_donor("grok-4.6", "", ModelEntry::from_config_entry(&parsed));
    assert_eq!(effort_ids(&entry.info), ["low", "medium", "high", "xhigh"]);
    assert!(entry.info.supports_reasoning_effort);
    assert!(entry.info.reasoning_effort_server_default);
    assert_eq!(entry.info.reasoning_effort, None);
    assert_eq!(resolve_sampling(&entry, None).reasoning_effort, None);
}
/// An explicit `supports_reasoning_effort = false` in config discards the menu whether it arrives through the
/// same-key base (wire-id key) or through slug propagation (alias key), and the scalar whether it came from the
/// catalog row or from the config row itself, so nothing reaches the wire.
#[test]
fn explicit_supports_reasoning_effort_false_discards_inherited_menu() {
    for key in ["grok-4.6-build", "grok-4.6"] {
        let mut donor = prefetched_menu_donor();
        donor.info.reasoning_effort_server_default = true;
        let entry = resolve_row_with_menu_donor(
            key,
            r#"
            supports_reasoning_effort = false
            reasoning_effort = "high"
            "#,
            donor,
        );
        assert!(entry.info.reasoning_efforts.is_empty(), "{key}");
        assert!(!entry.info.supports_reasoning_effort, "{key}");
        assert!(!entry.info.reasoning_effort_server_default, "{key}");
        assert_eq!(entry.info.reasoning_effort, None, "{key}");
        assert_eq!(
            resolve_sampling(&entry, None).reasoning_effort,
            None,
            "{key}"
        );
    }
}
/// A `/v1/models` row whose `capabilities` names no default keeps the menu but sends no effort, so the
/// server applies its own instead of the lowest listed tier.
#[test]
fn capabilities_menu_without_default_resolves_to_no_reasoning_effort() {
    let mut cfg = Config::default();
    cfg.endpoints.models_base_url = Some("https://test.example.com/v1".to_owned());
    let row = serde_json::json!({
        "id": "grok-4.6-build",
        "capabilities": { "reasoning_effort": ["low", "medium", "high", "xhigh"] }
    });
    let parsed = crate::remote::client::parse_remote_model_value(
        &row,
        "https://test.example.com/v1",
        &indexmap::IndexMap::new(),
    )
    .expect("row parses");
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "grok-4.6-build".to_owned(),
        ModelEntry::from_config_entry(&parsed),
    );
    let info = resolve_model_list(&cfg, Some(prefetched))
        .shift_remove("grok-4.6-build")
        .expect("grok-4.6-build key must exist")
        .info;
    assert_eq!(info.reasoning_efforts.len(), 4);
    assert!(info.supports_reasoning_effort);
    assert_eq!(info.reasoning_effort, None);
}
#[test]
fn resolve_model_list_inherits_context_window_from_default_when_prefetched_has_fallback() {
    let historical = grok_bake_is_historical();
    let cfg = Config::default();
    let dm = "grok-4.6";
    let default_cw = DEFAULT_CONTEXT_WINDOW;
    let entry = prefetch_model_entry(dm, default_cw, ApiBackend::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert(dm.to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved.get(dm).expect("model must exist");
    if historical {
        assert_ne!(
            entry.info.context_window.get(),
            default_cw,
            "context_window should have been inherited from hardcoded default, not left at DEFAULT_CONTEXT_WINDOW"
        );
        assert_eq!(entry.info.context_window.get(), 524_288);
    } else {
        assert_eq!(
            entry.info.context_window.get(),
            default_cw,
            "removed donor leaves the hydration placeholder"
        );
    }
}
#[test]
fn choices_mark_the_window_explicit_and_donate_to_slug_siblings() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let choices = vec![
        NonZeroU64::new(DEFAULT_CONTEXT_WINDOW).unwrap(),
        NonZeroU64::new(500_000).unwrap(),
    ];
    let mut primary = prefetch_model_entry(dm, DEFAULT_CONTEXT_WINDOW, ApiBackend::default());
    primary.info.context_windows = choices.clone();
    let sibling = prefetch_model_entry(dm, DEFAULT_CONTEXT_WINDOW, ApiBackend::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert(dm.to_owned(), primary);
    prefetched.insert(format!("{dm}-alias"), sibling);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let primary = resolved.get(dm).expect("primary must exist");
    assert_eq!(primary.info.context_window.get(), DEFAULT_CONTEXT_WINDOW);
    let sibling = resolved
        .get(&format!("{dm}-alias"))
        .expect("sibling must exist");
    assert_eq!(sibling.info.context_windows, choices);
}
#[test]
fn scalar_override_keeps_the_inherited_choices() {
    let dm = crate::models::default_model();
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            context_window = 300000
            "#
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let mut entry = prefetch_model_entry(dm, DEFAULT_CONTEXT_WINDOW, ApiBackend::default());
    entry.info.context_windows = vec![
        NonZeroU64::new(DEFAULT_CONTEXT_WINDOW).unwrap(),
        NonZeroU64::new(500_000).unwrap(),
    ];
    let mut prefetched = IndexMap::new();
    prefetched.insert(dm.to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let model = resolved.get(dm).expect("model must exist");
    assert_eq!(model.info.context_window.get(), 300_000);
    let windows: Vec<u64> = model.info.context_windows.iter().map(|w| w.get()).collect();
    assert_eq!(windows, [300_000, DEFAULT_CONTEXT_WINDOW, 500_000]);
}
#[test]
fn resolve_model_list_does_not_override_explicitly_set_context_window() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let explicit_cw = 65_536;
    let entry = prefetch_model_entry(dm, explicit_cw, ApiBackend::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert(dm.to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved.get(dm).expect("model must exist");
    assert_eq!(
        entry.info.context_window.get(),
        explicit_cw,
        "explicitly-set context_window must not be overwritten by default"
    );
}
#[test]
fn resolve_model_list_inherits_agent_type_and_api_backend() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let default_cw = DEFAULT_CONTEXT_WINDOW;
    let entry = prefetch_model_entry(dm, default_cw, ApiBackend::default());
    let mut prefetched = IndexMap::new();
    prefetched.insert(dm.to_owned(), entry);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved.get(dm).expect("model must exist");
    let defaults = default_model_entries(&EndpointsConfig::default());
    if let Some(default) = defaults.get(dm) {
        if default.info.agent_type != DEFAULT_AGENT_TYPE {
            assert_eq!(
                entry.info.agent_type, default.info.agent_type,
                "agent_type should be inherited from default"
            );
        }
        if default.info.api_backend != ApiBackend::default() {
            assert_eq!(
                entry.info.api_backend, default.info.api_backend,
                "api_backend should be inherited from default"
            );
        }
    }
}
#[test]
fn hub_config_default_has_no_url() {
    assert!(HubConfig::default().url.is_none());
    assert!(!HubConfig::default().is_enabled());
}
#[test]
fn hub_config_is_enabled_only_for_nonempty_url() {
    assert!(
        HubConfig {
            url: Some("wss://hub.example/ws".into()),
        }
        .is_enabled()
    );
    assert!(
        !HubConfig {
            url: Some("   ".into()),
        }
        .is_enabled()
    );
}
#[test]
fn resolve_model_list_prunes_bundled_entries_not_in_prefetch() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let mut defs = default_model_entries(&EndpointsConfig::default());
    let mut p = IndexMap::new();
    if let Some(e) = defs.shift_remove(dm) {
        p.insert(dm.to_string(), e);
    }
    let resolved = resolve_model_list(&cfg, Some(p));
    assert!(resolved.contains_key(dm));
    let no_p = resolve_model_list(&cfg, None);
    assert!(no_p.contains_key(dm));
}
#[test]
fn resolve_model_list_prefetch_visibility_matches_auth_and_server_list() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let mut defs = default_model_entries(&EndpointsConfig::default());
    let mut p = IndexMap::new();
    if let Some(e) = defs.shift_remove(dm) {
        p.insert(dm.to_string(), e);
    }
    let resolved = resolve_model_list(&cfg, Some(p));
    let sess: Vec<_> = resolved
        .values()
        .filter(|e| e.visible_for_auth(true))
        .collect();
    let api: Vec<_> = resolved
        .values()
        .filter(|e| e.visible_for_auth(false))
        .collect();
    assert_eq!(sess.len(), 1);
    assert_eq!(api.len(), 1);
}
#[test]
fn resolve_model_list_keeps_prefetch_only_entries_and_prunes_defaults() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let mut p = IndexMap::new();
    let e = prefetch_model_entry("secret-xyz", 200000, ApiBackend::default());
    p.insert("secret-xyz".to_string(), e);
    let resolved = resolve_model_list(&cfg, Some(p));
    assert!(resolved.contains_key("secret-xyz"));
    assert!(!resolved.contains_key(dm));
}
#[test]
fn resolve_model_list_prefetch_replaces_bundled_entirely() {
    let cfg = Config::default();
    let dm = crate::models::default_model();
    let mut p = IndexMap::new();
    let e = prefetch_model_entry("other-model", 500_000, ApiBackend::Responses);
    p.insert("other-model".to_string(), e);
    let resolved = resolve_model_list(&cfg, Some(p));
    assert!(resolved.contains_key("other-model"));
    assert!(!resolved.contains_key(dm));
}
#[test]
fn resolve_model_list_empty_prefetch_yields_empty_base() {
    let cfg = Config::default();
    let resolved = resolve_model_list(&cfg, Some(IndexMap::new()));
    assert!(resolved.is_empty());
}
/// Regression: enterprise managed config overlays env_key on an oauth-only catalog entry.
/// BYOK must force visibility for API-key users so a base `supported_in_api: false` does not leak into the overlay.
#[test]
fn byok_config_overlay_visible_to_api_key_users() {
    let raw: toml::Value = toml::from_str(
        r#"
            [model.enterprise-alias]
            model = "grok-4.5"
            base_url = "https://inference.company.com/v1"
            env_key = "COMPANY_TOKEN"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut base = prefetch_model_entry("enterprise-alias", 200_000, ApiBackend::default());
    base.info.supported_in_api = false;
    let mut prefetched = IndexMap::new();
    prefetched.insert("enterprise-alias".to_owned(), base);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved
        .get("enterprise-alias")
        .expect("enterprise-alias must exist");
    assert!(
        entry.visible_for_auth(false),
        "BYOK config entry must be visible to API-key users — \
         env_key must override base supported_in_api=false"
    );
}
/// Guard: a config overlay WITHOUT credentials must NOT flip the bundled supported_in_api flag.
/// Only BYOK triggers that override.
#[test]
fn plain_config_overlay_preserves_bundled_visibility() {
    let dm = crate::models::default_model();
    let bundled = default_model_entries(&EndpointsConfig::default())
        .get(dm)
        .expect("bundled default must exist")
        .clone();
    let raw: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            context_window = 300000
            "#
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let entry = resolved.get(dm).expect("bundled default must exist");
    assert_eq!(
        entry.visible_for_auth(false),
        bundled.visible_for_auth(false),
        "non-BYOK config overlay must preserve bundled supported_in_api"
    );
    assert_eq!(
        entry.visible_for_auth(true),
        bundled.visible_for_auth(true),
        "non-BYOK config overlay must preserve bundled OAuth visibility"
    );
}
#[test]
#[serial]
fn mcp_liveness_watchers_default_is_true() {
    unsafe { std::env::remove_var("GROK_MCP_LIVENESS_WATCHERS") };
    let r = resolve_mcp_liveness_watchers(None, None, None, None, None);
    assert!(r.value, "default-on by spec");
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
#[serial]
fn mcp_liveness_watchers_requirement_wins_over_everything() {
    unsafe { std::env::set_var("GROK_MCP_LIVENESS_WATCHERS", "true") };
    let r =
        resolve_mcp_liveness_watchers(Some(false), Some(true), Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("GROK_MCP_LIVENESS_WATCHERS") };
    assert!(!r.value, "requirement overrides every other layer");
    assert_eq!(r.source, ConfigSource::Requirement);
}
#[test]
#[serial]
fn mcp_liveness_watchers_cli_wins_over_env_and_below() {
    unsafe { std::env::set_var("GROK_MCP_LIVENESS_WATCHERS", "true") };
    let r = resolve_mcp_liveness_watchers(None, Some(false), Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("GROK_MCP_LIVENESS_WATCHERS") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Cli);
}
#[test]
#[serial]
fn mcp_liveness_watchers_env_wins_over_config_and_below() {
    unsafe { std::env::set_var("GROK_MCP_LIVENESS_WATCHERS", "false") };
    let r = resolve_mcp_liveness_watchers(None, None, Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("GROK_MCP_LIVENESS_WATCHERS") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
}
#[test]
#[serial]
fn mcp_liveness_watchers_config_wins_over_managed_and_feature_flag() {
    unsafe { std::env::remove_var("GROK_MCP_LIVENESS_WATCHERS") };
    let r = resolve_mcp_liveness_watchers(None, None, Some(false), Some(true), Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
#[serial]
fn mcp_liveness_watchers_managed_wins_over_feature_flag() {
    unsafe { std::env::remove_var("GROK_MCP_LIVENESS_WATCHERS") };
    let r = resolve_mcp_liveness_watchers(None, None, None, Some(false), Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::ManagedConfig);
}
#[test]
#[serial]
fn mcp_liveness_watchers_feature_flag_used_when_no_higher_layer() {
    unsafe { std::env::remove_var("GROK_MCP_LIVENESS_WATCHERS") };
    let r = resolve_mcp_liveness_watchers(None, None, None, None, Some(false));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Remote);
}
#[test]
#[serial]
fn mcp_auto_restart_default_is_true() {
    unsafe { std::env::remove_var("GROK_MCP_AUTO_RESTART") };
    let r = resolve_mcp_auto_restart(None, None, None, None, None);
    assert!(r.value, "recovery is on by default");
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
#[serial]
fn mcp_auto_restart_requirement_wins_over_everything() {
    unsafe { std::env::set_var("GROK_MCP_AUTO_RESTART", "false") };
    let r = resolve_mcp_auto_restart(
        Some(true),
        Some(false),
        Some(false),
        Some(false),
        Some(false),
    );
    unsafe { std::env::remove_var("GROK_MCP_AUTO_RESTART") };
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Requirement);
}
#[test]
#[serial]
fn mcp_auto_restart_env_wins_over_config_and_below() {
    unsafe { std::env::set_var("GROK_MCP_AUTO_RESTART", "true") };
    let r = resolve_mcp_auto_restart(None, None, Some(false), Some(false), Some(false));
    unsafe { std::env::remove_var("GROK_MCP_AUTO_RESTART") };
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Env);
}
#[test]
#[serial]
fn turn_transient_retry_default_is_true() {
    unsafe { std::env::remove_var("GROK_TURN_TRANSIENT_RETRY") };
    let r = resolve_turn_transient_retry(None, None, None, None, None);
    assert!(r.value, "transient retry is on by default");
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
#[serial]
fn turn_transient_retry_config_kill_switch() {
    unsafe { std::env::remove_var("GROK_TURN_TRANSIENT_RETRY") };
    let r = resolve_turn_transient_retry(None, None, Some(false), None, None);
    assert!(
        !r.value,
        "config `[features] turn_transient_retry = false` disables"
    );
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
#[serial]
fn turn_transient_retry_remote_flag_disables_below_config() {
    unsafe { std::env::remove_var("GROK_TURN_TRANSIENT_RETRY") };
    let r = resolve_turn_transient_retry(None, None, None, None, Some(false));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Remote);
    let r = resolve_turn_transient_retry(None, None, Some(true), None, Some(false));
    assert!(r.value);
    assert_eq!(r.source, ConfigSource::Config);
    let r = resolve_turn_transient_retry(None, None, Some(false), None, Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
#[serial]
fn turn_transient_retry_env_wins_over_config() {
    unsafe { std::env::set_var("GROK_TURN_TRANSIENT_RETRY", "false") };
    let r = resolve_turn_transient_retry(None, None, Some(true), None, None);
    unsafe { std::env::remove_var("GROK_TURN_TRANSIENT_RETRY") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
}
#[test]
#[serial]
fn mcp_push_server_status_default_is_true() {
    unsafe { std::env::remove_var("GROK_MCP_PUSH_SERVER_STATUS") };
    let r = resolve_mcp_push_server_status(None, None, None, None, None);
    assert!(r.value, "default-on by spec");
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
#[serial]
fn mcp_push_server_status_requirement_wins_over_everything() {
    unsafe { std::env::set_var("GROK_MCP_PUSH_SERVER_STATUS", "true") };
    let r =
        resolve_mcp_push_server_status(Some(false), Some(true), Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("GROK_MCP_PUSH_SERVER_STATUS") };
    assert!(!r.value, "requirement overrides every other layer");
    assert_eq!(r.source, ConfigSource::Requirement);
}
#[test]
#[serial]
fn mcp_push_server_status_cli_wins_over_env_and_below() {
    unsafe { std::env::set_var("GROK_MCP_PUSH_SERVER_STATUS", "true") };
    let r = resolve_mcp_push_server_status(None, Some(false), Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("GROK_MCP_PUSH_SERVER_STATUS") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Cli);
}
#[test]
#[serial]
fn mcp_push_server_status_env_wins_over_config_and_below() {
    unsafe { std::env::set_var("GROK_MCP_PUSH_SERVER_STATUS", "false") };
    let r = resolve_mcp_push_server_status(None, None, Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("GROK_MCP_PUSH_SERVER_STATUS") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
}
#[test]
#[serial]
fn mcp_push_server_status_config_wins_over_managed_and_feature_flag() {
    unsafe { std::env::remove_var("GROK_MCP_PUSH_SERVER_STATUS") };
    let r = resolve_mcp_push_server_status(None, None, Some(false), Some(true), Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
#[serial]
fn mcp_push_server_status_managed_wins_over_feature_flag() {
    unsafe { std::env::remove_var("GROK_MCP_PUSH_SERVER_STATUS") };
    let r = resolve_mcp_push_server_status(None, None, None, Some(false), Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::ManagedConfig);
}
#[test]
#[serial]
fn mcp_push_server_status_feature_flag_used_when_no_higher_layer() {
    unsafe { std::env::remove_var("GROK_MCP_PUSH_SERVER_STATUS") };
    let r = resolve_mcp_push_server_status(None, None, None, None, Some(false));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Remote);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_default_is_true() {
    unsafe { std::env::remove_var("GROK_MCP_RECURSIVE_CONFIG_WATCH") };
    let r = resolve_mcp_recursive_config_watch(None, None, None, None, None);
    assert!(r.value, "default-on by spec");
    assert_eq!(r.source, ConfigSource::Default);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_requirement_wins_over_everything() {
    unsafe { std::env::set_var("GROK_MCP_RECURSIVE_CONFIG_WATCH", "true") };
    let r = resolve_mcp_recursive_config_watch(
        Some(false),
        Some(true),
        Some(true),
        Some(true),
        Some(true),
    );
    unsafe { std::env::remove_var("GROK_MCP_RECURSIVE_CONFIG_WATCH") };
    assert!(!r.value, "requirement overrides every other layer");
    assert_eq!(r.source, ConfigSource::Requirement);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_cli_wins_over_env_and_below() {
    unsafe { std::env::set_var("GROK_MCP_RECURSIVE_CONFIG_WATCH", "true") };
    let r =
        resolve_mcp_recursive_config_watch(None, Some(false), Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("GROK_MCP_RECURSIVE_CONFIG_WATCH") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Cli);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_env_wins_over_config_and_below() {
    unsafe { std::env::set_var("GROK_MCP_RECURSIVE_CONFIG_WATCH", "false") };
    let r = resolve_mcp_recursive_config_watch(None, None, Some(true), Some(true), Some(true));
    unsafe { std::env::remove_var("GROK_MCP_RECURSIVE_CONFIG_WATCH") };
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Env);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_config_wins_over_managed_and_feature_flag() {
    unsafe { std::env::remove_var("GROK_MCP_RECURSIVE_CONFIG_WATCH") };
    let r = resolve_mcp_recursive_config_watch(None, None, Some(false), Some(true), Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Config);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_managed_wins_over_feature_flag() {
    unsafe { std::env::remove_var("GROK_MCP_RECURSIVE_CONFIG_WATCH") };
    let r = resolve_mcp_recursive_config_watch(None, None, None, Some(false), Some(true));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::ManagedConfig);
}
#[test]
#[serial]
fn mcp_recursive_config_watch_feature_flag_used_when_no_higher_layer() {
    unsafe { std::env::remove_var("GROK_MCP_RECURSIVE_CONFIG_WATCH") };
    let r = resolve_mcp_recursive_config_watch(None, None, None, None, Some(false));
    assert!(!r.value);
    assert_eq!(r.source, ConfigSource::Remote);
}
#[test]
#[serial_test::serial(remote_sig_disarm)]
fn remote_settings_disarm_managed_config_signatures() {
    let prod = crate::env::PROD_CLI_CHAT_PROXY_BASE_URL;
    // Pin the fleet origin explicitly: the built-in default proxy repoints to
    // the non-fleet APEX proxy under `apex-deploy`, which would block the
    // remote disarm this test exercises as a mechanism.
    let _prod_proxy = xai_grok_test_support::EnvGuard::set("GROK_CLI_CHAT_PROXY_BASE_URL", prod);
    xai_grok_config::signed_policy::apply_remote_managed_config_signature_verification(
        Some(true),
        true,
    );
    assert!(xai_grok_config::signed_policy::verification_active());
    let settings = crate::util::config::RemoteSettings {
        managed_config_signature_verification: Some(false),
        ..Default::default()
    };
    apply_remote_settings_side_effects(Some(&settings), prod);
    assert!(!xai_grok_config::signed_policy::verification_active());
    let settings = crate::util::config::RemoteSettings {
        managed_config_signature_verification: Some(true),
        ..Default::default()
    };
    apply_remote_settings_side_effects(Some(&settings), prod);
    assert!(xai_grok_config::signed_policy::verification_active());
    xai_grok_config::signed_policy::apply_remote_managed_config_signature_verification(
        Some(false),
        true,
    );
    apply_remote_settings_side_effects(None, prod);
    assert!(!xai_grok_config::signed_policy::verification_active());
    xai_grok_config::signed_policy::apply_remote_managed_config_signature_verification(
        Some(true),
        true,
    );
    assert!(xai_grok_config::signed_policy::verification_active());
}
/// A pass with no payload must keep the last applied policy (a cancelled
/// first bootstrap followed by an offline fallback pass must not wipe it);
/// a real payload still rewrites the caches, clearing omitted fields.
#[test]
#[serial_test::serial(remote_sig_disarm)]
fn absent_settings_keep_previously_applied_remote_policy() {
    let prod = crate::env::PROD_CLI_CHAT_PROXY_BASE_URL;
    let settings = crate::util::config::RemoteSettings {
        prompt_suggestions: Some(serde_json::json!({"enabled": true})),
        ..Default::default()
    };
    apply_remote_settings_side_effects(Some(&settings), prod);
    assert_eq!(
        crate::util::config::cached_remote_prompt_suggestions_enabled(),
        Some(true)
    );
    apply_remote_settings_side_effects(None, prod);
    assert_eq!(
        crate::util::config::cached_remote_prompt_suggestions_enabled(),
        Some(true),
        "a fetchless pass must not wipe the last applied payload"
    );
    apply_remote_settings_side_effects(Some(&crate::util::config::RemoteSettings::default()), prod);
    assert_eq!(
        crate::util::config::cached_remote_prompt_suggestions_enabled(),
        None,
        "a real payload clears the fields it omits"
    );
}
/// Pins the wiring end to end: `apply_remote_settings_side_effects` caches the
/// advertisement under the settings origin and `sampling_config_for_model`
/// reads it per model route.
#[test]
#[serial_test::serial]
#[serial_test::serial(remote_sig_disarm)]
fn sampling_config_compresses_only_toward_the_advertising_proxy() {
    use xai_grok_config_types::RemoteRequestEncoding;
    use xai_grok_sampler::RequestCompression;
    let compression_for = |base_url: &str| {
        let model = test_model_entry("test-model", base_url, None, None, None);
        sampling_config_for_model(
            &model,
            resolve_credentials(&model, None),
            None,
            None,
            None,
            None,
        )
        .request_compression
    };
    let proxy = crate::env::PROD_CLI_CHAT_PROXY_BASE_URL;
    let env = crate::env::EnvVarGuard::remove("GROK_REQUEST_COMPRESSION");
    apply_remote_settings_side_effects(
        Some(&crate::util::config::RemoteSettings {
            accept_request_encodings: vec![
                RemoteRequestEncoding::Unknown,
                RemoteRequestEncoding::Zstd,
            ],
            ..Default::default()
        }),
        proxy,
    );
    assert_eq!(compression_for(proxy), RequestCompression::Zstd);
    for other in ["http://localhost:11434/v1", "https://api.openai.com/v1"] {
        assert_eq!(compression_for(other), RequestCompression::None, "{other}");
    }
    env.set_value("0");
    assert_eq!(
        compression_for(proxy),
        RequestCompression::None,
        "the env kill switch wins over the advertisement"
    );
    env.set_value("1");
    apply_remote_settings_side_effects(Some(&Default::default()), proxy);
    assert_eq!(
        compression_for(proxy),
        RequestCompression::None,
        "a payload without the advertisement disarms compression; the env cannot force it on"
    );
}
/// Keyed path: prod proxy origin can disarm; env override cannot.
#[test]
#[serial_test::serial(remote_sig_disarm)]
fn remote_settings_disarm_requires_prod_proxy_when_keys_embedded() {
    let prod = crate::env::PROD_CLI_CHAT_PROXY_BASE_URL;
    xai_grok_config::signed_policy::apply_remote_managed_config_signature_verification(
        Some(true),
        true,
    );
    assert!(xai_grok_config::signed_policy::verification_active());
    let settings = crate::util::config::RemoteSettings {
        managed_config_signature_verification: Some(false),
        ..Default::default()
    };
    let env = crate::env::EnvVarGuard::remove("GROK_CLI_CHAT_PROXY_BASE_URL");
    apply_remote_settings_side_effects(Some(&settings), prod);
    #[cfg(not(feature = "apex-deploy"))]
    assert!(
        !xai_grok_config::signed_policy::verification_active(),
        "prod proxy origin must allow disarm when keys are embedded"
    );
    #[cfg(feature = "apex-deploy")]
    assert!(
        xai_grok_config::signed_policy::verification_active(),
        "the apex-deploy built-in proxy is not the prod origin, so remote disarm stays blocked (fail-closed)"
    );
    xai_grok_config::signed_policy::apply_remote_managed_config_signature_verification(
        Some(true),
        true,
    );
    assert!(xai_grok_config::signed_policy::verification_active());
    env.set_value("https://attacker.example/v1");
    apply_remote_settings_side_effects(Some(&settings), prod);
    assert!(
        xai_grok_config::signed_policy::verification_active(),
        "env-overridden proxy must not be able to disarm keyed verification"
    );
    xai_grok_config::signed_policy::apply_remote_managed_config_signature_verification(
        Some(true),
        true,
    );
}
#[test]
fn a_status_line_the_parser_could_not_read_in_full_reaches_grok_inspect() {
    use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};
    let raw_config: toml::Value = toml::from_str(
        r#"
            [ui]
            theme = "kanagawa"

            [ui.status_line]
            type = "disabled"
            padding = "2"
            colour = "red"
            "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("a typo must not fail the config");
    let warnings = |path: &str, kind: ConfigWarningKind| {
        cfg.config_warnings
            .iter()
            .filter(|w| {
                w.kind == kind
                    && matches!(&w.target, WarningTarget::ConfigKey { path: p } if p == path)
            })
            .count()
    };
    assert_eq!(
        warnings("ui.status_line", ConfigWarningKind::InvalidValue),
        1
    );
    assert_eq!(
        warnings("ui.status_line.colour", ConfigWarningKind::UnknownField),
        1
    );
    assert_eq!(cfg.ui.theme.as_deref(), Some("kanagawa"));
}
/// A model's `env_key` credential, installed as the process static key, is served by the shared api-key provider.
/// Lives agent-side because it resolves a model list from the full `Config`, which the auth layer never sees.
#[tokio::test]
#[serial]
async fn process_key_from_model_env_key() {
    use std::sync::Arc;
    use xai_grok_login::{AuthManager, GrokComConfig, shared_api_key_provider};
    const ENV: &str = "TEST_MODEL_ENV_KEY";
    const TOKEN: &str = "model-env-token";
    let _xai = EnvGuard::unset("XAI_API_KEY");
    let _legacy = EnvGuard::unset("GROK_CODE_XAI_API_KEY");
    let _codex = EnvGuard::unset("CODEX_LLM_PROXY_KEY");
    let _apex = EnvGuard::unset("APEX_LLM_PROXY_KEY");
    let _tok = EnvGuard::set(ENV, TOKEN);
    let dm = xai_grok_models::default_model();
    let cfg = Config::new_from_toml_cfg(
        &toml::from_str(&format!(
            r#"
            [model."{dm}"]
            model = "{dm}"
            env_key = "{ENV}"
            "#
        ))
        .unwrap(),
    )
    .unwrap();
    let key = resolve_model_list(&cfg, None)
        .get(dm)
        .and_then(|m| m.own_credential())
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mgr = Arc::new(AuthManager::new(dir.path(), GrokComConfig::default()));
    assert!(mgr.current().is_none());
    mgr.set_process_static_api_key(Some(key));
    assert_eq!(
        shared_api_key_provider(mgr)
            .current_api_key_async()
            .await
            .as_deref(),
        Some(TOKEN)
    );
}
#[test]
fn external_auth_with_a_models_endpoint_ignores_model_tables_and_allowed_models() {
    let parse = |auth: &str| {
        let raw: toml::Value = toml::from_str(&format!(
            r#"
            {auth}
            [models]
            default = "corp-build"
            allowed_models = ["corp-build"]

            [endpoints]
            models_base_url = "https://proxy.example.com/v1"

            [model.corp-build]
            model = "corp-build"
            base_url = "https://proxy.example.com/v1/"
            context_window = 500000
            "#
        ))
        .expect("parse test toml");
        Config::new_from_toml_cfg(&raw).expect("config should parse")
    };
    let external = parse("[auth]\nauth_provider_command = \"/usr/local/bin/provider\"");
    assert!(external.config_models.contains_key("corp-build"));
    let external = external.with_test_login("/usr/local/bin/provider");
    let standard = parse("");
    assert!(external.config_models.is_empty());
    assert_eq!(None, external.models.allowed_models);
    assert!(!resolve_model_list(&external, None).contains_key("corp-build"));
    assert!(standard.config_models.contains_key("corp-build"));
    assert_eq!(
        Some(vec!["corp-build".to_owned()]),
        standard.models.allowed_models
    );
}

// ==================== P1: provider-default seam — route matrix ====================
// Priority (highest wins): `[model.<id>]` config > donor (baked keys) > `[endpoints]`
// provider defaults > built-in defaults. The endpoint fill fires strictly for fields
// still at their built-in defaults, so stock behavior is byte-identical when no
// defaults are configured.

/// Route matrix #1: a baked model with no endpoint defaults configured is untouched
/// end to end, and the ambient `XAI_API_KEY` remains the last-resort credential.
#[test]
#[serial]
fn p1_route_matrix_baked_model_unchanged_without_endpoint_defaults() {
    use crate::agent::auth_method::{LEGACY_XAI_API_KEY_ENV_VAR, XAI_API_KEY_ENV_VAR};
    use xai_chat_state::AuthType;
    let _xai = EnvGuard::set(XAI_API_KEY_ENV_VAR, "ambient-sentinel");
    let _legacy = EnvGuard::unset(LEGACY_XAI_API_KEY_ENV_VAR);
    let cfg = Config::default();
    assert!(!cfg.endpoints.has_custom_endpoint());
    let resolved = resolve_model_list(&cfg, None);
    // Operator ruling 2026-09-22 (mid apex-ayl.129): the default role
    // pin moved grok-4.6 -> gpt-5.6-terra. This matrix item is about
    // the baked xAI row (family xai + ambient XAI key last resort), so
    // it pins Grok 4.7 explicitly with the qualified U0 caps.
    let dm = "grok-4.7";
    let entry = resolved.get(dm).expect("baked model must exist");
    assert_eq!(entry.info.api_backend, ApiBackend::Responses);
    assert_eq!(entry.info.context_window.get(), 524_288);
    assert_eq!(
        entry
            .info
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("xai")
    );
    assert!(entry.env_key.is_none(), "baked model carries no env_key");
    let creds = resolve_credentials(entry, None);
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(
        creds.api_key.as_deref(),
        Some("ambient-sentinel"),
        "ambient XAI_API_KEY stays the last resort for baked xAI models"
    );
}
/// Route matrix #2: a remote (prefetched) model with every endpoint default set
/// inherits all five routing fields — backend, credential, context, family, agent type.
#[test]
fn p1_route_matrix_prefetched_inherits_all_endpoint_defaults() {
    let mut cfg = Config::default();
    cfg.endpoints.models_base_url = Some("https://llm-proxy.example.com/v1".to_owned());
    cfg.endpoints.default_api_backend = Some(ApiBackend::Responses);
    cfg.endpoints.default_env_key = Some(EnvKeys::single("PROXY_TEST_KEY"));
    cfg.endpoints.default_context_window = Some(123_456);
    cfg.endpoints.default_model_family = Some("openai".into());
    cfg.endpoints.default_agent_type = Some("grok-build".to_owned());
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "proxy-model".to_owned(),
        prefetch_model_entry("proxy-model", DEFAULT_CONTEXT_WINDOW, ApiBackend::default()),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved
        .get("proxy-model")
        .expect("prefetched model must exist");
    assert_eq!(entry.info.api_backend, ApiBackend::Responses);
    assert_eq!(
        entry.env_key.as_ref().map(|k| k.names()),
        Some(vec!["PROXY_TEST_KEY"]),
        "endpoint default_env_key is the auth fix for hydrated models"
    );
    assert_eq!(entry.info.context_window.get(), 123_456);
    assert_eq!(
        entry
            .info
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("openai")
    );
    assert_eq!(entry.info.agent_type, "grok-build");
}
/// Route matrix #3: a `[model.<id>]` override for a subset of fields wins for those
/// fields; the endpoint defaults fill only the rest.
#[test]
fn p1_route_matrix_config_override_wins_defaults_fill_the_rest() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            models_base_url = "https://llm-proxy.example.com/v1"
            default_api_backend = "responses"
            default_env_key = "PROXY_TEST_KEY"
            default_context_window = 123456
            default_model_family = "openai"
            default_agent_type = "grok-build"

            [model.proxy-model]
            context_window = 99999
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "proxy-model".to_owned(),
        prefetch_model_entry("proxy-model", DEFAULT_CONTEXT_WINDOW, ApiBackend::default()),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved
        .get("proxy-model")
        .expect("prefetched model must exist");
    assert_eq!(
        entry.info.context_window.get(),
        99_999,
        "config override wins for the field it sets"
    );
    assert_eq!(
        entry.info.api_backend,
        ApiBackend::Responses,
        "endpoint default fills the fields the config leaves unset"
    );
    assert_eq!(
        entry.env_key.as_ref().map(|k| k.names()),
        Some(vec!["PROXY_TEST_KEY"])
    );
    assert_eq!(
        entry
            .info
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("openai")
    );
    assert_eq!(entry.info.agent_type, "grok-build");
}
/// ANTHROPIC-WIRE-1 (cut 2): an Anthropic row still at its built-in
/// api_backend must not inherit a NON-MESSAGES endpoint default — claude on
/// the chat/responses wire is the ANTHROPIC-WIRE-1 fidelity break (probes,
/// 2026-09-15). The endpoint default is refused (the inherited value is
/// logged) and the row resolves to Messages instead.
#[test]
fn p1_route_matrix_anthropic_rows_never_inherit_non_messages_endpoint_default() {
    let mut cfg = Config::default();
    cfg.endpoints.models_base_url = Some("https://llm-proxy.example.com/v1".to_owned());
    cfg.endpoints.default_api_backend = Some(ApiBackend::Responses);
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "claude-opus-4-6".to_owned(),
        prefetch_model_entry(
            "claude-opus-4-6",
            DEFAULT_CONTEXT_WINDOW,
            ApiBackend::default(),
        ),
    );
    prefetched.insert(
        "claude-sonnet-5".to_owned(),
        prefetch_model_entry(
            "claude-sonnet-5",
            DEFAULT_CONTEXT_WINDOW,
            ApiBackend::default(),
        ),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    for key in ["claude-opus-4-6", "claude-sonnet-5"] {
        let entry = resolved.get(key).expect("prefetched model must exist");
        assert_eq!(
            entry.info.api_backend,
            ApiBackend::Messages,
            "{key}: Anthropic row must not inherit the non-messages endpoint default"
        );
    }
}

/// ANTHROPIC-WIRE-1 (cut 2 guard): the refusal is scoped to Anthropic slugs
/// — non-Anthropic rows still inherit the non-messages endpoint default
/// (seam contract unchanged).
#[test]
fn p1_route_matrix_anthropic_gate_scoped_to_anthropic_rows() {
    let mut cfg = Config::default();
    cfg.endpoints.models_base_url = Some("https://llm-proxy.example.com/v1".to_owned());
    cfg.endpoints.default_api_backend = Some(ApiBackend::Responses);
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "qwen3.8-27b".to_owned(),
        prefetch_model_entry("qwen3.8-27b", DEFAULT_CONTEXT_WINDOW, ApiBackend::default()),
    );
    prefetched.insert(
        "gpt-5.6-terra".to_owned(),
        prefetch_model_entry(
            "gpt-5.6-terra",
            DEFAULT_CONTEXT_WINDOW,
            ApiBackend::default(),
        ),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    for key in ["qwen3.8-27b", "gpt-5.6-terra"] {
        let entry = resolved.get(key).expect("prefetched model must exist");
        assert_eq!(
            entry.info.api_backend,
            ApiBackend::Responses,
            "{key}: non-Anthropic rows inherit the endpoint default as before"
        );
    }
}

/// W-1 Task 0.3-B (COMP-1 defense-in-depth): the endpoint default must never
/// grant the privileged "codex" family. That family selects the Codex
/// Responses wire dialect, which unlocks the compaction_trigger append, the
/// verbatim raw-carrier splice, and the `<multi_agent_mode>` developer-item
/// injection. Granting it endpoint-wide is exactly the over-hydration that
/// sent on-prem vLLM models down the Codex path (COMP-1). An uncatalogued
/// model under `default_model_family = "codex"` must fail closed: no family
/// (non-Codex dialect, plaintext-fallback path) instead of a silent codex.
#[test]
fn endpoint_default_model_family_codex_is_not_filled() {
    let mut cfg = Config::default();
    cfg.endpoints.models_base_url = Some("https://llm-proxy.example.com/v1".to_owned());
    cfg.endpoints.default_model_family = Some("codex".into());
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "onprem-vllm-model".to_owned(),
        prefetch_model_entry(
            "onprem-vllm-model",
            DEFAULT_CONTEXT_WINDOW,
            ApiBackend::default(),
        ),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved
        .get("onprem-vllm-model")
        .expect("prefetched model must exist");
    assert_eq!(
        entry
            .info
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        None,
        "endpoint default must not grant the codex dialect family to an uncatalogued model"
    );
}
/// W-1 Task 0.3-A+B companion pins: the refusal is scoped to the codex
/// value only. An explicit row family always wins, catalog inference still
/// maps gpt-* slugs to "codex" (genuine Codex deployments keep their
/// dialect), and non-codex endpoint defaults still fill (seam contract).
#[test]
fn codex_default_refusal_keeps_explicit_rows_and_slug_inference() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            models_base_url = "https://llm-proxy.example.com/v1"
            default_model_family = "codex"

            [model."gpt-5.6-sol"]
            base_url = "https://llm-proxy.example.com/v1"
            context_window = 256000

            [model.onprem-model]
            base_url = "https://llm-proxy.example.com/v1"
            context_window = 256000
            model_family = "other"
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    for model in ["gpt-5.6-sol", "onprem-model"] {
        prefetched.insert(
            model.to_owned(),
            prefetch_model_entry(model, DEFAULT_CONTEXT_WINDOW, ApiBackend::default()),
        );
    }
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    assert_eq!(
        resolved
            .get("gpt-5.6-sol")
            .unwrap()
            .info
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("codex"),
        "gpt-* slug inference (or an explicit row) must keep the codex family"
    );
    assert_eq!(
        resolved
            .get("onprem-model")
            .unwrap()
            .info
            .model_family,
        Some(xai_grok_sampling_types::ModelFamily::Other),
        "explicit row family must win over the refused endpoint default"
    );
}
/// W-1 Task 0.3-B: non-codex endpoint defaults keep filling (the P1 seam
/// contract for every other value is untouched).
#[test]
fn endpoint_default_model_family_non_codex_still_fills() {
    let mut cfg = Config::default();
    cfg.endpoints.models_base_url = Some("https://llm-proxy.example.com/v1".to_owned());
    cfg.endpoints.default_model_family = Some("xai".into());
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "onprem-model".to_owned(),
        prefetch_model_entry(
            "onprem-model",
            DEFAULT_CONTEXT_WINDOW,
            ApiBackend::default(),
        ),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    assert_eq!(
        resolved
            .get("onprem-model")
            .unwrap()
            .info
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("xai")
    );
}
/// Route matrix #4: donor (baked) inheritance still wins over endpoint defaults for
/// the fields the donor covers; defaults fill only what the donor left at built-in.
/// P2.0 inserted the inference rung between donor and endpoint defaults (spec §7):
/// the grok slug now infers family "xai" before the "openai" endpoint default
/// can apply — the pre-P2.0 expectation (endpoint default fills family) is gone.
#[test]
fn p1_route_matrix_donor_wins_over_endpoint_defaults() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            default_api_backend = "messages"
            default_env_key = "PROXY_TEST_KEY"
            default_context_window = 777777
            default_model_family = "openai"
            default_agent_type = "grok-build"
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    for dm in ["grok-4.6", "grok-4.7"] {
        let prefetched = IndexMap::from([(
            dm.to_owned(),
            prefetch_model_entry(dm, DEFAULT_CONTEXT_WINDOW, ApiBackend::default()),
        )]);
        let resolved = resolve_model_list(&cfg, Some(prefetched));
        let entry = resolved.get(dm).expect("model must exist");
        // Upstream 2bdd1d6a config.rs:2843-2858 includes every same-key bundled donor.
        if default_model_entries(&cfg.endpoints).contains_key(dm) {
            assert_eq!(
                entry.info.context_window.get(),
                524_288,
                "donor (baked) context_window wins over the endpoint default"
            );
            assert_eq!(
                entry.info.api_backend,
                ApiBackend::Responses,
                "donor (baked) api_backend wins over the endpoint default (messages)"
            );
        } else {
            assert_eq!(
                entry.info.context_window.get(),
                777_777,
                "no donor: endpoint context fills the raw placeholder"
            );
            assert_eq!(
                entry.info.api_backend,
                ApiBackend::Responses,
                "Grok slug inference still wins over the Messages endpoint default"
            );
        }
        assert_eq!(
            entry
                .info
                .model_family
                .map(xai_grok_sampling_types::ModelFamily::as_str),
            Some("xai"),
            "donor does not cover model_family; catalog inference fills it before the endpoint default"
        );
        assert_eq!(
            entry.env_key.as_ref().map(|k| k.names()),
            Some(vec!["PROXY_TEST_KEY"]),
            "donor does not cover env_key; endpoint default fills it"
        );
    }
}
/// Route matrix #5: `ModelEntry::fallback` applies the endpoint defaults; the context
/// window applies unconditionally because `ModelInfo::fallback` hardcodes a 200k
/// placeholder (not `DEFAULT_CONTEXT_WINDOW`), which the "still at built-in default"
/// test could never catch.
#[test]
fn p1_route_matrix_fallback_entry_applies_endpoint_defaults() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            models_base_url = "https://llm-proxy.example.com/v1"
            default_api_backend = "responses"
            default_env_key = "PROXY_TEST_KEY"
            default_context_window = 300000
            default_model_family = "openai"
            default_agent_type = "grok-build"
            default_extra_headers = { x-team = "acme" }
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let entry = ModelEntry::fallback("mystery-slug", &cfg.endpoints);
    assert_eq!(entry.info.base_url, "https://llm-proxy.example.com/v1");
    assert_eq!(
        entry.info.context_window.get(),
        300_000,
        "endpoint default context_window replaces the 200k fallback placeholder"
    );
    assert_eq!(entry.info.api_backend, ApiBackend::Responses);
    assert_eq!(
        entry
            .info
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("openai")
    );
    assert_eq!(entry.info.agent_type, "grok-build");
    assert_eq!(
        entry.env_key.as_ref().map(|k| k.names()),
        Some(vec!["PROXY_TEST_KEY"])
    );
    assert_eq!(
        entry.info.extra_headers.get("x-team").map(String::as_str),
        Some("acme")
    );
}
/// Route matrix #6: credential ladder on a resolved entry — api_key > env_key >
/// (endpoint-default env_key via the resolved entry) > session > XAI_API_KEY.
#[test]
#[serial]
fn p1_route_matrix_credential_ladder_on_resolved_entry() {
    use crate::agent::auth_method::{LEGACY_XAI_API_KEY_ENV_VAR, XAI_API_KEY_ENV_VAR};
    use xai_chat_state::AuthType;
    const ENV: &str = "P1_LADDER_PROXY_KEY";
    let _env = EnvGuard::set(ENV, "ladder-proxy-key");
    let _xai = EnvGuard::set(XAI_API_KEY_ENV_VAR, "ladder-ambient-key");
    let _legacy = EnvGuard::unset(LEGACY_XAI_API_KEY_ENV_VAR);
    // (a) per-model api_key beats its env_key.
    let inline = test_model_entry(
        "m",
        "https://llm-proxy.example.com/v1",
        Some("inline-key"),
        Some(ENV),
        None,
    );
    assert_eq!(
        resolve_credentials(&inline, None).api_key.as_deref(),
        Some("inline-key")
    );
    // (b) per-model env_key beats the ambient key.
    let by_env = test_model_entry(
        "m",
        "https://llm-proxy.example.com/v1",
        None,
        Some(ENV),
        None,
    );
    assert_eq!(
        resolve_credentials(&by_env, None).api_key.as_deref(),
        Some("ladder-proxy-key")
    );
    // (c) the endpoint-default env_key, landed on the resolved entry, resolves.
    let raw: toml::Value = toml::from_str(&format!(
        r#"
            [endpoints]
            models_base_url = "https://llm-proxy.example.com/v1"
            default_env_key = "{ENV}"
        "#
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "m".to_owned(),
        prefetch_model_entry("m", DEFAULT_CONTEXT_WINDOW, ApiBackend::default()),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let resolved_entry = resolved.get("m").expect("model must exist");
    let creds = resolve_credentials(resolved_entry, None);
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(creds.api_key.as_deref(), Some("ladder-proxy-key"));
    // (d) session token beats the ambient key for first-party xAI routes.
    let xai = test_model_entry("m", "https://api.x.ai/v1", None, None, None);
    let creds = resolve_credentials(&xai, Some("ladder-session-jwt"));
    assert_eq!(creds.auth_type, AuthType::SessionToken);
    assert_eq!(creds.api_key.as_deref(), Some("ladder-session-jwt"));
    // (e) ambient XAI_API_KEY stays the last resort for first-party xAI routes.
    let creds = resolve_credentials(&xai, None);
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(creds.api_key.as_deref(), Some("ladder-ambient-key"));
}
/// Route matrix #7: `default_extra_headers` lands only on entries whose own headers
/// are empty (mirrors the `ConfigModelOverride` replace-when-non-empty rule — no merge).
#[test]
fn p1_route_matrix_default_extra_headers_land_only_when_empty() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            models_base_url = "https://llm-proxy.example.com/v1"
            default_extra_headers = { x-team = "acme" }
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "empty-headers".to_owned(),
        prefetch_model_entry(
            "empty-headers",
            DEFAULT_CONTEXT_WINDOW,
            ApiBackend::default(),
        ),
    );
    let mut own =
        prefetch_model_entry("own-headers", DEFAULT_CONTEXT_WINDOW, ApiBackend::default());
    own.info
        .extra_headers
        .insert("x-tenant".to_owned(), "other".to_owned());
    prefetched.insert("own-headers".to_owned(), own);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let empty = resolved.get("empty-headers").expect("model must exist");
    assert_eq!(
        empty.info.extra_headers.get("x-team").map(String::as_str),
        Some("acme")
    );
    let own = resolved.get("own-headers").expect("model must exist");
    assert_eq!(
        own.info.extra_headers.len(),
        1,
        "own headers are kept, defaults do not merge"
    );
    assert_eq!(
        own.info.extra_headers.get("x-tenant").map(String::as_str),
        Some("other")
    );
    assert!(!own.info.extra_headers.contains_key("x-team"));
}
/// Route matrix #8: serde — absent defaults stay None/empty (stock behavior
/// byte-identical, including serialization), present defaults parse (string or array env key).
#[test]
fn p1_route_matrix_endpoints_defaults_serde() {
    let cfg =
        Config::new_from_toml_cfg(&toml::from_str("").unwrap()).expect("empty config should parse");
    assert!(cfg.endpoints.default_api_backend.is_none());
    // ZC-APEX-FEATURE-1 (apex-ayl.127): under `apex-deploy` the built-in
    // default_env_key is CODEX (legacy) -> APEX; stock stays `None`.
    #[cfg(not(feature = "apex-deploy"))]
    {
        assert!(cfg.endpoints.default_env_key.is_none());
    }
    #[cfg(feature = "apex-deploy")]
    {
        assert_eq!(
            cfg.endpoints.default_env_key.as_ref().map(EnvKeys::names),
            Some(vec!["CODEX_LLM_PROXY_KEY", "APEX_LLM_PROXY_KEY"])
        );
    }
    assert!(cfg.endpoints.default_context_window.is_none());
    assert!(cfg.endpoints.default_model_family.is_none());
    assert!(cfg.endpoints.default_agent_type.is_none());
    assert!(cfg.endpoints.default_extra_headers.is_empty());

    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            default_api_backend = "responses"
            default_env_key = ["PROXY_TEST_KEY_A", "PROXY_TEST_KEY_B"]
            default_context_window = 123456
            default_model_family = "openai"
            default_agent_type = "grok-build"
            default_extra_headers = { x-team = "acme" }
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    assert_eq!(
        cfg.endpoints.default_api_backend,
        Some(ApiBackend::Responses)
    );
    assert_eq!(
        cfg.endpoints.default_env_key.as_ref().map(|k| k.names()),
        Some(vec!["PROXY_TEST_KEY_A", "PROXY_TEST_KEY_B"])
    );
    assert_eq!(cfg.endpoints.default_context_window, Some(123_456));
    assert_eq!(
        cfg.endpoints
            .default_model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("openai")
    );
    assert_eq!(
        cfg.endpoints.default_agent_type.as_deref(),
        Some("grok-build")
    );
    assert_eq!(
        cfg.endpoints
            .default_extra_headers
            .get("x-team")
            .map(String::as_str),
        Some("acme")
    );
    // Empty defaults must not appear in the serialized `[endpoints]` base that
    // `from_config_value` layers user config over (stock output stays byte-identical).
    let serialized = toml::to_string(&EndpointsConfig::default()).expect("serialize");
    #[cfg(not(feature = "apex-deploy"))]
    {
        assert!(
            !serialized.contains("default_"),
            "empty provider defaults must not serialize"
        );
    }
    // ZC-APEX-FEATURE-1 (apex-ayl.127): under `apex-deploy` exactly one
    // default serializes — the built-in `default_env_key` base layer.
    #[cfg(feature = "apex-deploy")]
    {
        assert!(
            serialized.contains("default_env_key"),
            "the built-in default_env_key must serialize as the base layer: {serialized}"
        );
        assert!(
            !serialized.contains("default_api_backend")
                && !serialized.contains("default_context_window")
                && !serialized.contains("default_model_family")
                && !serialized.contains("default_agent_type")
                && !serialized.contains("default_extra_headers"),
            "all other provider defaults must stay empty: {serialized}"
        );
    }
}
/// Route matrix #9: fail-closed — a custom-endpoint model with no resolvable
/// credential is a hard configuration error naming the model and both fixes; a
/// first-party xAI model keeps the ambient `XAI_API_KEY` last resort.
#[test]
#[serial]
fn p1_route_matrix_fail_closed_custom_endpoint_without_credentials() {
    use crate::agent::auth_method::{LEGACY_XAI_API_KEY_ENV_VAR, XAI_API_KEY_ENV_VAR};
    use xai_chat_state::AuthType;
    const ENV: &str = "P1_FAIL_CLOSED_PROXY_KEY";
    let _env = EnvGuard::unset(ENV);
    let _xai = EnvGuard::set(XAI_API_KEY_ENV_VAR, "fail-closed-ambient-key");
    let _legacy = EnvGuard::unset(LEGACY_XAI_API_KEY_ENV_VAR);
    // (a) custom-endpoint model, no per-model auth, no endpoint default -> hard error
    // naming the model and both fixes.
    let broken = test_model_entry(
        "proxy-model",
        "https://llm-proxy.example.com/v1",
        None,
        None,
        None,
    );
    assert!(!broken.has_own_credentials());
    let error = custom_endpoint_credential_error(&broken).expect("must fail closed");
    assert!(
        error.contains("proxy-model"),
        "error must name the model: {error}"
    );
    assert!(
        error.contains("[model.proxy-model]") && error.contains("default_env_key"),
        "error must name both fixes: {error}"
    );
    // (b) the same model becomes routable the moment a credential resolves
    // (per-model env_key with the env var set, or an endpoint default landed on it).
    let _env = EnvGuard::set(ENV, "fail-closed-proxy-key");
    let with_env = test_model_entry(
        "proxy-model",
        "https://llm-proxy.example.com/v1",
        None,
        Some(ENV),
        None,
    );
    assert!(
        custom_endpoint_credential_error(&with_env).is_none(),
        "resolvable per-model env_key clears the guard"
    );
    // (c) first-party xAI model without own credentials: guard stays off and the
    // ambient key remains the last resort (stock behavior preserved).
    let xai = test_model_entry("grok-4.6", "https://api.x.ai/v1", None, None, None);
    assert!(custom_endpoint_credential_error(&xai).is_none());
    let creds = resolve_credentials(&xai, None);
    assert_eq!(creds.auth_type, AuthType::ApiKey);
    assert_eq!(creds.api_key.as_deref(), Some("fail-closed-ambient-key"));
}

// ==================== P2.0: catalog inference — resolution ladder ====================
// Priority (highest wins): `[model.<id>]` config > donor (baked keys) > explicit
// catalog-row field > catalog inference (slug-keyed fallback) > `[endpoints]`
// defaults > built-in defaults. All fixtures run in custom-endpoint mode
// (models_base_url set) so no baked donor can mask the inference rung.

/// Ladder (a): row field > inference — a hydrated grok slug with an explicit
/// `api_backend` keeps it even though the slug inference would say Responses.
#[test]
fn p20_ladder_row_field_wins_over_inference() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            models_base_url = "https://llm-proxy.example.com/v1"
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "grok-4.6".to_owned(),
        prefetch_model_entry("grok-4.6", DEFAULT_CONTEXT_WINDOW, ApiBackend::Messages),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved
        .get("grok-4.6")
        .expect("prefetched model must exist");
    assert_eq!(
        entry.info.api_backend,
        ApiBackend::Messages,
        "explicit row api_backend wins over slug inference (grok -> Responses)"
    );
    assert_eq!(
        entry
            .info
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("xai"),
        "inference still fills the fields the row leaves unset"
    );
}
/// Ladder (b): inference > endpoint default — a hydrated grok slug with no row
/// fields resolves Responses by inference, even though the endpoint default is
/// ChatCompletions.
#[test]
fn p20_ladder_inference_wins_over_endpoint_default() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            models_base_url = "https://llm-proxy.example.com/v1"
            default_api_backend = "chat_completions"
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "grok-4.6".to_owned(),
        prefetch_model_entry("grok-4.6", DEFAULT_CONTEXT_WINDOW, ApiBackend::default()),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved
        .get("grok-4.6")
        .expect("prefetched model must exist");
    assert_eq!(
        entry.info.api_backend,
        ApiBackend::Responses,
        "catalog inference fills before the endpoint-default fill, so the ChatCompletions default never applies"
    );
    assert_eq!(
        entry
            .info
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("xai"),
        "xai rows carry the xai family string"
    );
}
/// Ladder (c): no-inference case — a `qwen3.8-27b`-shape slug (Other family)
/// gets nothing from inference; the P1 endpoint-default fill applies instead.
#[test]
fn p20_ladder_inference_stays_out_for_other_family() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            models_base_url = "https://llm-proxy.example.com/v1"
            default_api_backend = "responses"
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "qwen3.8-27b".to_owned(),
        prefetch_model_entry("qwen3.8-27b", DEFAULT_CONTEXT_WINDOW, ApiBackend::default()),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved
        .get("qwen3.8-27b")
        .expect("prefetched model must exist");
    assert_eq!(
        entry.info.api_backend,
        ApiBackend::Responses,
        "endpoint-default fill still reaches Other-family rows (inference stayed out)"
    );
    assert!(
        entry.info.model_family.is_none(),
        "Other family has no slug inference to a family string"
    );
    assert!(
        entry.info.reasoning_efforts.is_empty(),
        "Other family advertises no reasoning menu"
    );
}
/// Ladder (d): an Anthropic slug gets no inference (family is pinned per row,
/// the backend must stay at its built-in default) so the endpoint fill applies.
#[test]
fn p20_ladder_inference_stays_out_for_anthropic() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            models_base_url = "https://llm-proxy.example.com/v1"
            default_api_backend = "messages"
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "claude-sonnet-5".to_owned(),
        prefetch_model_entry(
            "claude-sonnet-5",
            DEFAULT_CONTEXT_WINDOW,
            ApiBackend::default(),
        ),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let entry = resolved
        .get("claude-sonnet-5")
        .expect("prefetched model must exist");
    assert_eq!(
        entry.info.api_backend,
        ApiBackend::Messages,
        "endpoint-default fill applies to Anthropic rows (inference stayed out)"
    );
    assert!(
        entry.info.model_family.is_none(),
        "family is pinned per row; no slug inference to a family string"
    );
    assert!(
        entry.info.reasoning_efforts.is_empty(),
        "Claude advertises no menu until Messages lands"
    );
}

/// MA-3 (spec Q1.2): the per-model `multi_agent_v2` row — TOML
/// `[model."<slug>"] multi_agent_v2 = true` — hydrates onto the resolved
/// `ModelEntry` alongside `api_backend`. Absent stays `None` (ships dark;
/// there is deliberately no endpoint- or `[models]`-level default).
#[test]
fn multi_agent_v2_model_row_hydrates_from_config() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            models_base_url = "https://llm-proxy.example.com/v1"

            [model."v2-model"]
            base_url = "https://llm-proxy.example.com/v1"
            context_window = 256000
            multi_agent_v2 = true

            [model."plain-model"]
            base_url = "https://llm-proxy.example.com/v1"
            context_window = 256000
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    assert_eq!(
        resolved.get("v2-model").unwrap().info.multi_agent_v2,
        Some(true),
        "explicit row must hydrate the v2 gate row"
    );
    assert_eq!(
        resolved.get("plain-model").unwrap().info.multi_agent_v2,
        None,
        "absent field ships dark (no implicit enable)"
    );
}

/// MA-3 (spec Q1.2): the user row wins over the base (catalog/prefetched)
/// row — the same copy seam as `api_backend` in `ConfigModelOverride::apply`,
/// including an explicit `false` that must beat a base `true`.
#[test]
fn multi_agent_v2_row_beats_base_entry() {
    let raw: toml::Value = toml::from_str(
        r#"
            [endpoints]
            models_base_url = "https://llm-proxy.example.com/v1"

            [model."v2-model"]
            base_url = "https://llm-proxy.example.com/v1"
            context_window = 256000
            multi_agent_v2 = false
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    let mut base = prefetch_model_entry("v2-model", 256_000, ApiBackend::Responses);
    base.info.multi_agent_v2 = Some(true);
    prefetched.insert("v2-model".to_owned(), base);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    assert_eq!(
        resolved.get("v2-model").unwrap().info.multi_agent_v2,
        Some(false),
        "explicit row (even false) must beat the base row"
    );
}
/// FLT-1: pins the serde states of the config-tier model-row flag
/// `strict_responses_input` on a `[model."<id>"]` row: explicit `true`
/// parses to `true` (the escalate-to-true path in `ConfigModelOverride::apply`),
/// explicit `false` stays `false`, absent parses to the serde default `false`
/// (lenient, byte-identical replay). A future drift on the `#[serde(default)]`
/// attribute or the field type fails the test rather than silently changing the
/// resolved default.
#[test]
fn model_row_strict_responses_input_serde_states() {
    let on: ConfigModelOverride =
        toml::from_str("strict_responses_input = true").expect("explicit true");
    assert!(
        on.strict_responses_input,
        "explicit true should parse to true"
    );

    let off: ConfigModelOverride =
        toml::from_str("strict_responses_input = false").expect("explicit false");
    assert!(
        !off.strict_responses_input,
        "explicit false should parse to false"
    );

    let absent: ConfigModelOverride = toml::from_str("").expect("absent row");
    assert!(
        !absent.strict_responses_input,
        "absent should parse to the serde default false (lenient)"
    );
}
/// FLT-1: pins all three serde states of the per-model v2 multi-agent row
/// gate `multi_agent_v2`: absent -> `None` (dark), explicit `true` ->
/// `Some(true)`, explicit `false` -> `Some(false)`.
#[test]
fn model_row_multi_agent_v2_serde_states() {
    let some_true: ConfigModelOverride =
        toml::from_str("multi_agent_v2 = true").expect("explicit true");
    assert_eq!(some_true.multi_agent_v2, Some(true));

    let some_false: ConfigModelOverride =
        toml::from_str("multi_agent_v2 = false").expect("explicit false");
    assert_eq!(some_false.multi_agent_v2, Some(false));

    let absent: ConfigModelOverride = toml::from_str("").expect("absent row");
    assert_eq!(
        absent.multi_agent_v2, None,
        "absent should stay None (dark)"
    );
}

// ============================================================================
// REQVALID-1 47b: messages-wire model binding gate (T27-T33)
//
// The 47b gate (`bind_messages_wire_model`) must bind a messages-wire model
// by EXACT `info.model` only, label every authority field with the tier
// that last set it, and never fetch proxy metadata per operation. The
// RED-2 stub (alias-tolerant, all-BuiltIn labels, empty branch list) makes
// the label/alias/duplicate/rejection assertions red; the effective-value
// guard pins stay green in both phases (Option C must change no model's
// effective metadata — STOP-4).
// ============================================================================

/// 47b test fixture: a raw prefetched (remote-hydrated) catalog row at its
/// built-in-default state (ModelInfo::fallback placeholders, no explicit
/// fields).
fn prefetched_row(slug: &str) -> ModelEntry {
    ModelEntry {
        info: ModelInfo::fallback(slug),
        mtls_cert_dir: None,
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
    }
}

fn empty_cfg() -> Config {
    let empty: toml::Value = toml::Value::Table(toml::map::Map::new());
    Config::new_from_toml_cfg(&empty).expect("empty config parses")
}

/// T27 (47b): exact `info.model` binding. The dotted<->hyphen alias,
/// prefix/suffix cases must NOT bind (RED-2 red: the stub's tolerance
/// binds them); an absent slug is a typed rejection (green both phases);
/// duplicate-sibling (twin) rows bind the FIRST row in resolved-map
/// order (apex-ayl.136: operator-sanctioned 1M context-window twins —
/// the earlier duplicate-rejection expectation is retired).
#[test]
fn exact_slug_binding_match() {
    let cfg = empty_cfg();

    // exact slug binds in both phases
    let mut prefetched = IndexMap::new();
    let mut explicit_row = prefetched_row("claude-opus-4.6");
    explicit_row.info.api_backend = ApiBackend::Messages;
    explicit_row.info.feed_api_backend = Some(ApiBackend::Messages);
    prefetched.insert("claude-opus-4.6".to_string(), explicit_row);
    let view = bind_messages_wire_model(&cfg, Some(prefetched), "claude-opus-4.6")
        .expect("exact slug must bind");
    assert_eq!(view.model, "claude-opus-4.6");

    // dotted<->hyphen alias must NOT bind (RED-2 red: the stub bridge binds)
    let mut alias_prefetched = IndexMap::new();
    alias_prefetched.insert(
        "claude-opus-4-6".to_string(),
        prefetched_row("claude-opus-4-6"),
    );
    assert!(
        bind_messages_wire_model(&cfg, Some(alias_prefetched), "claude-opus-4.6").is_err(),
        "dotted<->hyphen alias must not bind (47b gate: exact match only)"
    );

    // prefix / suffix must NOT bind (green both phases)
    let mut row_prefetched = IndexMap::new();
    row_prefetched.insert(
        "claude-opus-4.6".to_string(),
        prefetched_row("claude-opus-4.6"),
    );
    assert!(
        bind_messages_wire_model(&cfg, Some(row_prefetched.clone()), "claude-opus-4").is_err(),
        "prefix of the slug must not bind"
    );
    assert!(
        bind_messages_wire_model(&cfg, Some(row_prefetched), "opus-4.6").is_err(),
        "suffix of the slug must not bind"
    );

    // absent slug => typed rejection (green both phases)
    let err = bind_messages_wire_model(&cfg, Some(IndexMap::new()), "no-such-model")
        .expect_err("absent slug must be rejected");
    assert!(
        matches!(err, SamplingError::InvalidConfiguration(_)),
        "absent slug must be a typed InvalidConfiguration, got: {err:?}"
    );

    // duplicate siblings (two keys sharing one info.model) => duplicate
    // twin rows bind the FIRST row in resolved-map order (apex-ayl.136:
    // operator-sanctioned 1M context-window variants; deterministic
    // first-match, same semantics as find_model_by_id's slug scan).
    // Pinned via context_window: the two rows are otherwise identical
    // fallback placeholders.
    let mut dup_prefetched = IndexMap::new();
    let mut dup_first = prefetched_row("m-dup");
    dup_first.info.context_window = NonZeroU64::new(300_000).unwrap();
    let mut dup_second = prefetched_row("m-dup");
    dup_second.info.context_window = NonZeroU64::new(400_000).unwrap();
    dup_prefetched.insert("a".to_string(), dup_first);
    dup_prefetched.insert("b".to_string(), dup_second);
    let dup_view = bind_messages_wire_model(&cfg, Some(dup_prefetched), "m-dup")
        .expect("duplicate slug must bind (twin rows are operator-sanctioned, apex-ayl.136)");
    assert_eq!(dup_view.model, "m-dup");
    assert_eq!(
        dup_view.context_window.value,
        NonZeroU64::new(300_000).unwrap(),
        "duplicate slug must bind the FIRST row in map order (first-match, find_model_by_id semantics)"
    );
}

/// T28 (47b): the m-6 FULL per-field precedence table. Effective-value
/// guard pins stay green in both phases (STOP-4); the tier labels are the
/// RED-2 red pins (the stub labels everything BuiltIn).
#[test]
fn per_field_precedence_table() {
    let historical = grok_bake_is_historical();
    let toml_src = r#"
[endpoints]
default_api_backend = "responses"
default_context_window = 777000

[model.cfg-explicit]
model = "cfg-explicit"
context_window = 123456
api_backend = "messages"
model_family = "other"
max_completion_tokens = 999
reasoning_efforts = [{ id = "low", value = "low", label = "Low", default = true }]
cache_ttl = "1h"
"#;
    let cfg = Config::new_from_toml_cfg(&toml::from_str(toml_src).unwrap()).expect("config parses");

    // ProxyRow tier: explicit cw/backend/max_completion on an xai slug,
    // family left for catalog inference.
    let mut proxy = prefetched_row("grok-proxy-explicit-1");
    proxy.info.context_window = NonZeroU64::new(313_000).unwrap();
    proxy.info.api_backend = ApiBackend::Responses;
    proxy.info.max_completion_tokens = Some(5_000);
    // Historical replay reaches the donor; final data retires it.
    // The raw 256k hydration placeholder remains eligible for endpoint fills.
    let mut donor_row = prefetched_row("grok-4.6");
    donor_row.info.context_window = NonZeroU64::new(256_000).unwrap();
    // EndpointDefaults tier: Other-family slug at built-in defaults; 256k
    // placeholder cw so the endpoint-default seam fills it.
    let mut endpoint_row = prefetched_row("my-model-9");
    endpoint_row.info.context_window = NonZeroU64::new(256_000).unwrap();

    let mut prefetched = IndexMap::new();
    prefetched.insert("proxy-explicit-1".to_string(), proxy);
    prefetched.insert("grok-4.6".to_string(), donor_row);
    prefetched.insert("my-model-9".to_string(), endpoint_row);

    let resolved = resolve_model_list(&cfg, Some(prefetched.clone()));

    // Guard pins (green both phases): the view's effective values must
    // equal the real resolve_model_list output (Option C changes no
    // currently-working model's effective metadata — STOP-4).
    for (slug, key) in [
        ("cfg-explicit", "cfg-explicit"),
        ("grok-proxy-explicit-1", "proxy-explicit-1"),
        ("grok-4.6", "grok-4.6"),
        ("my-model-9", "my-model-9"),
    ] {
        let view = bind_messages_wire_model(&cfg, Some(prefetched.clone()), slug)
            .unwrap_or_else(|err| panic!("bind {slug}: {err:?}"));
        let entry = resolved
            .get(key)
            .unwrap_or_else(|| panic!("resolved {key}"));
        assert_eq!(view.model, entry.info.model, "{slug} model");
        assert_eq!(
            view.context_window.value, entry.info.context_window,
            "{slug} context_window"
        );
        assert_eq!(
            view.api_backend.value, entry.info.api_backend,
            "{slug} api_backend"
        );
        assert_eq!(
            view.model_family.value, entry.info.model_family,
            "{slug} model_family"
        );
        assert_eq!(
            view.max_completion_tokens.value, entry.info.max_completion_tokens,
            "{slug} max_completion_tokens"
        );
        assert_eq!(
            view.reasoning_efforts.value, entry.info.reasoning_efforts,
            "{slug} reasoning_efforts"
        );
        assert_eq!(
            view.cache_ttl.value, entry.info.cache_ttl,
            "{slug} cache_ttl"
        );
    }

    // Tier labels (RED-2 red: the stub labels everything BuiltIn).
    let cfg_view = bind_messages_wire_model(&cfg, Some(prefetched.clone()), "cfg-explicit")
        .expect("cfg-explicit binds");
    for (label, source) in [
        ("context_window", cfg_view.context_window.source),
        ("api_backend", cfg_view.api_backend.source),
        ("model_family", cfg_view.model_family.source),
        (
            "max_completion_tokens",
            cfg_view.max_completion_tokens.source,
        ),
        ("reasoning_efforts", cfg_view.reasoning_efforts.source),
        ("cache_ttl", cfg_view.cache_ttl.source),
    ] {
        assert!(
            matches!(source, FieldSource::Config),
            "cfg-explicit {label} must be Config-tier, got: {source:?}"
        );
    }

    let proxy_view =
        bind_messages_wire_model(&cfg, Some(prefetched.clone()), "grok-proxy-explicit-1")
            .expect("proxy row binds");
    assert!(matches!(
        proxy_view.context_window.source,
        FieldSource::ProxyRow
    ));
    assert!(matches!(
        proxy_view.api_backend.source,
        FieldSource::ProxyRow
    ));
    assert!(matches!(
        proxy_view.max_completion_tokens.source,
        FieldSource::ProxyRow
    ));
    assert!(matches!(
        proxy_view.model_family.source,
        FieldSource::CatalogInference
    ));
    assert!(matches!(
        proxy_view.reasoning_efforts.source,
        FieldSource::CatalogInference
    ));
    assert!(matches!(proxy_view.cache_ttl.source, FieldSource::BuiltIn));

    let donor_view = bind_messages_wire_model(&cfg, Some(prefetched.clone()), "grok-4.6")
        .expect("grok-4.6 binds");
    if historical {
        assert!(matches!(
            donor_view.context_window.source,
            FieldSource::Donor
        ));
        assert!(matches!(donor_view.api_backend.source, FieldSource::Donor));
        assert_eq!(donor_view.context_window.value.get(), 524_288);
    } else {
        assert_eq!(
            (
                donor_view.context_window.value.get(),
                donor_view.context_window.source
            ),
            (777_000, FieldSource::EndpointDefaults)
        );
        assert_eq!(
            (donor_view.api_backend.value, donor_view.api_backend.source),
            (ApiBackend::Responses, FieldSource::CatalogInference)
        );
    }
    assert!(matches!(
        donor_view.model_family.source,
        FieldSource::CatalogInference
    ));
    assert!(matches!(
        donor_view.max_completion_tokens.source,
        FieldSource::BuiltIn
    ));
    assert!(matches!(donor_view.cache_ttl.source, FieldSource::BuiltIn));

    let endpoint_view = bind_messages_wire_model(&cfg, Some(prefetched.clone()), "my-model-9")
        .expect("my-model-9 binds");
    assert!(matches!(
        endpoint_view.context_window.source,
        FieldSource::EndpointDefaults
    ));
    assert!(matches!(
        endpoint_view.api_backend.source,
        FieldSource::EndpointDefaults
    ));
    assert!(matches!(
        endpoint_view.model_family.source,
        FieldSource::BuiltIn
    ));
    assert_eq!(
        endpoint_view.model_family.value, None,
        "Other slug has no inferred family"
    );
    assert!(matches!(
        endpoint_view.reasoning_efforts.source,
        FieldSource::BuiltIn
    ));
    assert!(endpoint_view.reasoning_efforts.value.is_empty());
    assert!(matches!(
        endpoint_view.max_completion_tokens.source,
        FieldSource::BuiltIn
    ));
    assert!(matches!(
        endpoint_view.cache_ttl.source,
        FieldSource::BuiltIn
    ));
}

/// T29 (47b): the messages-wire binding must require an EXPLICIT
/// api_backend authority. Catalog inference produces a Messages backend
/// with non-explicit source and must be
/// rejected (RED-2 red: the stub returns Ok); an explicitly-messages row
/// binds (green both phases) and its view enumerates the inference
/// branches (m-2; RED-2 red: the stub returns an empty list).
#[test]
fn messages_wire_requires_explicit_api_backend() {
    let toml_src = r#"
[endpoints]
default_api_backend = "chat_completions"
"#;
    let cfg = Config::new_from_toml_cfg(&toml::from_str(toml_src).unwrap()).expect("config parses");

    // Catalog inference to Messages is not explicit.
    let mut inferred_prefetched = IndexMap::new();
    inferred_prefetched.insert(
        "claude-opus-4.6".to_string(),
        prefetched_row("claude-opus-4.6"),
    );
    let inferred = resolve_model_list(&cfg, Some(inferred_prefetched.clone()));
    let inferred_view = model_authority_view(
        &cfg,
        "claude-opus-4.6",
        &Some(inferred_prefetched.clone()),
        &inferred["claude-opus-4.6"],
    );
    assert_eq!(
        inferred_view.api_backend.source,
        FieldSource::CatalogInference
    );
    assert!(
        inferred_view
            .inference_branches
            .iter()
            .any(|branch| branch.name == "catalog-inference-to-messages"
                && branch.reachable_for_messages
                && branch.fired)
    );
    let err = bind_messages_wire_model(&cfg, Some(inferred_prefetched), "claude-opus-4.6")
        .expect_err("inferred messages backend must be rejected (no explicit authority)");
    assert!(
        matches!(err, SamplingError::InvalidConfiguration(_)),
        "got: {err:?}"
    );

    // explicit api_backend = Messages binds (green both phases)
    let mut explicit_row = prefetched_row("claude-sonnet-4.6");
    explicit_row.info.api_backend = ApiBackend::Messages;
    explicit_row.info.feed_api_backend = Some(ApiBackend::Messages);
    let mut explicit_prefetched = IndexMap::new();
    explicit_prefetched.insert("claude-sonnet-4.6".to_string(), explicit_row);
    let view = bind_messages_wire_model(&cfg, Some(explicit_prefetched), "claude-sonnet-4.6")
        .expect("explicit messages backend must bind");
    assert_eq!(view.api_backend.value, ApiBackend::Messages);

    // Explicit feed metadata enumerates every branch without reaching any inference.
    assert_eq!(
        view.inference_branches
            .iter()
            .map(|branch| (branch.name, branch.reachable_for_messages, branch.fired))
            .collect::<Vec<_>>(),
        vec![
            ("catalog-inference-to-messages", false, false),
            ("donor-inheritance-to-messages", false, false),
            ("endpoint-defaults-inference-to-messages", false, false),
        ]
    );
}

/// T30 (47b, m-7 structural pin): `resolve_model_list` returns an owned
/// snapshot by value; re-resolving with different inputs must not touch the
/// earlier snapshot (no shared `Arc<ModelInfo>` mutation surface in the
/// tree). Green in both phases by value semantics.
#[test]
fn operation_snapshot_immutable() {
    let cfg_a = empty_cfg();
    let mut prefetched_a = IndexMap::new();
    prefetched_a.insert(
        "claude-opus-4.6".to_string(),
        prefetched_row("claude-opus-4.6"),
    );
    let snapshot = resolve_model_list(&cfg_a, Some(prefetched_a));

    let toml_src = r#"
[model.other]
context_window = 42
"#;
    let cfg_b =
        Config::new_from_toml_cfg(&toml::from_str(toml_src).unwrap()).expect("config parses");
    let mut row = prefetched_row("claude-opus-4.6");
    row.info.context_window = NonZeroU64::new(999_999).unwrap();
    let mut prefetched_b = IndexMap::new();
    prefetched_b.insert("claude-opus-4.6".to_string(), row);
    let _re_resolved = resolve_model_list(&cfg_b, Some(prefetched_b));

    let entry = snapshot
        .get("claude-opus-4.6")
        .expect("snapshot row present");
    assert_eq!(entry.info.model, "claude-opus-4.6");
    assert_eq!(
        entry.info.context_window,
        NonZeroU64::new(200_000).unwrap(),
        "the earlier snapshot must be untouched by later resolutions"
    );
}

/// T31 (47b): the binding gate must never fetch proxy metadata per
/// operation. (a) source audit: the gate body references none of the
/// startup fetch machinery; (b) behavior: with prefetched rows the gate
/// makes zero requests to the configured models endpoint. Green both
/// phases (the gate is in-memory; the OaiModelSource fetch is startup-only).
#[test]
fn no_per_operation_proxy_metadata_fetch() {
    // (a) source audit over the gate body.
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/agent/config.rs");
    let source = std::fs::read_to_string(path).expect("agent/config.rs readable");
    let start = source
        .find("fn bind_messages_wire_model")
        .expect("gate fn present");
    let body = &source[start..start + source[start..].find("\n}\n").expect("fn close") + 3];
    for token in ["OaiModelSource", "fetch_models", "model_source"] {
        assert!(
            !body.contains(token),
            "binding gate body references {token} (per-operation fetch risk)"
        );
    }

    // (b) behavior: zero requests to the configured models endpoint.
    use std::sync::atomic::{AtomicU64, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let hits = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&hits);
    std::thread::spawn(move || {
        use std::io::Read as _;
        for stream in listener.incoming() {
            if let Ok(mut stream) = stream {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut sink = [0u8; 1024];
                while stream.read(&mut sink).map(|n| n != 0).unwrap_or(false) {}
                drop(stream);
            }
        }
    });
    let toml_src = format!(
        r#"
[endpoints]
models_base_url = "http://{addr}"
"#
    );
    let cfg =
        Config::new_from_toml_cfg(&toml::from_str(&toml_src).unwrap()).expect("config parses");
    let mut prefetched = IndexMap::new();
    let mut explicit_row = prefetched_row("claude-opus-4.6");
    explicit_row.info.api_backend = ApiBackend::Messages;
    explicit_row.info.feed_api_backend = Some(ApiBackend::Messages);
    prefetched.insert("claude-opus-4.6".to_string(), explicit_row);
    bind_messages_wire_model(&cfg, Some(prefetched), "claude-opus-4.6")
        .expect("prefetched binding succeeds");
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "the binding gate must never fetch proxy metadata per operation"
    );
}

/// T32 (47b, re-pinned for apex-ayl.136 CTXWIN-1M-1M): two prefetched
/// rows with an identical `info.model` are NO LONGER rejected at the
/// binding gate — duplicate twin rows (1M context-window variants
/// sharing a wire slug) are operator-sanctioned. Same-tier candidates
/// bind deterministically by resolved-map order (the first inserted row
/// wins). The original RED-2 expectation (typed duplicate rejection) is
/// superseded by the twin-row sanction; pinned via context_window (the
/// two rows are otherwise identical fallback placeholders).
#[test]
fn duplicate_slug_binds_first_same_tier_match() {
    let cfg = empty_cfg();
    let mut prefetched = IndexMap::new();
    let mut dup_first = prefetched_row("m-dup");
    dup_first.info.context_window = NonZeroU64::new(300_000).unwrap();
    let mut dup_second = prefetched_row("m-dup");
    dup_second.info.context_window = NonZeroU64::new(400_000).unwrap();
    prefetched.insert("dup-1".to_string(), dup_first);
    prefetched.insert("dup-2".to_string(), dup_second);
    let view = bind_messages_wire_model(&cfg, Some(prefetched), "m-dup")
        .expect("sanctioned duplicate info.model binds (twin rows, apex-ayl.136)");
    assert_eq!(view.model, "m-dup");
    assert_eq!(
        view.context_window.value,
        NonZeroU64::new(300_000).unwrap(),
        "same-tier duplicates bind the first row in resolved-map order"
    );
}

/// T33 (47b): `DEFAULT_CONTEXT_WINDOW` is the 256k remote-row hydration
/// placeholder, and `[endpoints] default_context_window` is honored through
/// the real resolver. OQ-5 (record-only): the 200_000 in the
/// `tracing::debug!("... defaulting to 200000 ...")` line in
/// `resolve_model_list` is the `ModelInfo::fallback` placeholder for brand-
/// new `[model.X]` entries — a different mechanism, not a mismatch
/// (cross-ref 46-series W-LAT). Green both phases.
#[test]
fn context_window_default_pin() {
    assert_eq!(crate::remote::DEFAULT_CONTEXT_WINDOW, 256_000);

    let toml_src = r#"
[endpoints]
default_context_window = 777000
"#;
    let cfg = Config::new_from_toml_cfg(&toml::from_str(toml_src).unwrap()).expect("config parses");
    let mut row = prefetched_row("my-model-9");
    row.info.context_window = NonZeroU64::new(256_000).unwrap();
    let mut prefetched = IndexMap::new();
    prefetched.insert("my-model-9".to_string(), row);
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    assert_eq!(
        resolved.get("my-model-9").expect("row").info.context_window,
        NonZeroU64::new(777000).unwrap(),
        "[endpoints] default_context_window must fill the hydration placeholder"
    );
}

// ---------------------------------------------------------------------------
// CATALOG-HYDRATE-1 (apex-93d): config row vs live-feed ceiling sanity.
//
// The live /v1/models feed reports max_input_tokens/max_output_tokens; the
// fetch parser (ANTHROPIC-WIRE-2 cut 6) folds them into context_window /
// max_completion_tokens while preserving the raw feed values as provenance.
// A config row ABOVE the live feed ceiling is unsafe (a compaction budget
// beyond the provider's input window) and warns at resolve; the operator row
// is authority — no clamp, no failure. Below-ceiling rows are intentional
// tight (cost posture) — silent. No feed ceiling = unjudgeable — silent.
// ---------------------------------------------------------------------------
mod catalog_hydrate_ceiling {
    use super::*;
    use tracing::Subscriber;
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    use tracing_subscriber::registry::LookupSpan;

    /// Tracing capture modeled on `agent/mvp_agent/tests.rs` `mod capture`.
    struct Captured {
        events_rx: tokio::sync::mpsc::UnboundedReceiver<(tracing::Level, String)>,
        _guard: tracing::subscriber::DefaultGuard,
    }
    fn capture() -> Captured {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let subscriber = tracing_subscriber::registry().with(CaptureLayer { tx });
        let guard = tracing::subscriber::set_default(subscriber);
        Captured {
            events_rx: rx,
            _guard: guard,
        }
    }
    struct CaptureLayer {
        tx: tokio::sync::mpsc::UnboundedSender<(tracing::Level, String)>,
    }
    impl<S> Layer<S> for CaptureLayer
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            let mut visitor = Visitor::default();
            event.record(&mut visitor);
            let _ = self.tx.send((*event.metadata().level(), visitor.out));
        }
    }
    #[derive(Default)]
    struct Visitor {
        out: String,
    }
    impl tracing::field::Visit for Visitor {
        fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
            if !self.out.is_empty() {
                self.out.push(' ');
            }
            self.out.push_str(f.name());
            self.out.push('=');
            self.out.push_str(&format!("{v:?}"));
        }
        fn record_str(&mut self, f: &tracing::field::Field, v: &str) {
            if !self.out.is_empty() {
                self.out.push(' ');
            }
            self.out.push_str(f.name());
            self.out.push_str(v);
        }
    }
    fn warn_fields(captured: &mut Captured) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok((level, fields)) = captured.events_rx.try_recv() {
            if level == tracing::Level::WARN {
                out.push(fields);
            }
        }
        out
    }

    /// A feed row through the live-fetch path: parse_remote_model_value ->
    /// build_prefetched_map (the same conversion the manager applies).
    fn feed_prefetched(
        id: &str,
        max_input: u64,
        max_output: Option<u64>,
    ) -> IndexMap<String, ModelEntry> {
        let mut row = serde_json::json!({ "id": id, "model": id, "max_input_tokens": max_input });
        if let Some(out) = max_output {
            row["max_output_tokens"] = serde_json::json!(out);
        }
        let cfg = crate::remote::client::parse_remote_model_value(
            &row,
            "https://default.url",
            &indexmap::IndexMap::new(),
        )
        .expect("feed row parses");
        crate::agent::remote_config::build_prefetched_map(vec![cfg], None)
    }

    #[test]
    fn config_row_above_live_feed_ceiling_warns_and_keeps_row() {
        let mut captured = capture();
        let prefetched = feed_prefetched("row-over-ceiling", 100, Some(50));
        let (_, models) = resolve_models_from_toml(
            r#"
            [model."row-over-ceiling"]
            context_window = 200
            max_completion_tokens = 60
            "#,
            Some(prefetched),
        );
        let model = &models["row-over-ceiling"];
        assert_eq!(
            model.info.context_window.get(),
            200,
            "operator row is authority: applied, not clamped"
        );
        assert_eq!(
            model.info.max_completion_tokens,
            Some(60),
            "operator row is authority: applied, not clamped"
        );
        let warns = warn_fields(&mut captured);
        assert!(
            warns
                .iter()
                .any(|f| f.contains("model_key=row-over-ceiling")
                    && f.contains("row_context_window=200")
                    && f.contains("feed_max_input_tokens=100")),
            "ctx over-ceiling warn must fire: {warns:?}"
        );
        assert!(
            warns
                .iter()
                .any(|f| f.contains("model_key=row-over-ceiling")
                    && f.contains("row_max_completion_tokens=60")
                    && f.contains("feed_max_output_tokens=50")),
            "max-out over-ceiling warn must fire: {warns:?}"
        );
    }

    #[test]
    fn config_row_below_live_feed_ceiling_stays_silent() {
        let mut captured = capture();
        let prefetched = feed_prefetched("row-under-ceiling", 922_000, Some(128_000));
        let (_, models) = resolve_models_from_toml(
            r#"
            [model."row-under-ceiling"]
            context_window = 262_144
            max_completion_tokens = 65_536
            "#,
            Some(prefetched),
        );
        let model = &models["row-under-ceiling"];
        assert_eq!(
            model.info.context_window.get(),
            262_144,
            "tight row is intentional and must survive"
        );
        assert_eq!(
            model.info.max_completion_tokens,
            Some(65_536),
            "tight row is intentional and must survive"
        );
        let warns = warn_fields(&mut captured);
        assert!(
            !warns.iter().any(
                |f| f.contains("row_context_window") || f.contains("row_max_completion_tokens")
            ),
            "below-ceiling rows are intentional tight: no warning: {warns:?}"
        );
    }

    #[test]
    fn config_row_without_live_feed_ceiling_stays_silent() {
        let mut captured = capture();
        // Feed row without caps (the legacy-row shape; max_input_tokens 0 is
        // treated as absent by the zero-guard) — unjudgeable, no warning.
        let prefetched = feed_prefetched("row-no-ceiling", 0, None);
        let (_, models) = resolve_models_from_toml(
            r#"
            [model."row-no-ceiling"]
            context_window = 300_000
            max_completion_tokens = 200_000
            "#,
            Some(prefetched),
        );
        let model = &models["row-no-ceiling"];
        assert_eq!(
            model.info.context_window.get(),
            300_000,
            "operator row is authority: applied"
        );
        let warns = warn_fields(&mut captured);
        assert!(
            !warns.iter().any(
                |f| f.contains("row_context_window") || f.contains("row_max_completion_tokens")
            ),
            "no feed ceiling = unjudgeable: no warning: {warns:?}"
        );
    }
}

// ============================================================================
// MGW F2 (apex-ayl.113) — row keys `top_k` (u32 scalar) and
// `stop_sequences` (comma-string, split at config resolution).
// ============================================================================

#[test]
fn mgw_f2_top_k_row_key_resolves() {
    // U-RED-1 (row half): a `[model.<id>]` row wins for its model and the
    // `[models]` global fills the rest (the `cache_ttl` chain verbatim);
    // the row-resolved value reaches the sampler-side SamplingConfig.
    let raw: toml::Value = toml::from_str(
        r#"
            [models]
            top_k = 7

            [model.claude-opus-4-6]
            context_window = 200000
            top_k = 40
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let mut prefetched = IndexMap::new();
    prefetched.insert(
        "claude-opus-4-7".to_owned(),
        prefetch_model_entry(
            "claude-opus-4-7",
            DEFAULT_CONTEXT_WINDOW,
            ApiBackend::Messages,
        ),
    );
    let resolved = resolve_model_list(&cfg, Some(prefetched));
    let row = resolved
        .get("claude-opus-4-6")
        .expect("the [model.<id>] row must exist");
    assert_eq!(
        row.info.top_k,
        Some(40),
        "the per-model row beats the [models] global"
    );
    let filled = resolved
        .get("claude-opus-4-7")
        .expect("the prefetched row must exist");
    assert_eq!(
        filled.info.top_k,
        Some(7),
        "the [models] global fills rows without a value"
    );
    let sampler =
        sampling_config_for_model(row, resolve_credentials(row, None), None, None, None, None);
    assert_eq!(
        sampler.top_k,
        Some(40),
        "the row-resolved top_k must reach the sampler SamplingConfig"
    );
}

#[test]
fn mgw_f2_stop_sequences_row_key_carries_the_raw_string() {
    // The row surface is scalar-driven: the key is a comma-string; the
    // split happens at config resolution, not in the row struct.
    let raw: toml::Value = toml::from_str(
        r#"
            [model.claude-opus-4-6]
            context_window = 200000
            stop_sequences = "MGW-STOPSEQ-END"
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let row = resolved
        .get("claude-opus-4-6")
        .expect("the [model.<id>] row must exist");
    assert_eq!(
        row.info.stop_sequences.as_deref(),
        Some("MGW-STOPSEQ-END"),
        "row struct carries the raw comma-string"
    );
}

#[test]
fn mgw_f2_sampling_config_splits_stop_sequences() {
    // U-RED-2 (row half): comma-split + trim + drop-empty → Vec<String>;
    // empty/whitespace-only → None.
    for (row, expected) in [
        (
            Some("MGW-STOPSEQ-END"),
            Some(vec!["MGW-STOPSEQ-END".to_owned()]),
        ),
        (
            Some("a, b ,c"),
            Some(vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]),
        ),
        (Some("a,,b"), Some(vec!["a".to_owned(), "b".to_owned()])),
        (Some("   "), None),
        (Some(""), None),
        (None, None),
    ] {
        let mut model = test_model_entry("test-model", "https://test.api/v1", None, None, None);
        model.info.stop_sequences = row.map(|s| s.to_owned());
        let config = sampling_config_for_model(
            &model,
            resolve_credentials(&model, None),
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            config.stop_sequences, expected,
            "row {row:?} must split to {expected:?}"
        );
    }
}

// ============================================================================
// MGW F1 (apex-ayl.115) — config-layer server-tools validation (U-RED-4,
// FIX-PASS R4 semantics: unknown slugs SOFT-refused — warn + skip, the
// cache_ttl precedent; pairing violations HARD-refused — loud config-layer
// rejection naming the value; a structurally invalid request must not
// degrade silently).
// ============================================================================

#[test]
fn mgw_f1_u_red_4_unknown_slug_is_soft_refused() {
    // U-RED-4 (soft arm; green BOTH sides — the no-hard-Err pin): a row
    // declaring an unknown slug must never hard-fail config load
    // (pre-cut the lenient parser drops the key; post-cut the resolver
    // soft-skips the member, tracing::warn! names the value, and the
    // request proceeds without it).
    let raw: toml::Value = toml::from_str(
        r#"
            [model.claude-opus-4-6]
            context_window = 200000
            server_tools = "bogus_tool"
        "#,
    )
    .unwrap();
    Config::new_from_toml_cfg(&raw)
        .expect("unknown server_tools slug must be SOFT-refused (warn + skip), never a hard Err");
}

#[test]
fn mgw_f1_u_red_4_bare_mcp_toolset_is_hard_refused() {
    // U-RED-4 (hard arm 1; TRUE runtime RED pre-cut): `mcp_toolset`
    // without `mcp_toolset_server` is a structurally invalid request —
    // a loud config-layer rejection naming the value. Pre-cut the
    // lenient parser drops the key ⇒ no Err ⇒ expect_err panics (RED).
    let raw: toml::Value = toml::from_str(
        r#"
            [model.claude-opus-4-6]
            context_window = 200000
            server_tools = "mcp_toolset"
        "#,
    )
    .unwrap();
    let err = Config::new_from_toml_cfg(&raw).expect_err(
        "bare mcp_toolset without mcp_toolset_server must be HARD-refused at the config layer",
    );
    assert!(
        err.contains("mcp_toolset"),
        "the rejection must name the value: {err}"
    );
}

#[test]
fn mgw_f1_u_red_4_undeclared_mcp_toolset_server_is_hard_refused() {
    // U-RED-4 (hard arm 2; TRUE runtime RED pre-cut): `mcp_toolset_server`
    // MUST name a declared `mcp_servers` entry — an undeclared name is a
    // loud config-layer rejection naming the value. Pre-cut the lenient
    // parser drops the keys ⇒ no Err (RED).
    let raw: toml::Value = toml::from_str(
        r#"
            [model.claude-opus-4-6]
            context_window = 200000
            server_tools = "mcp_toolset"
            mcp_toolset_server = "ghost"

            [[model.claude-opus-4-6.mcp_servers]]
            name = "search"
            url = "https://mcp.example/sse"
        "#,
    )
    .unwrap();
    let err = Config::new_from_toml_cfg(&raw).expect_err(
        "mcp_toolset_server naming an undeclared mcp_servers entry must be HARD-refused",
    );
    assert!(
        err.contains("ghost"),
        "the rejection must name the undeclared server value: {err}"
    );
}

/// ZC-APEX-FEATURE-1 (apex-ayl.127): the `apex-deploy` zero-config
/// acceptance matrix (S-a/S-b/S-d/S4). These tests compile only under the
/// `apex-deploy` cargo feature; the stock build keeps byte-identical
/// behavior (the plain-build pins elsewhere in this file assert it).
#[cfg(feature = "apex-deploy")]
mod zc_apex_feature {
    use super::*;

    /// The deployment LLM proxy base baked into the `apex-deploy` build.
    const APEX_PROXY_BASE: &str = "https://api.example.invalid/v1";

    /// Hermetic zero-config env: no config-tier endpoint overrides and no
    /// credential env of any kind (XAI-native, legacy, or APEX).
    /// Callers MUST be `#[serial]`.
    fn zero_config_env() -> Vec<EnvGuard> {
        [
            "GROK_CLI_CHAT_PROXY_BASE_URL",
            "GROK_XAI_API_BASE_URL",
            "GROK_MODELS_BASE_URL",
            "GROK_MODELS_LIST_URL",
            "XAI_API_KEY",
            "GROK_CODE_XAI_API_KEY",
            "CODEX_LLM_PROXY_KEY",
            "APEX_LLM_PROXY_KEY",
        ]
        .iter()
        .map(|key| EnvGuard::unset(key))
        .collect()
    }

    /// S-a: NO config.toml at all — built-ins apply (base = deployment LLM
    /// proxy, env keys CODEX -> APEX), and with ONLY `APEX_LLM_PROXY_KEY`
    /// set, `resolve_credentials` succeeds via the no-config fall-through
    /// (`read_xai_api_key_env` arm 3).
    #[test]
    #[serial]
    fn zc_apex_s_a_no_config_builtins_apply_and_key_fallthrough() {
        let _guards = zero_config_env();
        let cfg = Config::new_from_toml_cfg(&toml::Value::Table(Default::default()))
            .expect("empty config should parse");
        assert_eq!(
            cfg.endpoints.proxy_url(),
            APEX_PROXY_BASE,
            "no-config built-in base must be the deployment LLM proxy"
        );
        assert_eq!(
            cfg.endpoints.default_env_key.as_ref().map(EnvKeys::names),
            Some(vec!["CODEX_LLM_PROXY_KEY", "APEX_LLM_PROXY_KEY"]),
            "no-config built-in env keys must be CODEX (legacy) first, APEX second"
        );

        let models = resolve_model_list(&cfg, None);
        let model = models
            .get(crate::models::default_model())
            .expect("default model must exist");
        assert_eq!(
            model.info.base_url, APEX_PROXY_BASE,
            "baked row wire base_url must carry the built-in proxy base"
        );
        assert!(
            !model.has_own_credentials(),
            "the default model must have no own credential (no-config fall-through path)"
        );

        let apex_guard = EnvGuard::set("APEX_LLM_PROXY_KEY", "apex-zero-config-key");
        let creds = resolve_credentials(model, None);
        assert_eq!(
            creds.api_key.as_deref(),
            Some("apex-zero-config-key"),
            "with ONLY APEX_LLM_PROXY_KEY set, resolve_credentials must succeed \
             via the no-config fall-through"
        );
        assert_eq!(creds.auth_type, xai_chat_state::AuthType::ApiKey);
        assert_eq!(
            creds.base_url, APEX_PROXY_BASE,
            "the fall-through credential base must be the deployment proxy, not the \
             first-party inference const"
        );
        drop(apex_guard);
    }

    /// S-b: config with an unrelated partial `[endpoints]` table (the user
    /// sets only `default_context_window`) — the built-ins still apply
    /// per-field for every field the user did not set.
    #[test]
    #[serial]
    fn zc_apex_s_b_partial_endpoints_table_keeps_builtins_per_field() {
        let _guards = zero_config_env();
        let raw: toml::Value = toml::from_str(
            r#"
                [endpoints]
                default_context_window = 256000
            "#,
        )
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
        assert_eq!(
            cfg.endpoints.default_context_window,
            Some(256_000),
            "the user-set field must be preserved"
        );
        assert_eq!(
            cfg.endpoints.proxy_url(),
            APEX_PROXY_BASE,
            "an unrelated partial [endpoints] table must not displace the built-in base"
        );
        assert_eq!(
            cfg.endpoints.default_env_key.as_ref().map(EnvKeys::names),
            Some(vec!["CODEX_LLM_PROXY_KEY", "APEX_LLM_PROXY_KEY"]),
            "an unrelated partial [endpoints] table must not displace the built-in env keys"
        );
    }

    /// S-d: config sets `default_env_key` -> config wins over the built-in
    /// (string form and array form).
    #[test]
    #[serial]
    fn zc_apex_s_d_config_default_env_key_wins_over_builtin() {
        let _guards = zero_config_env();
        let scalar: toml::Value = toml::from_str(
            r#"
                [endpoints]
                default_env_key = "MY_DEPLOY_KEY"
            "#,
        )
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&scalar).expect("config should parse");
        assert_eq!(
            cfg.endpoints.default_env_key.as_ref().map(EnvKeys::names),
            Some(vec!["MY_DEPLOY_KEY"]),
            "config default_env_key (string) must win over the built-in"
        );

        let array: toml::Value = toml::from_str(
            r#"
                [endpoints]
                default_env_key = ["MY_DEPLOY_KEY_A", "MY_DEPLOY_KEY_B"]
            "#,
        )
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&array).expect("config should parse");
        assert_eq!(
            cfg.endpoints.default_env_key.as_ref().map(EnvKeys::names),
            Some(vec!["MY_DEPLOY_KEY_A", "MY_DEPLOY_KEY_B"]),
            "config default_env_key (array) must win over the built-in array"
        );
    }

    /// S4 (savvy opt-in): the user sets `models_base_url` ->
    /// `has_custom_endpoint()` = true -> the baked base + donor machinery is
    /// skipped and runtime fetch is live; the built-in base must NOT hijack
    /// this path.
    #[test]
    #[serial]
    fn zc_apex_s4_custom_models_base_url_not_hijacked_by_builtin_base() {
        let _guards = zero_config_env();
        let raw: toml::Value = toml::from_str(
            r#"
                [endpoints]
                models_base_url = "https://enterprise.acme.com/v1"
            "#,
        )
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).expect("config should parse");
        assert!(
            cfg.endpoints.has_custom_endpoint(),
            "models_base_url must enable custom endpoint mode"
        );
        assert_eq!(
            cfg.endpoints.resolve_inference_base_url(),
            "https://enterprise.acme.com/v1",
            "the built-in base must not hijack the user's models_base_url"
        );
        let resolved = resolve_model_list(&cfg, None);
        assert!(
            !resolved.contains_key(crate::models::default_model()),
            "custom endpoint mode must skip the baked catalog rows"
        );
        assert!(
            resolved.is_empty(),
            "no built-in rows may leak into custom endpoint mode"
        );
    }
}

/// S3a A/B blocker: `supports_search_tool` on a model OVERRIDE is tri-state.
/// It was a plain `bool` merged with `if self.x { entry.x = true }` -- a one-way
/// latch. An operator could enable native tool search but never DISABLE it on a
/// bundled row that ships it enabled, so the legacy-path A/B arm could not be
/// expressed on the same binary at all.
#[test]
fn model_row_supports_search_tool_serde_states() {
    let on: ConfigModelOverride =
        toml::from_str("supports_search_tool = true").expect("explicit true");
    assert_eq!(on.supports_search_tool, Some(true));

    let off: ConfigModelOverride =
        toml::from_str("supports_search_tool = false").expect("explicit false");
    assert_eq!(
        off.supports_search_tool,
        Some(false),
        "explicit false must survive as Some(false), not collapse to the default"
    );

    let absent: ConfigModelOverride = toml::from_str("").expect("absent row");
    assert_eq!(
        absent.supports_search_tool, None,
        "absent must stay None so the bundled row is left untouched"
    );
}

#[test]
fn q36i_every_baked_gpt_omission_resolves_search() {
    let baked = crate::remote::client::baked_cap_rows();
    let rows: Vec<_> = crate::models::default_model_rows()
        .iter()
        .filter(|r| r.model.starts_with("gpt-") && r.supports_search_tool == Some(true))
        .collect();
    assert_eq!(
        rows.len(),
        3,
        "all three bundled GPT rows must admit search"
    );
    for row in rows {
        let key = row.id.as_deref().unwrap_or(&row.model);
        let live = serde_json::json!({"id": key, "model": row.model});
        let parsed = crate::remote::client::parse_remote_model_value(
            &live,
            "https://catalog.example/v1",
            &baked,
        )
        .unwrap();
        let expected_caps = baked[key];
        assert_eq!(
            parsed.context_window,
            expected_caps
                .context_window
                .unwrap_or_else(|| std::num::NonZeroU64::new(
                    crate::remote::client::DEFAULT_CONTEXT_WINDOW
                )
                .unwrap())
        );
        assert_eq!(
            parsed.max_completion_tokens,
            expected_caps.max_completion_tokens
        );
        assert_eq!(
            (parsed.feed_max_input_tokens, parsed.feed_max_output_tokens),
            (None, None)
        );
        let prefetched =
            crate::agent::remote_config::fetch::build_prefetched_map(vec![parsed], None);
        let resolved = resolve_model_list(&Config::default(), Some(prefetched));
        assert!(
            resolved[key].info.supports_search_tool,
            "{key}: omitted live flag must inherit exact baked true"
        );
    }
}

#[test]
fn q36i_every_baked_gpt_aliases_and_user_false_resolve() {
    let baked = crate::remote::client::baked_cap_rows();
    for row in crate::models::default_model_rows()
        .iter()
        .filter(|r| r.model.starts_with("gpt-") && r.supports_search_tool == Some(true))
    {
        let key = row.id.as_deref().unwrap_or(&row.model);
        for alias in ["supportsSearchTool", "supports_search_tool"] {
            for flag in [false, true] {
                let mut live = serde_json::json!({"id": key, "model": row.model});
                live[alias] = flag.into();
                let parsed = crate::remote::client::parse_remote_model_value(
                    &live,
                    "https://catalog.example/v1",
                    &baked,
                )
                .unwrap();
                let map =
                    crate::agent::remote_config::fetch::build_prefetched_map(vec![parsed], None);
                let resolved = resolve_model_list(&Config::default(), Some(map.clone()));
                assert_eq!(
                    resolved[key].info.supports_search_tool, flag,
                    "{key}/{alias}/{flag}"
                );
                let cfg = Config::new_from_toml_cfg(
                    &toml::from_str(&format!(
                        "[model.\"{key}\"]\nsupports_search_tool = false\n"
                    ))
                    .unwrap(),
                )
                .unwrap();
                let overridden = resolve_model_list(&cfg, Some(map));
                assert!(
                    !overridden[key].info.supports_search_tool,
                    "{key}: user false wins"
                );
            }
        }
        let cfg = Config::new_from_toml_cfg(
            &toml::from_str(&format!(
                "[model.\"{key}\"]\nsupports_search_tool = false\n"
            ))
            .unwrap(),
        )
        .unwrap();
        assert!(
            !resolve_model_list(&cfg, None)[key]
                .info
                .supports_search_tool
        );
    }
}

#[test]
fn q36i_selected_alias_and_exact_key_resolution() {
    let baked = crate::remote::client::baked_cap_rows();
    let admitting: Vec<_> = crate::models::default_model_rows()
        .iter()
        .filter(|r| r.model.starts_with("gpt-") && r.supports_search_tool == Some(true))
        .collect();
    assert_eq!(
        admitting
            .iter()
            .map(|row| row.id.as_deref().unwrap_or(&row.model))
            .collect::<Vec<_>>(),
        ["gpt-6-luna", "gpt-6.1-sol", "gpt-6.1-terra"]
    );
    for row in admitting {
        let key = row.id.as_deref().unwrap_or(&row.model);
        for (primary, secondary, expected) in [
            (serde_json::json!(false), serde_json::json!(true), false),
            (serde_json::json!(true), serde_json::json!(false), true),
            (serde_json::Value::Null, serde_json::json!(false), true),
            (serde_json::json!("invalid"), serde_json::json!(false), true),
        ] {
            let live = serde_json::json!({"id": key, "model": row.model,
                "supportsSearchTool": primary, "supports_search_tool": secondary});
            let parsed = crate::remote::client::parse_remote_model_value(
                &live,
                "https://catalog.example/v1",
                &baked,
            )
            .unwrap();
            let map = crate::agent::remote_config::fetch::build_prefetched_map(vec![parsed], None);
            assert_eq!(
                resolve_model_list(&Config::default(), Some(map))[key]
                    .info
                    .supports_search_tool,
                expected,
                "{key}: selected primary determines observation"
            );
        }
        for live in [
            serde_json::json!({"id": "q36i-unknown", "model": key}),
            serde_json::json!({"id": "q36i-other", "model": key, "supportsSearchTool": null}),
        ] {
            let other = live["id"].as_str().unwrap();
            let parsed = crate::remote::client::parse_remote_model_value(
                &live,
                "https://catalog.example/v1",
                &baked,
            )
            .unwrap();
            let map = crate::agent::remote_config::fetch::build_prefetched_map(vec![parsed], None);
            assert!(
                !resolve_model_list(&Config::default(), Some(map))[other]
                    .info
                    .supports_search_tool,
                "{other}: model spelling must not donate to a different id"
            );
        }
        let live = serde_json::json!({"model": key});
        let parsed = crate::remote::client::parse_remote_model_value(
            &live,
            "https://catalog.example/v1",
            &baked,
        )
        .unwrap();
        let map = crate::agent::remote_config::fetch::build_prefetched_map(vec![parsed], None);
        assert!(
            resolve_model_list(&Config::default(), Some(map))[key]
                .info
                .supports_search_tool,
            "model-only key must use its exact baked row"
        );
    }
    for live in [
        serde_json::json!({"id": "q36i-unbaked"}),
        serde_json::json!({"id": "q36i-unbaked", "supports_search_tool": "invalid"}),
    ] {
        let parsed = crate::remote::client::parse_remote_model_value(
            &live,
            "https://catalog.example/v1",
            &indexmap::IndexMap::new(),
        )
        .unwrap();
        let map = crate::agent::remote_config::fetch::build_prefetched_map(vec![parsed], None);
        assert!(
            !resolve_model_list(&Config::default(), Some(map))["q36i-unbaked"]
                .info
                .supports_search_tool
        );
    }
}

fn b5ixm_prefetched(rows: Vec<serde_json::Value>) -> IndexMap<String, ModelEntry> {
    let baked = crate::remote::client::baked_cap_rows();
    let parsed = rows
        .iter()
        .map(|row| {
            crate::remote::client::parse_remote_model_value(
                row,
                "https://backend.example/v1",
                &baked,
            )
            .expect("backend fixture parses")
        })
        .collect();
    crate::agent::remote_config::build_prefetched_map(parsed, None)
}

fn b5ixm_config() -> Config {
    let mut cfg = Config::default();
    cfg.endpoints.models_base_url = None;
    cfg.endpoints.models_list_url = None;
    cfg.endpoints.default_api_backend = None;
    cfg.endpoints.default_model_family = None;
    cfg.config_models.clear();
    cfg.model_providers.clear();
    cfg
}

fn b5ixm_backend_cases() -> [(ApiBackend, &'static str); 3] {
    [
        (ApiBackend::ChatCompletions, "chat_completions"),
        (ApiBackend::Responses, "responses"),
        (ApiBackend::Messages, "messages"),
    ]
}

#[test]
fn b5ixm_missing_claude_resolves_messages_and_inference_authority() {
    for endpoint in [
        None,
        Some(ApiBackend::Responses),
        Some(ApiBackend::Messages),
    ] {
        let mut cfg = b5ixm_config();
        cfg.endpoints.default_api_backend = endpoint.clone();
        let rows = b5ixm_prefetched(vec![serde_json::json!({"id": "claude-b5ixm-missing"})]);
        let resolved = resolve_model_list(&cfg, Some(rows.clone()));
        let entry = &resolved["claude-b5ixm-missing"];
        assert_eq!(
            entry.info.api_backend,
            ApiBackend::Messages,
            "missing Claude backend must infer Messages without endpoint configuration"
        );
        let view = model_authority_view(&cfg, "claude-b5ixm-missing", &Some(rows), entry);
        assert_eq!(
            (view.api_backend.value, view.api_backend.source),
            (ApiBackend::Messages, FieldSource::CatalogInference)
        );
        let branch = view
            .inference_branches
            .iter()
            .find(|b| b.name == "catalog-inference-to-messages")
            .unwrap();
        assert!((branch.reachable_for_messages, branch.fired) == (true, true));
        assert!(
            !view
                .inference_branches
                .iter()
                .find(|b| b.name == "endpoint-defaults-inference-to-messages")
                .unwrap()
                .fired
        );
    }
}

#[test]
fn b5ixm_explicit_feed_backends_survive_donor_catalog_and_endpoint_fills() {
    let historical = grok_bake_is_historical();
    let donor_id = "grok-4.6";
    let seed = default_model_entries(&b5ixm_config().endpoints);
    if historical {
        assert!(
            PRE_BAKE_SEED_KEYS.contains(&donor_id) && seed.contains_key(donor_id),
            "the sole donor fixture must be a real bundled donor"
        );
        assert_eq!(seed[donor_id].info.api_backend, ApiBackend::Responses);
    } else {
        assert!(
            PRE_BAKE_SEED_KEYS
                .into_iter()
                .all(|key| !seed.contains_key(key))
        );
        assert!(!seed.contains_key(donor_id));
        assert!(seed.contains_key("grok-4.7"));
    }
    for id in [
        donor_id,
        "grok-4.7",
        "gpt-5.6-b5ixm",
        "claude-b5ixm-explicit",
        "b5ixm-other",
    ] {
        for (backend, wire) in b5ixm_backend_cases() {
            for endpoint in [
                None,
                Some(ApiBackend::Responses),
                Some(ApiBackend::Messages),
            ] {
                let mut cfg = b5ixm_config();
                cfg.endpoints.default_api_backend = endpoint;
                let rows =
                    b5ixm_prefetched(vec![serde_json::json!({"id": id, "apiBackend": wire})]);
                let resolved = resolve_model_list(&cfg, Some(rows.clone()));
                let entry = &resolved[id];
                assert_eq!(
                    entry.info.api_backend, backend,
                    "{id}: explicit feed backend must survive fallback, including enum default"
                );
                let view = model_authority_view(&cfg, id, &Some(rows), entry);
                assert_eq!(
                    (view.api_backend.value, view.api_backend.source),
                    (backend.clone(), FieldSource::ProxyRow)
                );
                assert!(
                    !view
                        .inference_branches
                        .iter()
                        .any(|b| b.reachable_for_messages || b.fired),
                    "explicit backend disables inference branches"
                );
            }
        }
    }
}

#[test]
fn b5ixm_explicit_feed_default_survives_sibling_backend_fill() {
    let mut cfg = b5ixm_config();
    cfg.config_models.insert(
        "b5ixm-alias".into(),
        ConfigModelOverride {
            model: Some("b5ixm-sibling".into()),
            context_window: Some(500_000),
            api_backend: Some(ApiBackend::Responses),
            ..Default::default()
        },
    );
    let rows = b5ixm_prefetched(vec![
        serde_json::json!({"id": "b5ixm-sibling", "apiBackend": "chat_completions"}),
    ]);
    let resolved = resolve_model_list(&cfg, Some(rows.clone()));
    let entry = &resolved["b5ixm-sibling"];
    assert_eq!(
        (
            entry.info.api_backend.clone(),
            entry.info.context_window.get()
        ),
        (ApiBackend::ChatCompletions, 500_000),
        "explicit feed default must survive sibling backend fill while context inherits"
    );
    let view = model_authority_view(&cfg, "b5ixm-sibling", &Some(rows), entry);
    assert_eq!(
        (view.api_backend.value, view.api_backend.source),
        (ApiBackend::ChatCompletions, FieldSource::ProxyRow)
    );
}

#[test]
fn b5ixm_provider_only_backends_match_resolver_and_authority() {
    use crate::agent::model_providers::ModelProviderConfig;
    for (feed, feed_wire) in b5ixm_backend_cases() {
        for (backend, _) in b5ixm_backend_cases() {
            let mut cfg = b5ixm_config();
            cfg.model_providers.insert(
                "b5ixm-provider".into(),
                ModelProviderConfig {
                    api_backend: Some(backend.clone()),
                    ..Default::default()
                },
            );
            cfg.config_models.insert(
                "b5ixm-provider-row".into(),
                ConfigModelOverride {
                    model_provider: Some("b5ixm-provider".into()),
                    ..Default::default()
                },
            );
            let rows = b5ixm_prefetched(vec![
                serde_json::json!({"id": "b5ixm-provider-row", "apiBackend": feed_wire}),
            ]);
            let resolved = resolve_model_list(&cfg, Some(rows.clone()));
            let entry = &resolved["b5ixm-provider-row"];
            assert_eq!(
                entry.info.api_backend, backend,
                "provider-only backend must beat {feed:?}"
            );
            let view = model_authority_view(&cfg, "b5ixm-provider-row", &Some(rows), entry);
            assert_eq!(
                (view.api_backend.value, view.api_backend.source),
                (backend, FieldSource::Config),
                "provider-only backend authority must expand the same defaults as the resolver"
            );
        }
    }
}

#[test]
fn b5ixm_explicit_model_backends_win_over_provider_defaults() {
    use crate::agent::model_providers::ModelProviderConfig;
    for (backend, _) in b5ixm_backend_cases() {
        for (provider, _) in b5ixm_backend_cases() {
            let mut cfg = b5ixm_config();
            cfg.model_providers.insert(
                "b5ixm-provider".into(),
                ModelProviderConfig {
                    api_backend: Some(provider),
                    ..Default::default()
                },
            );
            cfg.config_models.insert(
                "claude-b5ixm-user".into(),
                ConfigModelOverride {
                    model_provider: Some("b5ixm-provider".into()),
                    api_backend: Some(backend.clone()),
                    ..Default::default()
                },
            );
            let rows = b5ixm_prefetched(vec![
                serde_json::json!({"id": "claude-b5ixm-user", "apiBackend": "messages"}),
            ]);
            let resolved = resolve_model_list(&cfg, Some(rows.clone()));
            let entry = &resolved["claude-b5ixm-user"];
            assert_eq!(entry.info.api_backend, backend);
            let view = model_authority_view(&cfg, "claude-b5ixm-user", &Some(rows), entry);
            assert_eq!(
                (view.api_backend.value, view.api_backend.source),
                (backend.clone(), FieldSource::Config)
            );
        }
    }
}

#[test]
fn b5ixm_missing_provider_and_non_claude_family_controls() {
    let mut cfg = b5ixm_config();
    cfg.config_models.insert(
        "b5ixm-missing-provider".into(),
        ConfigModelOverride {
            model_provider: Some("not-configured".into()),
            ..Default::default()
        },
    );
    let rows = b5ixm_prefetched(vec![
        serde_json::json!({"id": "b5ixm-missing-provider", "apiBackend": "messages"}),
        serde_json::json!({"id": "b5ixm-other"}),
        serde_json::json!({"id": "gpt-5.6-b5ixm-family"}),
        serde_json::json!({"id": "b5ixm-explicit-family", "modelFamily": "anthropic"}),
        serde_json::json!({"id": "claude-b5ixm-other-family", "modelFamily": "openai"}),
    ]);
    let resolved = resolve_model_list(&cfg, Some(rows.clone()));
    for (id, backend, source) in [
        (
            "b5ixm-missing-provider",
            ApiBackend::Messages,
            FieldSource::ProxyRow,
        ),
        (
            "b5ixm-other",
            ApiBackend::ChatCompletions,
            FieldSource::BuiltIn,
        ),
        (
            "gpt-5.6-b5ixm-family",
            ApiBackend::Responses,
            FieldSource::CatalogInference,
        ),
        (
            "b5ixm-explicit-family",
            ApiBackend::Messages,
            FieldSource::CatalogInference,
        ),
        (
            "claude-b5ixm-other-family",
            ApiBackend::ChatCompletions,
            FieldSource::BuiltIn,
        ),
    ] {
        assert_eq!(
            resolved[id].info.api_backend, backend,
            "{id}: resolved family controls backend inference"
        );
        let view = model_authority_view(&cfg, id, &Some(rows.clone()), &resolved[id]);
        assert_eq!(
            (view.api_backend.value, view.api_backend.source),
            (backend, source),
            "{id}: authority follows actual resolution"
        );
    }
    assert_eq!(
        resolved["gpt-5.6-b5ixm-family"]
            .info
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("codex")
    );
    assert_eq!(
        resolved["b5ixm-explicit-family"]
            .info
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("anthropic")
    );
    assert_eq!(
        resolved["claude-b5ixm-other-family"]
            .info
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("openai")
    );
    let mut endpoints = b5ixm_config();
    endpoints.endpoints.default_api_backend = Some(ApiBackend::Responses);
    assert_eq!(
        resolve_model_list(&endpoints, Some(rows))["b5ixm-other"]
            .info
            .api_backend,
        ApiBackend::Responses
    );
}

#[test]
fn b5ixm_backend_parser_selection_controls() {
    for (fields, expected) in [
        (
            serde_json::json!({"apiBackend": "responses", "api_backend": "messages"}),
            ApiBackend::Responses,
        ),
        (
            serde_json::json!({"apiBackend": null, "api_backend": "messages"}),
            ApiBackend::Messages,
        ),
        (
            serde_json::json!({"apiBackend": 7, "api_backend": "messages"}),
            ApiBackend::Messages,
        ),
        (
            serde_json::json!({"apiBackend": "unknown", "api_backend": "messages"}),
            ApiBackend::ChatCompletions,
        ),
        (
            serde_json::json!({"apiBackend": "", "api_backend": "messages"}),
            ApiBackend::ChatCompletions,
        ),
        (
            serde_json::json!({"api_backend": "chat_completions"}),
            ApiBackend::ChatCompletions,
        ),
        (serde_json::json!({}), ApiBackend::ChatCompletions),
    ] {
        let mut row = fields;
        row["id"] = serde_json::json!("b5ixm-parser");
        let parsed = crate::remote::client::parse_remote_model_value(
            &row,
            "https://backend.example/v1",
            &IndexMap::new(),
        )
        .unwrap();
        assert_eq!(
            parsed.api_backend, expected,
            "{row}: parser selection unchanged"
        );
        assert_eq!(ModelInfo::from_config(&parsed).api_backend, expected);
    }
}

#[test]
fn b5ixm_observation_survives_config_hydration_and_user_override() {
    for (backend, wire) in b5ixm_backend_cases() {
        let row = serde_json::json!({"id": "claude-b5ixm-provenance", "apiBackend": wire});
        let parsed = crate::remote::client::parse_remote_model_value(
            &row,
            "https://backend.example/v1",
            &IndexMap::new(),
        )
        .unwrap();
        assert_eq!(parsed.feed_api_backend, Some(backend.clone()));
        let json = serde_json::to_value(&parsed).unwrap();
        let reread: ModelEntryConfig = serde_json::from_value(json).unwrap();
        assert_eq!(reread.feed_api_backend, Some(backend.clone()));
        let info = ModelInfo::from_config(&reread);
        assert_eq!(info.feed_api_backend, Some(backend.clone()));
        let map = crate::agent::remote_config::build_prefetched_map(vec![reread], None);
        let mut cfg = b5ixm_config();
        cfg.config_models.insert(
            "claude-b5ixm-provenance".into(),
            ConfigModelOverride {
                api_backend: Some(ApiBackend::Responses),
                ..Default::default()
            },
        );
        let resolved = resolve_model_list(&cfg, Some(map.clone()));
        assert_eq!(
            (
                resolved["claude-b5ixm-provenance"]
                    .info
                    .feed_api_backend
                    .clone(),
                resolved["claude-b5ixm-provenance"].info.api_backend.clone()
            ),
            (Some(backend), ApiBackend::Responses)
        );
        let view = model_authority_view(
            &cfg,
            "claude-b5ixm-provenance",
            &Some(map),
            &resolved["claude-b5ixm-provenance"],
        );
        assert_eq!(
            (view.api_backend.value, view.api_backend.source),
            (ApiBackend::Responses, FieldSource::Config)
        );
    }
    let row = serde_json::json!({"id": "claude-b5ixm-absent"});
    let parsed = crate::remote::client::parse_remote_model_value(
        &row,
        "https://backend.example/v1",
        &IndexMap::new(),
    )
    .unwrap();
    assert_eq!(parsed.feed_api_backend, None);
    let json = serde_json::to_value(&parsed).unwrap();
    assert!(json.get("feed_api_backend").is_none());
    let info = ModelInfo::from_config(&parsed);
    assert!(
        serde_json::to_value(info)
            .unwrap()
            .get("feed_api_backend")
            .is_none()
    );
    assert_eq!(
        ModelInfo::fallback("claude-b5ixm-fallback").feed_api_backend,
        None
    );
    for entry in default_model_entries(&b5ixm_config().endpoints).values() {
        assert_eq!(
            entry.info.feed_api_backend, None,
            "bundled rows are not live feed observations"
        );
    }
}

#[test]
fn b5ixm_observation_alias_selection_preserves_valid_explicit_defaults() {
    for (fields, observation) in [
        (
            serde_json::json!({"apiBackend": "chat_completions", "api_backend": "messages"}),
            Some(ApiBackend::ChatCompletions),
        ),
        (
            serde_json::json!({"apiBackend": null, "api_backend": "responses"}),
            Some(ApiBackend::Responses),
        ),
        (
            serde_json::json!({"apiBackend": 7, "api_backend": "messages"}),
            Some(ApiBackend::Messages),
        ),
        (
            serde_json::json!({"apiBackend": "unknown", "api_backend": "messages"}),
            None,
        ),
        (
            serde_json::json!({"apiBackend": "", "api_backend": "messages"}),
            None,
        ),
        (
            serde_json::json!({"api_backend": "chat_completions"}),
            Some(ApiBackend::ChatCompletions),
        ),
        (serde_json::json!({}), None),
    ] {
        let mut row = fields;
        row["id"] = serde_json::json!("b5ixm-observation");
        let parsed = crate::remote::client::parse_remote_model_value(
            &row,
            "https://backend.example/v1",
            &IndexMap::new(),
        )
        .unwrap();
        assert_eq!(
            parsed.feed_api_backend, observation,
            "{row}: feed presence follows current string-selection semantics"
        );
        assert_eq!(parsed.api_backend, observation.clone().unwrap_or_default());
    }
}

#[test]
fn b5ixm_provider_only_config_rows_match_backend_authority() {
    use crate::agent::model_providers::ModelProviderConfig;
    for (backend, _) in b5ixm_backend_cases() {
        let mut cfg = b5ixm_config();
        cfg.endpoints.models_base_url = Some("https://backend.example/v1".into());
        cfg.model_providers.insert(
            "b5ixm-provider".into(),
            ModelProviderConfig {
                api_backend: Some(backend.clone()),
                ..Default::default()
            },
        );
        cfg.config_models.insert(
            "b5ixm-config-only".into(),
            ConfigModelOverride {
                model_provider: Some("b5ixm-provider".into()),
                ..Default::default()
            },
        );
        let resolved = resolve_model_list(&cfg, None);
        let view = model_authority_view(
            &cfg,
            "b5ixm-config-only",
            &None,
            &resolved["b5ixm-config-only"],
        );
        assert_eq!(
            (
                resolved["b5ixm-config-only"].info.api_backend.clone(),
                view.api_backend.value,
                view.api_backend.source
            ),
            (backend.clone(), backend, FieldSource::Config)
        );
    }
}

#[test]
fn b5ixm_gpt_codex_family_reaches_actual_sampler_config() {
    let cfg = b5ixm_config();
    let rows = b5ixm_prefetched(vec![serde_json::json!({"id": "gpt-5.6-b5ixm-sampler"})]);
    let resolved = resolve_model_list(&cfg, Some(rows));
    let entry = &resolved["gpt-5.6-b5ixm-sampler"];
    let sampler = sampling_config_for_model(
        entry,
        resolve_credentials(entry, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(
        sampler
            .model_family
            .map(xai_grok_sampling_types::ModelFamily::as_str),
        Some("codex")
    );
    assert_eq!(sampler.api_backend, ApiBackend::Responses);
}

#[test]
fn b5ixm_user_schema_excludes_internal_feed_observation() {
    let schema = crate::agent::config_schema::config_schema_value();
    let generated = serde_json::to_string(&schema).unwrap();
    assert!(
        !generated.contains("feed_api_backend"),
        "internal feed provenance is not a user configuration knob"
    );
    let override_json = serde_json::to_value(ConfigModelOverride::default()).unwrap();
    assert!(override_json.get("feed_api_backend").is_none());
}

#[test]
fn resolved_credentials_retain_backend_provenance() {
    for backend in [
        ApiBackend::ChatCompletions,
        ApiBackend::Responses,
        ApiBackend::Messages,
    ] {
        let mut info = ModelInfo::fallback("credential-provenance");
        info.api_backend = backend.clone();
        info.base_url = "https://provenance.example/v1".into();
        let entry = ModelEntry {
            info,
            api_key: Some("provenance-key".into()),
            env_key: None,
            auth_provider: None,
            api_base_url: None,
            mtls_cert_dir: None,
        };
        let resolved = resolve_credentials(&entry, None);
        assert_eq!(
            (resolved.api_backend, resolved.base_url, resolved.api_key),
            (
                backend,
                "https://provenance.example/v1".to_string(),
                Some("provenance-key".into())
            ),
            "credential resolution must retain the actual backend along with URL/key provenance"
        );
    }
}

fn row_swap_replacement_rows() -> Vec<&'static crate::models::DefaultModelEntry> {
    let required = [
        "claude-opus-5.5",
        "claude-sonnet-5.5",
        "gpt-6-luna",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
        "grok-4.7",
    ];
    let rows: Vec<_> = crate::models::default_model_rows()
        .iter()
        .filter(|row| required.contains(&row.id.as_deref().unwrap_or(&row.model)))
        .collect();
    assert_eq!(
        rows.iter()
            .map(|row| row.id.as_deref().unwrap_or(&row.model))
            .collect::<Vec<_>>(),
        required,
        "the matrix must cover every Messages and Responses row"
    );
    rows
}

fn row_swap_config(source: &str) -> Config {
    let raw = toml::from_str(source).expect("row-swap config fixture parses");
    let mut cfg = Config::new_from_toml_cfg(&raw).expect("row-swap config resolves");
    cfg.endpoints.models_base_url = None;
    cfg.endpoints.models_list_url = None;
    cfg.endpoints.default_api_backend = None;
    cfg.endpoints.default_model_family = None;
    cfg
}

fn row_swap_prefetched(
    live: &serde_json::Value,
    baked: &IndexMap<String, crate::remote::client::BakedCapRow>,
) -> IndexMap<String, ModelEntry> {
    let parsed =
        crate::remote::client::parse_remote_model_value(live, "https://catalog.example/v1", baked)
            .expect("row-swap live fixture parses");
    crate::agent::remote_config::fetch::build_prefetched_map(vec![parsed], None)
}

#[test]
fn row_swap_q36i_all_replacements_resolve() {
    let actual_baked = crate::remote::client::baked_cap_rows();
    let rows = row_swap_replacement_rows();
    let cfg = row_swap_config("");
    let offline = resolve_model_list(&cfg, None);
    for row in &rows {
        let key = row.id.as_deref().unwrap_or(&row.model);
        let (expected, mode) = match key {
            "claude-opus-5.5" | "claude-sonnet-5.5" => (true, ToolSearchMode::Client),
            "gpt-6-luna" | "gpt-6.1-sol" | "gpt-6.1-terra" => (true, ToolSearchMode::Client),
            "grok-4.7" => (false, ToolSearchMode::Off),
            _ => unreachable!("unexpected catalog key {key}"),
        };
        assert_eq!(
            row.supports_search_tool,
            Some(expected),
            "{key}: actual bake"
        );
        assert_eq!(actual_baked[key].supports_search_tool, Some(expected));
        let live = serde_json::json!({"id": key, "model": row.model});
        let resolved = resolve_model_list(&cfg, Some(row_swap_prefetched(&live, &actual_baked)));
        for entry in [&offline[key], &resolved[key]] {
            assert_eq!(
                entry.info.supports_search_tool, expected,
                "{key}: admission"
            );
            assert_eq!(entry.info.tool_search, mode, "{key}: effective mode");
            let sampler = resolve_sampling(entry, None);
            assert_eq!(
                sampler.route.unwrap().wire_capabilities.tool_search,
                mode,
                "{key}: bound mode"
            );
        }
        assert_eq!(
            resolved[key].info.context_window,
            actual_baked[key].context_window.unwrap()
        );
        assert_eq!(
            resolved[key].info.max_completion_tokens,
            actual_baked[key].max_completion_tokens
        );
        assert_eq!(
            (
                resolved[key].info.feed_max_input_tokens,
                resolved[key].info.feed_max_output_tokens
            ),
            (None, None)
        );
        for configured in [None, Some(false), Some(true)] {
            let source = configured.map_or_else(String::new, |flag| {
                format!("[model.\"{key}\"]\nsupports_search_tool = {flag}\n")
            });
            let cfg = row_swap_config(&source);
            assert_eq!(
                cfg.config_models
                    .get(key)
                    .and_then(|entry| entry.supports_search_tool),
                configured
            );
            assert_eq!(
                resolve_model_list(&cfg, None)[key]
                    .info
                    .supports_search_tool,
                configured.unwrap_or(expected)
            );
            for observed in [None, Some(false), Some(true)] {
                let table = [(
                    key.to_owned(),
                    crate::remote::client::BakedCapRow {
                        supports_search_tool: observed,
                        tool_search: None,
                        ..actual_baked[key]
                    },
                )]
                .into_iter()
                .collect();
                for alias in ["supportsSearchTool", "supports_search_tool"] {
                    for (value, live_observed) in [
                        (None, None),
                        (Some(serde_json::Value::Null), None),
                        (Some(serde_json::json!(false)), Some(false)),
                        (Some(serde_json::json!(true)), Some(true)),
                        (Some(serde_json::json!("false")), None),
                    ] {
                        let mut live = serde_json::json!({"id": key, "model": row.model});
                        if let Some(value) = value {
                            live[alias] = value;
                        }
                        let prefetched = row_swap_prefetched(&live, &table);
                        let parsed_expected = live_observed.or(observed).unwrap_or(false);
                        assert_eq!(prefetched[key].info.supports_search_tool, parsed_expected);
                        let resolved = resolve_model_list(&cfg, Some(prefetched));
                        assert_eq!(
                            resolved[key].info.supports_search_tool,
                            configured.unwrap_or(parsed_expected),
                            "{key}/{alias}/{live_observed:?}/{observed:?}/{configured:?}"
                        );
                        assert_eq!(resolved[key].info.model, row.model);
                    }
                }
            }
        }
    }
    // A synthetic twin still uses its own id for catalog lookup. The removed
    // 1M rows no longer supply that fixture in the embedded catalog.
    let twin_id = "gpt-6.1-sol-1m";
    let model = "gpt-6.1-sol";
    assert!(!actual_baked.contains_key(twin_id));
    for flag in [false, true] {
        let mut table = actual_baked.clone();
        table.insert(
            twin_id.into(),
            crate::remote::client::BakedCapRow {
                supports_search_tool: Some(flag),
                tool_search: None,
                ..actual_baked[model]
            },
        );
        let live = serde_json::json!({"id": twin_id, "model": model});
        let resolved = resolve_model_list(&cfg, Some(row_swap_prefetched(&live, &table)));
        assert_eq!(resolved[twin_id].info.supports_search_tool, flag);
        assert_eq!(resolved[twin_id].info.model, model);
    }
}

#[test]
fn gemini_search_fills_omitted_modes_and_respects_live_flags() {
    let baked = crate::remote::client::baked_cap_rows();
    let cfg = row_swap_config("");
    for key in [
        "gemini-3.1-pro-preview",
        "gemini-3.8-flash",
        "gemini-4-argon",
        "gemini-4-carbon",
        "gemini-helium",
    ] {
        let client = matches!(
            key,
            "gemini-3.8-flash" | "gemini-4-carbon" | "gemini-helium"
        );
        assert_eq!(baked[key].supports_search_tool, Some(false));
        assert_eq!(
            baked[key].tool_search,
            client.then_some(ToolSearchMode::Client)
        );
        for backend in [None, Some("interactions")] {
            for (flag, mode, enabled) in [
                (None, None, client),
                (Some(false), None, false),
                (Some(true), None, true),
                (Some(true), Some("off"), false),
                (Some(false), Some("client"), true),
            ] {
                let mut live = serde_json::json!({"id": key});
                if let Some(backend) = backend {
                    live["apiBackend"] = backend.into();
                }
                if let Some(flag) = flag {
                    live["supportsSearchTool"] = flag.into();
                }
                if let Some(mode) = mode {
                    live["toolSearch"] = mode.into();
                }
                let resolved = resolve_model_list(&cfg, Some(row_swap_prefetched(&live, &baked)));
                let entry = &resolved[key];
                let expected = if enabled {
                    ToolSearchMode::Client
                } else {
                    ToolSearchMode::Off
                };
                assert_eq!(entry.info.api_backend, ApiBackend::Interactions, "{live}");
                assert_eq!(entry.info.tool_search, expected, "{live}");
                assert_eq!(entry.info.supports_search_tool, enabled, "{live}");
                let sampler = resolve_sampling(entry, None);
                assert_eq!(
                    sampler.route.unwrap().wire_capabilities.tool_search,
                    expected,
                    "{live}"
                );
            }
        }
    }
}

#[test]
fn row_swap_header_precedence_preserves_omissions() {
    use std::collections::BTreeMap;
    use xai_grok_sampling_types::AnthropicBeta;

    let baked = crate::remote::client::baked_cap_rows();
    for key in ["claude-opus-5.5", "claude-sonnet-5.5"] {
        for (live_case, live_headers) in [
            ("absent", None),
            ("empty", Some(serde_json::json!({}))),
            ("other", Some(serde_json::json!({"X-Live": "live-only"}))),
            (
                "beta",
                Some(serde_json::json!({"Anthropic-Beta": "live-beta", "X-Live": "live-only"})),
            ),
        ] {
            for (model_case, model_source) in [
                ("absent", String::new()),
                ("empty", format!("[model.\"{key}\".extra_headers]\n")),
                (
                    "other",
                    format!("[model.\"{key}\".extra_headers]\n\"X-Model\" = \"model-only\"\n"),
                ),
                (
                    "typed",
                    format!(
                        "[model.\"{key}\"]\nwire_capabilities = {{ anthropic_betas = ['effort-2025-11-24'] }}\nextra_headers = {{ X-Model = 'model-only' }}\n"
                    ),
                ),
                (
                    "disabled",
                    format!("[model.\"{key}\".wire_capabilities]\nanthropic_betas = []\n"),
                ),
            ] {
                for global in [false, true] {
                    let global_source = if global {
                        "[models.extra_headers]\n\"x-live\" = \"global-live\"\n\"x-model\" = \"global-model\"\n\"X-Global\" = \"global-only\"\n"
                    } else {
                        ""
                    };
                    let mut cfg = row_swap_config(&format!("{model_source}\n{global_source}"));
                    if global {
                        // Catch late insertion even when the TOML parser was bypassed.
                        cfg.models
                            .extra_headers
                            .insert("ANTHROPIC-BETA".into(), "global-beta".into());
                    }
                    assert!(!cfg.endpoints.has_custom_endpoint());
                    let mut live = serde_json::json!({"id": key, "model": key});
                    if let Some(headers) = &live_headers {
                        live["extraHeaders"] = headers.clone();
                    }
                    let prefetched = row_swap_prefetched(&live, &baked);
                    assert_eq!(
                        prefetched[key].info.extra_headers.is_empty(),
                        matches!(live_case, "absent" | "empty")
                    );
                    let resolved = resolve_model_list(&cfg, Some(prefetched));
                    let sampler = resolve_sampling(&resolved[key], None);
                    let route = sampler.route.as_ref().unwrap();
                    let expected_betas = match model_case {
                        "typed" => vec![AnthropicBeta::Effort],
                        "disabled" => vec![],
                        _ => catalog_betas().to_vec(),
                    };
                    assert_eq!(
                        route.wire_capabilities.anthropic_betas, expected_betas,
                        "{key}/{live_case}/{model_case}/{global}"
                    );
                    let effective = &sampler.extra_headers;
                    assert!(effective.values().all(|value| !value.trim().is_empty()));
                    let normalized: BTreeMap<_, _> = effective
                        .iter()
                        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
                        .collect();
                    assert_eq!(
                        normalized.len(),
                        effective.len(),
                        "{key}: no case-variant duplicates"
                    );
                    assert!(!normalized.contains_key("anthropic-beta"));
                    let inherited = matches!(model_case, "absent" | "empty" | "disabled");
                    let expected_live = if inherited && matches!(live_case, "other" | "beta") {
                        Some("live-only")
                    } else {
                        global.then_some("global-live")
                    };
                    let expected_model = if inherited {
                        global.then_some("global-model")
                    } else {
                        Some("model-only")
                    };
                    let expected: BTreeMap<_, _> = [
                        ("x-live", expected_live),
                        ("x-model", expected_model),
                        ("x-global", global.then_some("global-only")),
                    ]
                    .into_iter()
                    .filter_map(|(name, value)| {
                        value.map(|value| (name.to_owned(), value.to_owned()))
                    })
                    .collect();
                    assert_eq!(
                        normalized, expected,
                        "{key}/{live_case}/{model_case}/{global}"
                    );
                }
            }
        }
    }
}

#[test]
fn raw_beta_config_and_invalid_typed_declarations_are_rejected() {
    for section in [r#"model."claude-sonnet-5.5""#, "model_providers.example"] {
        for headers in ["extra_headers", "env_http_headers"] {
            let source = format!("[{section}.{headers}]\n'aNtHrOpIc-BeTa' = 'legacy'\n");
            let raw = toml::from_str(&source).unwrap();
            let error = Config::new_from_toml_cfg(&raw).expect_err("reserved beta header");
            assert!(
                error.contains("wire_capabilities.anthropic_betas"),
                "{error}"
            );
        }
    }
    for (key, betas) in [
        ("claude-sonnet-5.5", "['unknown']"),
        (
            "claude-opus-5.5",
            "['effort-2025-11-24', 'effort-2025-11-24']",
        ),
        ("gpt-6.1-terra", "['effort-2025-11-24']"),
    ] {
        let source = format!("[model.\"{key}\".wire_capabilities]\nanthropic_betas = {betas}\n");
        let raw = toml::from_str(&source).unwrap();
        let error = Config::new_from_toml_cfg(&raw).expect_err("invalid beta declaration");
        assert!(
            error.contains("wire_capabilities") && error.contains(key),
            "{error}"
        );
    }
}

#[test]
fn row_swap_sol_non_donor_keeps_wire_semantics() {
    let baked = crate::remote::client::baked_cap_rows();
    let empty = IndexMap::new();
    let cfg = row_swap_config("");
    let seed = default_model_entries(&cfg.endpoints);
    for key in ["gpt-6-luna", "gpt-6.1-sol", "gpt-6.1-terra"] {
        assert!(seed.contains_key(key), "{key}: real bundled row");
        assert!(
            !PRE_BAKE_SEED_KEYS.contains(&key),
            "{key}: not a seed donor"
        );
        for table in [&baked, &empty] {
            let live = serde_json::json!({"id": key, "model": key});
            let prefetched = row_swap_prefetched(&live, table);
            let resolved = resolve_model_list(&cfg, Some(prefetched.clone()));
            let entry = &resolved[key];
            assert_eq!(
                (
                    entry
                        .info
                        .model_family
                        .map(xai_grok_sampling_types::ModelFamily::as_str),
                    entry.info.api_backend.clone()
                ),
                (Some("codex"), ApiBackend::Responses)
            );
            assert_eq!(
                entry.info.supports_search_tool,
                table.contains_key(key),
                "only an exact cap row enables the legacy search bit"
            );
            // Upstream 2bdd1d6a config.rs:2843-2858 fills raw placeholders from bundled rows.
            assert_eq!(
                entry.info.context_window.get(),
                table
                    .get(key)
                    .and_then(|row| row.context_window)
                    .map_or(seed[key].info.context_window.get(), |value| value.get()),
                "{key}: q36i caps win; the same-key bundle fills an empty table"
            );
            assert_eq!(
                entry.info.max_completion_tokens,
                table.get(key).and_then(|row| row.max_completion_tokens)
            );
            let view = model_authority_view(&cfg, key, &Some(prefetched), entry);
            // Upstream 2bdd1d6a config.rs:2844,2863-2864 donates the same-key backend too.
            assert_eq!(
                (view.api_backend.value, view.api_backend.source),
                (ApiBackend::Responses, FieldSource::Donor)
            );
            let sampler = sampling_config_for_model(
                entry,
                ResolvedCredentials {
                    route: None,
                    api_backend: entry.info.api_backend.clone(),
                    api_key: None,
                    base_url: "https://catalog.example/v1".to_owned(),
                    auth_type: xai_chat_state::AuthType::ApiKey,
                    auth_scheme: AuthScheme::default(),
                },
                None,
                None,
                None,
                None,
            );
            assert_eq!(
                sampler
                    .model_family
                    .map(xai_grok_sampling_types::ModelFamily::as_str),
                Some("codex")
            );
            assert_eq!(sampler.api_backend, ApiBackend::Responses);
            assert_eq!(sampler.model, key);
            assert_eq!(
                sampler
                    .route
                    .as_ref()
                    .unwrap()
                    .wire_capabilities
                    .responses_framing,
                xai_grok_sampling_types::ResponsesFraming::Standard
            );
            let mut body =
                serde_json::json!({"store": false, "input": [], "tools": [{"type": "web_search"}]});
            xai_grok_sampler::provider::patch_responses_request(
                &mut body,
                sampler.model_family,
                sampler.reasoning_effort,
                sampler.normalize_content_types,
                sampler.ultra_wire_effort,
                &mut xai_grok_sampler::provider::DAnchorState::default(),
            );
            assert_eq!(
                body["tools"],
                serde_json::json!([{"type": "web_search", "external_web_access": true}]),
                "{key}: resolved family must select the Codex wire dialect"
            );
        }
    }
    for (old, wire) in [
        ("claude-opus-5", "claude-opus-5.5"),
        ("claude-opus-5-1m", "claude-opus-5.5"),
        ("claude-sonnet-5", "claude-sonnet-5.5"),
        ("claude-sonnet-5-1m", "claude-sonnet-5.5"),
        ("gpt-5.6-luna", "gpt-6-luna"),
        ("gpt-5.6-sol", "gpt-6.1-sol"),
        ("gpt-5.6-sol-1m", "gpt-6.1-sol"),
        ("gpt-5.6-terra", "gpt-6.1-terra"),
        ("gpt-5.6-terra-1m", "gpt-6.1-terra"),
        ("gpt-6.1-sol-1m", "gpt-6.1-sol"),
        ("claude-opus-5.5-1m", "claude-opus-5.5"),
        ("claude-sonnet-5.5-1m", "claude-sonnet-5.5"),
        ("grok-4.6", "grok-4.7"),
    ] {
        assert!(
            !baked.contains_key(old) && !seed.contains_key(old),
            "{old}: no baked alias"
        );
        for configured in [None, Some(false), Some(true)] {
            let source = configured.map_or_else(String::new, |flag| {
                format!("[model.\"{old}\"]\nsupports_search_tool = {flag}\n")
            });
            let cfg = row_swap_config(&source);
            for live_flag in [None, Some(false), Some(true)] {
                let mut live = serde_json::json!({"id": old, "model": wire});
                if let Some(flag) = live_flag {
                    live["supportsSearchTool"] = flag.into();
                }
                let resolved = resolve_model_list(&cfg, Some(row_swap_prefetched(&live, &baked)));
                assert_eq!(
                    resolved[old].info.supports_search_tool,
                    configured.or(live_flag).unwrap_or(false),
                    "{old}: missing baked key stays off unless live/config explicitly enables it"
                );
                assert!(
                    resolved[old].info.extra_headers.is_empty(),
                    "{old}: no removed-row header donation"
                );
                assert!(
                    resolved[old].info.wire_capabilities.is_none(),
                    "{old}: a shared wire slug cannot donate another id's policy"
                );
            }
        }
    }
}

#[test]
fn grok_47_baked_and_live_paths_keep_class_policy() {
    let cfg = row_swap_config("");
    let seed = default_model_entries(&cfg.endpoints);
    let row = crate::models::default_model_rows()
        .iter()
        .find(|row| row.id.as_deref() == Some("grok-4.7"))
        .expect("Grok 4.7 must ride the embedded catalog");
    assert!(!seed.contains_key("grok-4.6"), "no predecessor alias");
    assert!(!PRE_BAKE_SEED_KEYS.contains(&"grok-4.7"));
    let expected_efforts: Vec<_> = [
        (
            ReasoningEffort::Xhigh,
            "Extra High Effort",
            Some("Highest effort and reasoning level"),
        ),
        (ReasoningEffort::Ultra, "Ultra Effort", None),
        (
            ReasoningEffort::High,
            "High Effort",
            Some("Higher implementation quality with extensive reasoning"),
        ),
        (
            ReasoningEffort::Medium,
            "Medium Effort",
            Some("Balanced effort with standard implementation and testing"),
        ),
        (
            ReasoningEffort::Low,
            "Low Effort",
            Some("Quick, fast implementations"),
        ),
    ]
    .into_iter()
    .map(|(value, label, description)| ReasoningEffortOption {
        id: value.as_str().to_owned(),
        value,
        label: label.to_owned(),
        description: description.map(str::to_owned),
        default: value == ReasoningEffort::High,
    })
    .collect();
    assert_eq!(
        row.reasoning_efforts.as_deref(),
        Some(expected_efforts.as_slice())
    );
    assert_eq!(
        (
            row.supports_search_tool,
            row.wire_capabilities.as_ref().map(|w| w.responses_framing)
        ),
        (
            Some(false),
            Some(xai_grok_sampling_types::ResponsesFraming::Standard)
        )
    );
    let offline = resolve_model_list(&cfg, None);
    for entry in [&seed["grok-4.7"], &offline["grok-4.7"]] {
        let info = &entry.info;
        assert_eq!(
            (
                &info.model,
                info.name.as_deref(),
                info.system_prompt_label.as_deref()
            ),
            (&"grok-4.7".to_owned(), Some("Grok 4.7"), Some("Grok 4.7"))
        );
        assert_eq!(
            (info.context_window.get(), info.max_completion_tokens),
            (524_288, Some(524_288))
        );
        assert_eq!(
            (
                info.api_backend.clone(),
                info.model_family
                    .map(xai_grok_sampling_types::ModelFamily::as_str)
            ),
            (ApiBackend::Responses, Some("xai"))
        );
        assert_eq!(info.reasoning_efforts, expected_efforts);
        assert_eq!(
            (info.supports_reasoning_effort, info.reasoning_effort),
            (true, Some(ReasoningEffort::High))
        );
        assert_eq!(
            (
                info.multi_agent_v2,
                info.strict_responses_input,
                info.supports_search_tool,
                info.supports_backend_search,
                info.wire_capabilities.as_ref().is_some_and(
                    |w| w.responses_framing == xai_grok_sampling_types::ResponsesFraming::Lite
                )
            ),
            (Some(false), false, false, false, false)
        );
        assert!(info.extra_headers.is_empty());
        assert_eq!(info.cache_ttl, None);
        assert_eq!(info.auto_compact_threshold_percent, Some(80));
        assert_eq!(info.compaction_at_tokens, row.compaction_at_tokens);
        assert_eq!(info.compactions_remaining, row.compactions_remaining);
    }
    let baked = crate::remote::client::baked_cap_rows();
    let live = serde_json::json!({"id": "grok-4.7"});
    let prefetched = row_swap_prefetched(&live, &baked);
    let resolved = resolve_model_list(&cfg, Some(prefetched.clone()));
    let entry = &resolved["grok-4.7"];
    assert_eq!(
        (
            entry.info.context_window.get(),
            entry.info.max_completion_tokens
        ),
        (524_288, Some(524_288))
    );
    assert_eq!(
        (
            entry.info.feed_max_input_tokens,
            entry.info.feed_max_output_tokens
        ),
        (None, None)
    );
    assert_eq!(
        (
            entry.info.api_backend.clone(),
            entry
                .info
                .model_family
                .map(xai_grok_sampling_types::ModelFamily::as_str)
        ),
        (ApiBackend::Responses, Some("xai"))
    );
    assert!(!entry.info.supports_search_tool);
    assert_eq!(
        entry.info.reasoning_efforts,
        xai_grok_sampling_types::catalog_wire::infer_reasoning_efforts("grok-4.7")
    );
    assert_eq!(
        entry
            .info
            .reasoning_efforts
            .iter()
            .map(|effort| effort.value)
            .collect::<Vec<_>>(),
        [
            ReasoningEffort::Xhigh,
            ReasoningEffort::High,
            ReasoningEffort::Medium,
            ReasoningEffort::Low
        ]
    );
    let view = model_authority_view(&cfg, "grok-4.7", &Some(prefetched), entry);
    assert_eq!(view.api_backend.source, FieldSource::Donor);
    assert_ne!(view.context_window.source, FieldSource::Donor);
    assert_eq!(view.context_window.value, entry.info.context_window);
    // The shared matrix exercises every tri-state, alias and config override for this row.
    assert!(
        row_swap_replacement_rows()
            .iter()
            .any(|row| row.id.as_deref() == Some("grok-4.7"))
    );
    row_swap_q36i_all_replacements_resolve();
}

#[test]
fn grok_47_rename_retires_all_baked_donors() {
    let mut cfg = row_swap_config("");
    let seed = default_model_entries(&cfg.endpoints);
    let active: Vec<_> = PRE_BAKE_SEED_KEYS
        .into_iter()
        .filter(|key| seed.contains_key(*key))
        .collect();
    assert!(
        active.is_empty(),
        "final bake must retire every historical donor: {active:?}"
    );
    assert!(seed.contains_key("grok-4.7"));
    for key in PRE_BAKE_SEED_KEYS {
        assert!(!seed.contains_key(key), "{key}: historical seed is absent");
    }
    for endpoint in [None, Some(777_777)] {
        cfg.endpoints.default_context_window = endpoint;
        cfg.endpoints.default_api_backend = Some(ApiBackend::Messages);
        for key in ["grok-4.6", "grok-4.7"] {
            let rows = IndexMap::from([(
                key.to_owned(),
                prefetch_model_entry(key, DEFAULT_CONTEXT_WINDOW, ApiBackend::default()),
            )]);
            let resolved = resolve_model_list(&cfg, Some(rows.clone()));
            let entry = &resolved[key];
            let view = model_authority_view(&cfg, key, &Some(rows), entry);
            let donor = seed.get(key);
            // Upstream 2bdd1d6a config.rs:2843-2858 retains current same-key donors after renames.
            let expected_window = donor.map_or(endpoint.unwrap_or(256_000), |entry| {
                entry.info.context_window.get()
            });
            assert_eq!(
                (
                    entry.info.context_window.get(),
                    view.context_window.value.get(),
                    view.context_window.source
                ),
                (
                    expected_window,
                    expected_window,
                    if donor.is_some() {
                        FieldSource::Donor
                    } else if endpoint.is_some() {
                        FieldSource::EndpointDefaults
                    } else {
                        FieldSource::BuiltIn
                    }
                )
            );
            // Upstream 2bdd1d6a config.rs:2844,2863-2864 preserves donor backend authority.
            assert_eq!(
                (
                    entry.info.api_backend.clone(),
                    view.api_backend.value,
                    view.api_backend.source
                ),
                (
                    ApiBackend::Responses,
                    ApiBackend::Responses,
                    if donor.is_some() {
                        FieldSource::Donor
                    } else {
                        FieldSource::CatalogInference
                    }
                )
            );
            assert_eq!(
                entry
                    .info
                    .model_family
                    .map(xai_grok_sampling_types::ModelFamily::as_str),
                Some("xai")
            );
        }
        let baked = crate::remote::client::baked_cap_rows();
        assert!(!baked.contains_key("grok-4.6"));
        let parsed = row_swap_prefetched(&serde_json::json!({"id": "grok-4.7"}), &baked);
        let resolved = resolve_model_list(&cfg, Some(parsed));
        assert_eq!(
            resolved["grok-4.7"].info.context_window.get(),
            524_288,
            "actual q36i backfill is distinct from raw placeholder donation"
        );
    }
}

#[test]
#[serial]
fn grok_47_rename_keeps_auxiliary_defaults_and_catalog_guard() {
    use crate::config::{ModelOverrideConfig, PromptSuggestModelPin as Pin};
    use crate::session::helpers::prompt_suggest::effective_suggest_model;

    let _env: Vec<_> = [
        "GROK_WEB_SEARCH_MODEL",
        "GROK_SESSION_SUMMARY_MODEL",
        "GROK_IMAGE_DESCRIPTION_MODEL",
        "GROK_PROMPT_SUGGESTIONS_MODEL",
    ]
    .into_iter()
    .map(EnvGuard::unset)
    .collect();
    let raw: toml::Value = toml::from_str("").unwrap();
    let defaults = ModelOverrideConfig::resolve(None, None, &raw, None);
    assert_eq!(
        crate::models::default_image_description_model(),
        "gpt-6.1-terra"
    );
    assert_eq!(defaults.image_description.as_deref(), Some("gpt-6.1-terra"));
    assert_eq!(defaults.prompt_suggestion, Pin::Unpinned);
    let cfg = row_swap_config("");
    let catalog = resolve_model_list(&cfg, None);
    let in_catalog = |key: &str| catalog.contains_key(key);
    for off in [false, true] {
        for pin in [Pin::Env("grok-4.6".into()), Pin::Pinned("grok-4.6".into())] {
            assert_eq!(
                effective_suggest_model(
                    &pin,
                    Some("grok-4.7"),
                    Some("gpt-6.1-terra"),
                    off,
                    in_catalog
                ),
                None,
                "removed explicit Grok prompt pin must not alias or fall back"
            );
        }
        assert_eq!(
            effective_suggest_model(
                &Pin::Unpinned,
                Some("grok-4.6"),
                Some("grok-4.7"),
                off,
                in_catalog
            ),
            None,
            "removed client hint must not alias or fall back"
        );
        for pin in [Pin::Env("grok-4.7".into()), Pin::Pinned("grok-4.7".into())] {
            assert_eq!(
                effective_suggest_model(&pin, Some("gpt-6.1-terra"), None, off, in_catalog)
                    .as_deref(),
                Some("grok-4.7")
            );
        }
        assert_eq!(
            effective_suggest_model(
                &Pin::Unpinned,
                Some("grok-4.7"),
                Some("gpt-6.1-terra"),
                off,
                in_catalog
            )
            .as_deref(),
            Some("grok-4.7")
        );
        for session in ["gpt-6.1-terra", "grok-4.7"] {
            assert_eq!(
                effective_suggest_model(&Pin::Unpinned, None, Some(session), off, in_catalog)
                    .as_deref(),
                Some(session)
            );
        }
        for session in [None, Some("grok-4.6"), Some("not-catalogued")] {
            assert_eq!(
                effective_suggest_model(&Pin::Unpinned, None, session, off, in_catalog),
                None
            );
        }
    }
    let remote = crate::util::config::RemoteSettings {
        image_description_model: Some("grok-4.6".into()),
        prompt_suggestion_model: Some("grok-4.6".into()),
        ..Default::default()
    };
    let remote_only = ModelOverrideConfig::resolve(None, None, &raw, Some(&remote));
    assert_eq!(remote_only.image_description.as_deref(), Some("grok-4.6"));
    assert_eq!(
        remote_only.prompt_suggestion,
        Pin::Pinned("grok-4.6".into())
    );
    assert_eq!(
        effective_suggest_model(
            &remote_only.prompt_suggestion,
            None,
            Some("gpt-6.1-terra"),
            false,
            in_catalog
        ),
        None
    );
    let local: toml::Value = toml::from_str(
        "[models]\nimage_description = 'grok-4.7'\nprompt_suggestion = 'grok-4.7'\n",
    )
    .unwrap();
    let local_wins = ModelOverrideConfig::resolve(None, None, &local, Some(&remote));
    assert_eq!(local_wins.image_description.as_deref(), Some("grok-4.7"));
    assert_eq!(local_wins.prompt_suggestion, Pin::Pinned("grok-4.7".into()));
    assert_eq!(
        effective_suggest_model(&local_wins.prompt_suggestion, None, None, false, in_catalog)
            .as_deref(),
        Some("grok-4.7")
    );
    {
        let _image = EnvGuard::set("GROK_IMAGE_DESCRIPTION_MODEL", "grok-4.6");
        let _prompt = EnvGuard::set("GROK_PROMPT_SUGGESTIONS_MODEL", "grok-4.6");
        let env_wins = ModelOverrideConfig::resolve(None, None, &local, Some(&remote));
        assert_eq!(
            env_wins.image_description.as_deref(),
            Some("grok-4.6"),
            "explicit image pins are not catalog-guarded or migrated"
        );
        assert_eq!(env_wins.prompt_suggestion, Pin::Env("grok-4.6".into()));
        assert_eq!(
            effective_suggest_model(
                &env_wins.prompt_suggestion,
                None,
                Some("grok-4.7"),
                false,
                in_catalog
            ),
            None
        );
    }
    let old_local: toml::Value = toml::from_str(
        "[models]\nimage_description = 'grok-4.6'\nprompt_suggestion = 'grok-4.6'\n",
    )
    .unwrap();
    let explicit_old = ModelOverrideConfig::resolve(None, None, &old_local, None);
    assert_eq!(explicit_old.image_description.as_deref(), Some("grok-4.6"));
    assert_eq!(
        effective_suggest_model(
            &explicit_old.prompt_suggestion,
            None,
            Some("grok-4.7"),
            false,
            in_catalog
        ),
        None
    );
    let alias = crate::util::config::NON_REASONING_PROMPT_SUGGEST_MODEL;
    assert!(!catalog.contains_key(alias));
    let alias_cfg = row_swap_config(&format!("[model.\"{alias}\"]\nmodel = '{alias}'\n"));
    let with_alias = resolve_model_list(&alias_cfg, None);
    assert_eq!(
        effective_suggest_model(&Pin::Unpinned, None, Some("gpt-6.1-terra"), true, |key| {
            with_alias.contains_key(key)
        })
        .as_deref(),
        Some(alias)
    );
    // An explicit old live/config row remains selectable; removal is not a provider ban.
    let old_cfg = row_swap_config("[model.\"grok-4.6\"]\nmodel = 'grok-4.6'\n");
    let with_old = resolve_model_list(&old_cfg, None);
    assert_eq!(
        effective_suggest_model(&Pin::Pinned("grok-4.6".into()), None, None, false, |key| {
            with_old.contains_key(key)
        })
        .as_deref(),
        Some("grok-4.6")
    );
}

fn test_model_entry(
    model: &str,
    base_url: &str,
    api_key: Option<&str>,
    env_key: Option<&str>,
    api_base_url: Option<&str>,
) -> ModelEntry {
    ModelEntry {
        info: ModelInfo {
            model: model.to_string(),
            base_url: base_url.to_string(),
            context_window: NonZeroU64::new(200_000).unwrap(),
            ..Default::default()
        },
        mtls_cert_dir: None,
        api_key: api_key.map(|s| s.to_string()),
        env_key: env_key.map(EnvKeys::single),
        auth_provider: None,
        api_base_url: api_base_url.map(|s| s.to_string()),
    }
}
#[test]
fn user_override_adds_api_key_to_default_model() {
    let dm = crate::models::default_model();
    let raw_config: toml::Value = toml::from_str(&format!(
        r#"
            [model."{dm}"]
            api_key = "user-custom-api-key"
            "#,
    ))
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
    let resolved = resolve_model_list(&cfg, None);
    let model = resolved.get(dm).expect("model should exist");
    assert_eq!(model.api_key, Some("user-custom-api-key".to_string()));
    assert_eq!(model.info.model, dm);
    assert_eq!(
        model.info.base_url, CLI_CHAT_PROXY_BASE_URL_DEFAULT,
        "base_url should inherit from default, not be stale"
    );
}

/// np-fix-strict-infer (ruling 15 addendum 4): how a resolved row gets
/// `strict_responses_input` when the live catalog row omits the flag.
/// Rows go through the production seam: `parse_remote_model_value` ->
/// `build_prefetched_map` -> `resolve_model_list`.
mod strict_infer {
    use super::*;

    /// Hermetic env: no endpoint override or credential env leaks in.
    /// Callers MUST be `#[serial]`.
    fn hermetic_env() -> Vec<EnvGuard> {
        [
            "GROK_CLI_CHAT_PROXY_BASE_URL",
            "GROK_XAI_API_BASE_URL",
            "GROK_MODELS_BASE_URL",
            "GROK_MODELS_LIST_URL",
        ]
        .iter()
        .map(|key| EnvGuard::unset(key))
        .collect()
    }

    fn stock_cfg() -> Config {
        let cfg = Config::new_from_toml_cfg(&toml::Value::Table(Default::default()))
            .expect("empty config parses");
        assert!(!cfg.endpoints.has_custom_endpoint());
        cfg
    }

    fn custom_endpoint_cfg() -> Config {
        let raw: toml::Value = toml::from_str(
            r#"
                [endpoints]
                models_base_url = "https://models.example.test/v1"
            "#,
        )
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).expect("config parses");
        assert!(cfg.endpoints.has_custom_endpoint());
        cfg
    }

    /// Resolve one live catalog row (exact JSON as the feed sends it).
    fn resolve_row(cfg: &Config, live: serde_json::Value) -> ModelInfo {
        let key = live
            .get("id")
            .and_then(|v| v.as_str())
            .expect("row id")
            .to_owned();
        let parsed = crate::remote::client::parse_remote_model_value(
            &live,
            "https://catalog.example.test/v1",
            &IndexMap::new(),
        )
        .expect("row parses");
        let prefetched =
            crate::agent::remote_config::fetch::build_prefetched_map(vec![parsed], None);
        let resolved = resolve_model_list(cfg, Some(prefetched));
        resolved
            .get(&key)
            .unwrap_or_else(|| panic!("{key} resolves"))
            .info
            .clone()
    }

    /// A live gpt row shaped like a LiteLLM-style `/v1/models` row: no
    /// `apiBackend`, no strict flag, no capability fields.
    fn bare_gpt_row(id: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "object": "model",
            "owned_by": "openai",
            "mode": "responses",
            "max_input_tokens": 272000,
            "max_output_tokens": 128000,
        })
    }

    /// s1 (RED before the fix): a prefetched gpt Responses row with no
    /// flag (and no bundled donor) resolves strict.
    #[test]
    #[serial]
    fn s1_prefetched_gpt_responses_row_without_flag_resolves_strict() {
        let _guards = hermetic_env();
        let cfg = stock_cfg();
        for id in [
            "gpt-6.5-strictinfer",
            "gpt-5.9-strictinfer",
            "o4-strictinfer",
        ] {
            let info = resolve_row(&cfg, bare_gpt_row(id));
            assert_eq!(info.api_backend, ApiBackend::Responses, "{id}: backend");
            assert!(
                info.strict_responses_input,
                "{id}: a gpt Responses row with no flag must resolve strict"
            );
        }
    }

    /// s2 (RED before the fix): on a custom models endpoint (bundled rows
    /// skipped, no donor) a gpt row with no flag resolves strict.
    #[test]
    #[serial]
    fn s2_custom_endpoint_gpt_row_without_flag_resolves_strict() {
        let _guards = hermetic_env();
        let cfg = custom_endpoint_cfg();
        for id in ["gpt-6.1-sol", "gpt-6.5-strictinfer"] {
            let info = resolve_row(&cfg, bare_gpt_row(id));
            assert_eq!(info.api_backend, ApiBackend::Responses, "{id}: backend");
            assert!(
                info.strict_responses_input,
                "{id}: a custom-endpoint gpt Responses row with no flag must resolve strict"
            );
        }
    }

    /// s3 (pin): an explicit `false` on the row stays lenient, in both
    /// spellings, on a donor-less row, on a row whose bundled donor is
    /// strict, and on a custom endpoint.
    #[test]
    #[serial]
    fn s3_explicit_false_stays_lenient() {
        let _guards = hermetic_env();
        for (cfg_name, cfg) in [("stock", stock_cfg()), ("custom", custom_endpoint_cfg())] {
            for id in ["gpt-6.5-strictinfer", "gpt-6.1-sol"] {
                for alias in ["strictResponsesInput", "strict_responses_input"] {
                    let mut live = bare_gpt_row(id);
                    live[alias] = false.into();
                    let info = resolve_row(&cfg, live);
                    assert_eq!(info.api_backend, ApiBackend::Responses, "{cfg_name}/{id}");
                    assert!(
                        !info.strict_responses_input,
                        "{cfg_name}/{id}/{alias}: explicit false must stay lenient"
                    );
                }
            }
        }
    }

    /// s4 (pin): grok and gemini Responses rows with no flag stay lenient,
    /// including bundled slugs on a custom endpoint where no donor exists
    /// (04:09: `grok-4.7` stays lenient). An `api_backend`-only inference
    /// fails here.
    #[test]
    #[serial]
    fn s4_grok_and_gemini_responses_rows_stay_lenient() {
        let _guards = hermetic_env();
        let rows = [
            "grok-4.7",
            "grok-4.9-strictinfer",
            "gemini-3.1-pro-preview",
            "gemini-3.9-strictinfer",
        ];
        for (cfg_name, cfg) in [("stock", stock_cfg()), ("custom", custom_endpoint_cfg())] {
            for id in rows {
                let live = serde_json::json!({
                    "id": id,
                    "object": "model",
                    "apiBackend": "responses",
                    "max_input_tokens": 1000000,
                });
                let info = resolve_row(&cfg, live);
                assert_eq!(info.api_backend, ApiBackend::Responses, "{cfg_name}/{id}");
                assert!(
                    !info.strict_responses_input,
                    "{cfg_name}/{id}: a non-OpenAI Responses row must stay lenient"
                );
            }
        }
    }

    /// s6 (pin, add4 risk carve-out): an `-oss` open-weight gpt slug on the
    /// Responses wire with no flag stays lenient; an explicit `true` wins.
    #[test]
    #[serial]
    fn s6_gpt_oss_responses_row_stays_lenient_unless_flagged() {
        let _guards = hermetic_env();
        for (cfg_name, cfg) in [("stock", stock_cfg()), ("custom", custom_endpoint_cfg())] {
            let live = serde_json::json!({
                "id": "gpt-oss-120b",
                "object": "model",
                "apiBackend": "responses",
            });
            let info = resolve_row(&cfg, live.clone());
            assert_eq!(info.api_backend, ApiBackend::Responses, "{cfg_name}");
            assert!(
                !info.strict_responses_input,
                "{cfg_name}: -oss stays lenient"
            );
            let mut flagged = live;
            flagged["strictResponsesInput"] = true.into();
            assert!(
                resolve_row(&cfg, flagged).strict_responses_input,
                "{cfg_name}: explicit true wins"
            );
        }
    }

    /// s5 (pin): every bundled strict row survives a prefetch of the same
    /// key that omits the flag.
    #[test]
    #[serial]
    fn s5_bundled_strict_row_survives_prefetch_without_flag() {
        let _guards = hermetic_env();
        let cfg = stock_cfg();
        let strict_rows: Vec<_> = crate::models::default_model_rows()
            .iter()
            .filter(|r| r.strict_responses_input == Some(true))
            .collect();
        assert!(!strict_rows.is_empty(), "bundled catalog has strict rows");
        for row in strict_rows {
            let key = row.id.as_deref().unwrap_or(&row.model);
            let live = serde_json::json!({ "id": key, "model": row.model });
            let info = resolve_row(&cfg, live);
            assert!(
                info.strict_responses_input,
                "{key}: bundled strict row must survive a flagless prefetch"
            );
        }
    }
}

/// hs-u1-enum: TOML path. A base_url override does not change grok-4.7's
/// baked `api_backend` or its shipped `tool_search = off`.
#[test]
fn toml_grok_4_7_stays_tool_search_off() {
    let raw: toml::Value = toml::from_str(
        r#"
            [model."grok-4.7"]
            base_url = "https://api.x.ai/v1"
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&raw).expect("base_url override loads");
    assert_eq!(
        cfg.config_models
            .get("grok-4.7")
            .and_then(|model| model.base_url.as_deref()),
        Some("https://api.x.ai/v1"),
        "dotted catalogue id must be a quoted TOML key"
    );
    let resolved = resolve_model_list(&cfg, None);
    let row = resolved.get("grok-4.7").expect("grok-4.7");
    assert_eq!(row.info.tool_search, ToolSearchMode::Off);
    assert_eq!(row.info.api_backend, ApiBackend::Responses);
    assert!(!row.info.supports_search_tool);
    assert_eq!(row.info.base_url, "https://api.x.ai/v1");
}

/// `supports_search_tool = true` maps per wire on the TOML path, and an
/// explicit enum replaces the flag. Messages client search is negotiated at send time.
#[test]
fn toml_tool_search_maps_and_accepts_messages_client() {
    let messages_server: toml::Value = toml::from_str(
        r#"
            [model."claude-opus-5.5"]
            supports_search_tool = true
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&messages_server).expect("unset enum does not error");
    let resolved = resolve_model_list(&cfg, None);
    assert_eq!(
        resolved["claude-opus-5.5"].info.tool_search,
        ToolSearchMode::Server
    );
    assert!(resolved["claude-opus-5.5"].info.supports_search_tool);
    assert_eq!(
        resolved["claude-opus-5.5"].info.api_backend,
        ApiBackend::Messages
    );

    let responses_client: toml::Value = toml::from_str(
        r#"
            [model."grok-4.7"]
            supports_search_tool = true
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&responses_client).expect("responses legacy flag loads");
    let resolved = resolve_model_list(&cfg, None);
    assert_eq!(
        resolved["grok-4.7"].info.tool_search,
        ToolSearchMode::Client,
        "supports_search_tool = true on Responses maps to client"
    );
    assert_eq!(resolved["grok-4.7"].info.api_backend, ApiBackend::Responses);

    let explicit_off: toml::Value = toml::from_str(
        r#"
            [model."gpt-6.1-terra"]
            tool_search = "off"
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&explicit_off).expect("explicit off loads");
    let resolved = resolve_model_list(&cfg, None);
    assert_eq!(
        resolved["gpt-6.1-terra"].info.tool_search,
        ToolSearchMode::Off
    );
    assert!(!resolved["gpt-6.1-terra"].info.supports_search_tool);

    let messages_client: toml::Value = toml::from_str(
        r#"
            [model."claude-opus-5.5"]
            tool_search = "client"
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&messages_client).unwrap();
    let resolved = resolve_model_list(&cfg, None);
    assert_eq!(resolved["claude-opus-5.5"].info.tool_search, ToolSearchMode::Client);
    assert!(resolved["claude-opus-5.5"].info.supports_search_tool);

    let explicit_messages_client: toml::Value = toml::from_str(
        r#"
            [model.custom-messages]
            api_backend = "messages"
            tool_search = "client"
        "#,
    )
    .unwrap();
    Config::new_from_toml_cfg(&explicit_messages_client).unwrap();

    let chat_server: toml::Value = toml::from_str(
        r#"
            [model.custom-chat]
            api_backend = "chat_completions"
            tool_search = "server"
        "#,
    )
    .unwrap();
    let err =
        Config::new_from_toml_cfg(&chat_server).expect_err("chat completions server is rejected");
    assert!(err.contains("custom-chat"), "{err}");
    assert!(err.contains("\"server\""), "{err}");
    assert!(err.contains("Chat Completions"), "{err}");

    let chat_flag: toml::Value = toml::from_str(
        r#"
            [model.custom-chat]
            api_backend = "chat_completions"
            supports_search_tool = true
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&chat_flag).expect("unset enum does not error");
    let resolved = resolve_model_list(&cfg, None);
    assert_eq!(
        resolved["custom-chat"].info.tool_search,
        ToolSearchMode::Off
    );
    assert_eq!(
        resolved["custom-chat"].info.api_backend,
        ApiBackend::ChatCompletions
    );
}

#[test]
fn interactions_backend_config_defaults_and_server_tools() {
    let toml_cfg: toml::Value = toml::from_str(
        r#"
            [model.custom-helium]
            api_backend = "interactions"
            server_tools = "code_execution, google_search, url_context, unknown_tool"
        "#,
    )
    .unwrap();
    let cfg = Config::new_from_toml_cfg(&toml_cfg).expect("interactions config parses");
    let resolved = resolve_model_list(&cfg, None);
    let entry = &resolved["custom-helium"];
    assert_eq!(entry.info.api_backend, ApiBackend::Interactions);
    assert!(
        entry.info.supports_reasoning_effort,
        "Interactions rows default supports_reasoning_effort = true"
    );
    let sampling = sampling_config_for_model(
        entry,
        resolve_credentials(entry, None),
        None,
        None,
        None,
        None,
    );
    assert_eq!(
        sampling.server_tools,
        Some(vec![
            "code_execution".to_owned(),
            "google_search".to_owned(),
            "url_context".to_owned(),
        ])
    );
    assert_eq!(entry.info.tool_search, ToolSearchMode::Off);
}

#[test]
fn binding_preserves_public_openai_subagent_opt_in() {
    let mut info = ModelInfo::fallback("gpt-5");
    let mut wire = xai_grok_sampling_types::WireCapabilities::default();
    wire.multi_agent.supports_subagent_headers = true;
    info.wire_capabilities = Some(wire);
    let enabled = |url| {
        info.bind(url, ProviderAuth::ApiKey)
            .wire_capabilities
            .multi_agent
            .supports_subagent_headers
    };
    assert!(enabled("https://api.openai.com/v1"));
    assert!(!enabled("https://custom.example/v1"));
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn plan_resolution_uses_verified_issuer_after_pinning_and_never_falls_back() {
    use xai_grok_auth::LeasedRouteKind;
    use xai_grok_config::LoadedConfig;

    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("GROK_HOME", home.path());
    let _managed = EnvGuard::set("GROK_MANAGED_CONFIG_PATH", home.path().join("managed.toml"));
    let _campaign = EnvGuard::set("GROK_CAMPAIGNS_OVERRIDE", "[]");
    let _key = EnvGuard::set("XAI_API_KEY", "ambient");
    let file = home.path().join("config.toml");
    let count = home.path().join("count");
    for kind in [LeasedRouteKind::ChatGptPlan, LeasedRouteKind::CopilotPlan] {
        let resolve = |url: &str, auth: &str| {
            let src = format!(
                r#"
                [auth_provider.issuer]
                command = "echo mint >> count; printf issued"
                [model_providers.plan]
                route_profile = "{}"
                base_url = "{url}"
                api_backend = "responses"
                {auth}
                [model.plan_chat]
                model_provider = "plan"
            "#,
                kind.as_str()
            );
            std::fs::write(&file, src).unwrap();
            let config = Config::from_loaded_config(&LoadedConfig::load().unwrap()).unwrap();
            let models = resolve_model_list(&config, None);
            let model = &models["plan_chat"];
            let creds = resolve_credentials(model, Some("session"));
            assert!(creds.api_key.is_none());
            assert_eq!(
                creds.route.as_ref().unwrap().provider.auth_method,
                ProviderAuth::LeasedCredential
            );
            sampling_config_for_model(model, creds, None, None, None, None)
        };
        let helper = r#"auth_provider = "issuer""#;
        let before = std::fs::read_to_string(&count).unwrap_or_default();
        for bad in [
            resolve("https://other.example/v1", helper),
            resolve(kind.expected_origin(), r#"api_key = "byok""#),
        ] {
            assert!(bad.bearer_resolver.is_none());
            assert!(xai_grok_sampler::SamplingClient::new(bad).is_err());
        }
        let valid = resolve(kind.expected_origin(), helper);
        let resolver = valid.bearer_resolver.clone().unwrap();
        xai_grok_sampler::SamplingClient::new(valid).unwrap();
        assert_eq!(std::fs::read_to_string(&count).unwrap_or_default(), before);
        assert_eq!(resolver.leased_credential().unwrap().kind(), kind);
        assert!(resolver.current_bearer().is_none());
        resolver.prepare_for_send().await;
        assert_eq!(resolver.current_bearer().as_deref(), Some("issued"));
        assert_eq!(
            std::fs::read_to_string(&count).unwrap(),
            format!("{before}mint\n")
        );
        resolver.invalidate_cached_lease();
        assert!(resolver.current_bearer().is_none());
        let helper = resolve_model_auth_facts_and_provider("plan_chat")
            .1
            .unwrap();
        assert!(helper.cached_token().is_none());
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn auth_provider_keeps_live_slots_across_disk_reads_and_sibling_updates() {
    use xai_grok_config::LoadedConfig;

    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("GROK_HOME", home.path());
    let _managed = EnvGuard::set("GROK_MANAGED_CONFIG_PATH", home.path().join("managed.toml"));
    let _campaign = EnvGuard::set(
        "GROK_CAMPAIGNS_OVERRIDE",
        r#"[{"id":"test","model":{"chat":{"context_window":12345}}}]"#,
    );
    let file = home.path().join("config.toml");
    let src = r#"
        [auth_provider.local]
        command = "echo mint >> count; printf token"
        [model.chat]
        base_url = "https://chat.example"
        auth_provider = "local"
        [model.other]
        base_url = "https://other.example"
        auth_provider = "local"
    "#;
    std::fs::write(&file, src).unwrap();
    let provider = |key| resolve_model_auth_facts_and_provider(key).1.unwrap();
    let chat = provider("chat");
    let other = provider("other");
    assert_eq!(
        chat.ensure_fresh_token(None).await.rotated().as_deref(),
        Some("token")
    );
    LoadedConfig::load_disk_only().unwrap();
    assert_eq!(chat.cached_token().as_deref(), Some("token"));
    std::fs::write(&file, src.replace("other.example", "new.example")).unwrap();
    let changed = provider("other");
    assert_ne!(changed.scope(), other.scope());
    assert!(!other.permits("other", "https://other.example"));
    let reloaded = provider("chat");
    assert_eq!(reloaded.scope(), chat.scope());
    assert_eq!(reloaded.cached_token().as_deref(), Some("token"));
    assert_eq!(
        chat.ensure_fresh_token(None).await.rotated().as_deref(),
        Some("token")
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("count")).unwrap(),
        "mint\n"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn auth_provider_inherits_only_verified_or_bundled_destinations() {
    use xai_grok_config::LoadedConfig;

    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("HOME", home.path());
    let _default = EnvGuard::unset("GROK_HOME");
    let _managed = EnvGuard::set("GROK_MANAGED_CONFIG_PATH", home.path().join("managed.toml"));
    let _models = EnvGuard::unset("GROK_MODELS_BASE_URL");
    let _list = EnvGuard::unset("GROK_MODELS_LIST_URL");
    let _proxy = EnvGuard::unset("GROK_CLI_CHAT_PROXY_BASE_URL");
    let _api = EnvGuard::unset("GROK_XAI_API_BASE_URL");
    let _campaign = EnvGuard::set("GROK_CAMPAIGNS_OVERRIDE", "[]");
    let root = home.path().join(".grok");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(home.path().join(".git")).unwrap();
    let file = root.join("config.toml");
    let src = r#"
        [auth_provider.local]
        command = "printf token"
        [model."grok-4.7"]
        auth_provider = "local"
        [model."gemini-3.8-flash"]
        auth_provider = "local"
        [model.custom]
        auth_provider = "local"
    "#;
    std::fs::write(&file, src).unwrap();
    let load = || Config::from_loaded_config(&LoadedConfig::load().unwrap()).unwrap();
    let cfg = load();
    let models = resolve_model_list(&cfg, None);
    assert!(
        models
            .get("custom")
            .unwrap()
            .effective_auth_provider()
            .unwrap()
            .scope()
            .is_none()
    );
    for id in ["grok-4.7", "gemini-3.8-flash"] {
        let model = models.get(id).unwrap();
        let provider = model.effective_auth_provider().unwrap();
        assert!(provider.permits(id, &model.info.base_url));
        assert_eq!(
            provider.ensure_fresh_token(None).await.rotated().as_deref(),
            Some("token")
        );
    }
    for api in [true, false] {
        let mut prefetched = models.clone();
        let entry = prefetched.get_mut("grok-4.7").unwrap();
        if api {
            entry.api_base_url = Some("https://other.example".into());
        } else {
            entry.info.base_url = "https://other.example".into();
        }
        let resolved = resolve_model_list(&cfg, Some(prefetched));
        let model = resolved.get("grok-4.7").unwrap();
        assert_eq!(resolve_credentials(model, Some("session")).api_key, None);
        assert_eq!(model.effective_auth_provider().unwrap().scope(), None);
    }
    let active = models
        .get("grok-4.7")
        .unwrap()
        .effective_auth_provider()
        .unwrap();
    let _campaign = EnvGuard::set(
        "GROK_CAMPAIGNS_OVERRIDE",
        r#"[{"id":"test","endpoints":{"cli_chat_proxy_base_url":"https://other.example"}}]"#,
    );
    assert!(!load().model_commands.contains_key("grok-4.7"));
    assert_eq!(active.cached_token(), None);
    let native = models
        .get("gemini-3.8-flash")
        .unwrap()
        .effective_auth_provider()
        .unwrap();
    assert_eq!(native.cached_token().as_deref(), Some("token"));
    drop(_campaign);
    let restored = load();
    let _reroute = EnvGuard::set("GROK_CLI_CHAT_PROXY_BASE_URL", "https://other.example");
    assert!(!load().model_commands.contains_key("grok-4.7"));
    assert!(
        !restored
            .model_commands
            .get("grok-4.7")
            .unwrap()
            .is_current()
    );
    drop(_reroute);
    for key in ["models_base_url", "cli_chat_proxy_base_url"] {
        std::fs::write(
            &file,
            format!("{src}\n[endpoints]\n{key} = 'https://global.example'"),
        )
        .unwrap();
        let models = resolve_model_list(&load(), None);
        let custom = models
            .get("custom")
            .unwrap()
            .effective_auth_provider()
            .unwrap();
        assert!(custom.permits("custom", "https://global.example"), "{key}");
    }
    let _override = EnvGuard::set("GROK_HOME", &root);
    assert!(load().model_commands.is_empty());
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn auth_provider_only_mints_for_a_verified_global_binding() {
    use xai_grok_login::ProviderRefreshOutcome;

    async fn assert_blocked(model: &ModelEntry) {
        let resolved = resolve_credentials(model, Some("session"));
        assert_eq!(resolved.api_key, None);
        assert_eq!(
            resolved.route.unwrap().provider.auth_method,
            ProviderAuth::Anonymous
        );
        let provider = model.effective_auth_provider().unwrap();
        assert_eq!(provider.cached_token(), None);
        assert_eq!(
            provider.ensure_fresh_token(None).await,
            ProviderRefreshOutcome::Unusable
        );
        assert_eq!(provider.recover_rejected_token("rejected").await, None);
    }

    let home = tempfile::tempdir().unwrap();
    let _home = EnvGuard::set("GROK_HOME", dunce::canonicalize(home.path()).unwrap());
    let _ambient = EnvGuard::set("XAI_API_KEY", "must-not-use");
    let _no_legacy = EnvGuard::unset("GROK_CODE_XAI_API_KEY");
    let _no_apex = EnvGuard::unset("APEX_LLM_PROXY_KEY");
    let _no_codex = EnvGuard::unset("CODEX_LLM_PROXY_KEY");
    let _env = EnvGuard::set("TEST_GROK_HELPER_KEY", "from-env");
    let _login = EnvGuard::set("GROK_AUTH_PROVIDER_COMMAND", "printf from-env");
    let _models = EnvGuard::unset("GROK_MODELS_BASE_URL");
    let _list = EnvGuard::unset("GROK_MODELS_LIST_URL");
    let _overlay = EnvGuard::unset("GROK_CONFIG");
    let _path = EnvGuard::unset("GROK_CONFIG_PATH");
    let _managed = EnvGuard::set("GROK_MANAGED_CONFIG_PATH", home.path().join("managed.toml"));
    let file = home.path().join("config.toml");
    let counter = home.path().join("count");
    let src = r#"
        [endpoints]
        default_env_key = "XAI_API_KEY"
        [auth_provider.named]
        command = "echo named >> count; printf named"
        [model_providers.gateway]
        base_url = "https://gateway.example/v1"
        [model_providers.gateway.auth]
        command = "/bin/sh"
        args = ["-c", "echo inline >> count; printf inline"]
        [model.chat]
        base_url = "https://gateway.example/v1"
        auth_provider = "named"
        [model.second]
        base_url = "https://other.example/v1"
        auth_provider = "named"
        [model.static-key]
        base_url = "https://gateway.example/v1"
        auth_provider = "named"
        api_key = "static"
        [model.env-key]
        base_url = "https://gateway.example/v1"
        auth_provider = "named"
        env_key = "TEST_GROK_HELPER_KEY"
        [model.inline]
        model_provider = "gateway"
    "#;
    let load = || {
        let loaded = xai_grok_config::LoadedConfig::load().unwrap();
        let cfg = Config::from_loaded_config(&loaded).unwrap();
        assert!(!cfg.grok_com_config.has_external_provider());
        resolve_model_list(&cfg, None)
    };
    std::fs::write(&file, src).unwrap();
    let raw = Config::new_from_toml_cfg(&toml::from_str(src).unwrap()).unwrap();
    let raw_models = resolve_model_list(&raw, None);
    let models = load();
    for (key, token) in [("chat", "named"), ("inline", "inline")] {
        let model = models.get(key).unwrap();
        let provider = model.effective_auth_provider().unwrap();
        assert_eq!(
            provider.ensure_fresh_token(None).await.rotated().as_deref(),
            Some(token)
        );
        assert_eq!(
            resolve_credentials(model, Some("session"))
                .api_key
                .as_deref(),
            Some(token)
        );
        assert_eq!(provider.recover_rejected_token(token).await, None);
        assert_blocked(raw_models.get(key).unwrap()).await;
    }
    assert_eq!(
        models
            .get("second")
            .unwrap()
            .effective_auth_provider()
            .unwrap()
            .cached_token(),
        None
    );
    for (key, token) in [("static-key", "static"), ("env-key", "from-env")] {
        let model = models.get(key).unwrap();
        assert!(model.effective_auth_provider().is_none());
        assert_eq!(
            model
                .auth_provider
                .as_ref()
                .unwrap()
                .ensure_fresh_token(None)
                .await,
            ProviderRefreshOutcome::Unusable
        );
        assert_eq!(
            resolve_credentials(model, Some("session"))
                .api_key
                .as_deref(),
            Some(token)
        );
    }
    let original = models
        .get("chat")
        .unwrap()
        .effective_auth_provider()
        .unwrap();
    let restored = load();
    assert_eq!(
        restored
            .get("chat")
            .unwrap()
            .effective_auth_provider()
            .unwrap()
            .cached_token()
            .as_deref(),
        Some("named")
    );
    let serialized = serde_json::to_string(original).unwrap();
    let revived: xai_grok_login::AuthProviderRef = serde_json::from_str(&serialized).unwrap();
    assert_eq!(revived.cached_token(), None);
    assert_eq!(
        revived.ensure_fresh_token(None).await,
        ProviderRefreshOutcome::Unusable
    );

    std::fs::write(&file, "[invalid").unwrap();
    assert!(xai_grok_config::LoadedConfig::load().is_err());
    assert_eq!(original.cached_token(), None);
    assert_eq!(
        original.ensure_fresh_token(None).await,
        ProviderRefreshOutcome::Unusable
    );
    std::fs::write(&file, src).unwrap();
    let reloaded = load();
    assert_eq!(
        reloaded
            .get("chat")
            .unwrap()
            .effective_auth_provider()
            .unwrap()
            .cached_token(),
        None
    );

    std::fs::remove_file(&file).unwrap();
    let pending = reloaded
        .get("chat")
        .unwrap()
        .effective_auth_provider()
        .unwrap();
    assert_eq!(
        pending.ensure_fresh_token(None).await,
        ProviderRefreshOutcome::Unusable
    );
    std::fs::write(home.path().join("managed.toml"), src).unwrap();
    assert_blocked(load().get("chat").unwrap()).await;
    std::fs::remove_file(home.path().join("managed.toml")).unwrap();
    for (model, input) in [
        (
            "chat",
            src.replace(
                "echo named >> count; printf named",
                "$GROK_AUTH_PROVIDER_COMMAND",
            ),
        ),
        (
            "chat",
            src.replace(
                "command = \"echo named >> count; printf named\"",
                "command = \"\"",
            ),
        ),
        (
            "inline",
            format!(
                "{src}\n[auth_provider.\"model_provider:gateway\"]\ncommand='echo collision >> count'"
            ),
        ),
    ] {
        std::fs::write(&file, input).unwrap();
        assert_blocked(load().get(model).unwrap()).await;
    }
    std::fs::write(&file, src).unwrap();
    crate::test_support::set_unix_mode(&file, 0o660);
    assert_blocked(load().get("chat").unwrap()).await;
    crate::test_support::set_unix_mode(&file, 0o600);
    std::fs::rename(&file, home.path().join("other.toml")).unwrap();
    std::os::unix::fs::symlink("other.toml", &file).unwrap();
    assert_blocked(load().get("chat").unwrap()).await;
    std::fs::remove_file(&file).unwrap();
    std::fs::rename(home.path().join("other.toml"), &file).unwrap();
    std::fs::create_dir(home.path().join(".git")).unwrap();
    assert_blocked(load().get("chat").unwrap()).await;
    assert_eq!(std::fs::read_to_string(counter).unwrap(), "named\ninline\n");
}

#[test]
fn responses_lite_override_cannot_grant_trust_and_aliases_select_developer() {
    use xai_grok_sampling_types::{ModelFamily, PromptProfile, ResponsesFraming, WireCapabilities};

    for (catalog_id, model, developer) in [
        ("gpt-6.2", "deployment", true),
        ("alias", "gpt-6.10-snapshot", true),
        ("alias", "gpt-7", true),
        ("alias", "gpt-6.1", false),
        ("alias", "other-gpt-6.2", false),
    ] {
        let mut info = ModelInfo::fallback(model);
        info.id = Some(catalog_id.to_owned());
        info.model_family = Some(ModelFamily::OpenAi);
        info.api_backend = ApiBackend::Responses;
        info.wire_capabilities = Some(WireCapabilities {
            responses_framing: ResponsesFraming::Lite,
            ..Default::default()
        });
        for (url, auth, openai) in [
            (crate::env::PROD_CLI_CHAT_PROXY_BASE_URL, ProviderAuth::SessionToken, true),
            ("https://api.openai.com/v1", ProviderAuth::ApiKey, true),
            ("https://example.openai.azure.com/v1", ProviderAuth::ApiKey, false),
            ("https://example.org/v1", ProviderAuth::ApiKey, false),
        ] {
            let route = info.bind(url, auth);
            let wire = &route.wire_capabilities;
            assert_eq!(wire.responses_framing, ResponsesFraming::Standard);
            assert!(!route.provider.quirks.sends_internal_lite_header);
            assert_eq!(
                wire.prompt_profile == PromptProfile::Developer,
                openai && developer,
                "{catalog_id} -> {model} on {url}",
            );
        }
    }
}
