use indexmap::IndexMap;

/// Wire backend for Gemini-capable utility tools (`web_search`, `web_fetch`).
/// Mirrors `xai_grok_sampling_types::ApiBackend` without coupling `xai-grok-tools`
/// to `xai-grok-sampling-types`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UtilityApiBackend {
    ChatCompletions,
    Responses,
    Messages,
    GenerateContent,
    Interactions,
}

/// Authentication header scheme for utility tool requests.
/// Mirrors `xai_grok_sampling_types::AuthScheme`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UtilityAuthScheme {
    /// `Authorization: Bearer <token>` (default; proxy and Vertex OAuth).
    #[default]
    Bearer,
    /// `x-api-key: <key>`.
    XApiKey,
    /// `x-goog-api-key: <key>` (Google Gemini Developer API).
    XGoogApiKey,
}

impl UtilityAuthScheme {
    /// Header name for key-style schemes (`x-api-key`, `x-goog-api-key`), or `None` for `Bearer`.
    pub const fn key_header_name(self) -> Option<&'static str> {
        match self {
            Self::Bearer => None,
            Self::XApiKey => Some("x-api-key"),
            Self::XGoogApiKey => Some("x-goog-api-key"),
        }
    }
}

/// Configuration for the web search tool. Use `Disabled` when no API key is available or web search should be turned off. The `Enabled` variant
/// is inherently large (credentials, headers, domain filters) while `Disabled` is empty, but this config is built once per session and never
/// stored in bulk collections, so boxing would add indirection for no real benefit.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WebSearchConfig {
    #[default]
    Disabled,
    Enabled {
        api_key: String,
        base_url: String,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_backend: Option<UtilityApiBackend>,
        #[serde(default)]
        auth_scheme: UtilityAuthScheme,
        /// True ONLY when this utility route uses the active xAI session token on a
        /// session-eligible first-party/proxy `Bearer` endpoint (`B1` / `U4`). When `false`
        /// (default), runtime `ApiKeyProvider` session refresh is never consulted so
        /// `x-goog-api-key` and BYOK third-party `Bearer` credentials cannot be clobbered.
        #[serde(default)]
        use_session_provider: bool,
        #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
        extra_headers: IndexMap<String, String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        alpha_test_key: Option<String>,
        /// Authoritative domain allowlist from `[toolset.web_search] allowed_domains`. When set, it governs the client-side
        /// web_search tool and the model's own per-call `allowed_domains` is ignored (see `resolve_filters`), so a configured
        /// policy cannot be bypassed. Mutually exclusive with `excluded_domains`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        allowed_domains: Option<Vec<String>>,
        /// Authoritative domain blocklist from `[toolset.web_search] excluded_domains`. Like `allowed_domains` it governs
        /// outright: the model cannot un-block a domain by naming it in its own per-call `allowed_domains`, which is what makes
        /// this a real block. Mutually exclusive with `allowed_domains`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        excluded_domains: Option<Vec<String>>,
    },
}

impl WebSearchConfig {
    /// Returns `true` when the config is the `Enabled` variant.
    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::Enabled { .. })
    }

    /// Return a copy safe for returning to clients. The `api_key` is replaced with
    /// `"***REDACTED***"` and the optional extra access key field is stripped.
    pub fn redacted(&self) -> Self {
        match self {
            Self::Disabled => Self::Disabled,
            Self::Enabled {
                base_url,
                model,
                api_backend,
                auth_scheme,
                use_session_provider,
                extra_headers,
                allowed_domains,
                excluded_domains,
                ..
            } => Self::Enabled {
                api_key: "***REDACTED***".to_string(),
                base_url: base_url.clone(),
                model: model.clone(),
                api_backend: *api_backend,
                auth_scheme: *auth_scheme,
                use_session_provider: *use_session_provider,
                extra_headers: extra_headers.clone(),
                alpha_test_key: None,
                allowed_domains: allowed_domains.clone(),
                excluded_domains: excluded_domains.clone(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_default_is_disabled() {
        let config = WebSearchConfig::default();
        assert!(!config.is_enabled());
    }

    #[test]
    fn test_config_redacted() {
        let mut headers = IndexMap::new();
        headers.insert("X-Custom".to_string(), "value".to_string());
        let config = WebSearchConfig::Enabled {
            api_key: "secret-key-12345".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            model: "test-web-search-model".to_string(),
            api_backend: Some(UtilityApiBackend::Interactions),
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: headers,
            alpha_test_key: Some("alpha-secret".to_string()),
            allowed_domains: Some(vec!["docs.x.ai".to_string()]),
            excluded_domains: None,
        };
        let redacted = config.redacted();
        match redacted {
            WebSearchConfig::Enabled {
                api_key,
                base_url,
                model,
                api_backend,
                auth_scheme,
                use_session_provider,
                extra_headers,
                alpha_test_key,
                allowed_domains,
                excluded_domains,
            } => {
                assert_eq!(api_key, "***REDACTED***");
                assert_eq!(base_url, "https://api.x.ai/v1");
                assert_eq!(model, "test-web-search-model");
                assert_eq!(api_backend, Some(UtilityApiBackend::Interactions));
                assert_eq!(auth_scheme, UtilityAuthScheme::XGoogApiKey);
                assert!(!use_session_provider);
                assert_eq!(extra_headers.get("X-Custom").unwrap(), "value");
                assert!(alpha_test_key.is_none());
                // Domain filters survive redaction (not secrets).
                assert_eq!(allowed_domains, Some(vec!["docs.x.ai".to_string()]));
                assert!(excluded_domains.is_none());
            }
            _ => panic!("Expected Enabled variant"),
        }
    }

    #[test]
    fn test_config_serde_roundtrip() {
        let config = WebSearchConfig::Enabled {
            api_key: "key".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            model: "test-web-search-model".to_string(),
            api_backend: Some(UtilityApiBackend::Interactions),
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let json = serde_json::to_string(&config).unwrap();
        let parsed: WebSearchConfig = serde_json::from_str(&json).unwrap();
        assert!(parsed.is_enabled());
        match parsed {
            WebSearchConfig::Enabled {
                api_backend,
                auth_scheme,
                ..
            } => {
                assert_eq!(api_backend, Some(UtilityApiBackend::Interactions));
                assert_eq!(auth_scheme, UtilityAuthScheme::XGoogApiKey);
            }
            _ => panic!("Expected Enabled variant"),
        }
    }

    #[test]
    fn test_config_deserialize_from_set_options_payload() {
        let json = r#"{
            "status": "enabled",
            "api_key": "xai-abc123",
            "base_url": "https://api.x.ai/v1",
            "model": "test-web-search-model"
        }"#;
        let config: WebSearchConfig = serde_json::from_str(json).unwrap();
        assert!(config.is_enabled());
        match config {
            WebSearchConfig::Enabled {
                api_backend,
                auth_scheme,
                ..
            } => {
                assert_eq!(api_backend, None);
                assert_eq!(auth_scheme, UtilityAuthScheme::Bearer);
            }
            _ => panic!("Expected Enabled variant"),
        }
    }
}
