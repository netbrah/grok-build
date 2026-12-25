use std::num::NonZeroU64;

use indexmap::IndexMap;

use super::config::{ConfigModelOverride, EnvKeys};
use super::config_model_override_parse::{ConfigWarning, ConfigWarningKind};
use crate::sampling::ApiBackend;

#[derive(Clone, Debug, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ModelProviderConfig {
    pub base_url: Option<String>,
    pub api_base_url: Option<String>,
    pub env_key: Option<EnvKeys>,
    pub api_key: Option<String>,
    pub api_backend: Option<ApiBackend>,
    pub route_profile: Option<xai_grok_config::RouteProfile>,
    pub auth_scheme: Option<xai_grok_sampling_types::AuthScheme>,
    pub mtls_cert_dir: Option<std::path::PathBuf>,
    pub compression: Option<xai_grok_config::RequestCompression>,
    pub max_retries: Option<u32>,
    pub rate_limit_retry_threshold: Option<u32>,
    pub inference_idle_timeout_secs: Option<u64>,
    pub subagent_rate_limit_max_attempts: Option<u32>,
    pub extra_headers: IndexMap<String, String>,
    /// Query parameters folded into every request URL; inherited by models.
    pub query_params: IndexMap<String, String>,
    /// Header name to environment variable; inherited by models, resolved at client build.
    pub env_http_headers: IndexMap<String, String>,
    pub auth_provider: Option<String>,
    pub auth: Option<xai_grok_config_types::AuthProviderConfig>,
    pub context_window: Option<u64>,
    pub context_windows: Option<Vec<NonZeroU64>>,
    /// Request-body cap of this endpoint; inherited by models that set none of their own.
    pub max_request_bytes: Option<NonZeroU64>,
}

pub(crate) fn model_provider_auth_name(provider_id: &str) -> String {
    format!("model_provider:{provider_id}")
}

pub(crate) fn auth_config_issues(
    config: &xai_grok_config_types::AuthProviderConfig,
) -> Vec<(&'static str, ConfigWarningKind, String)> {
    let mut issues = Vec::new();
    if !config.is_usable() {
        issues.push((
            "command",
            ConfigWarningKind::InvalidValue,
            "missing or empty command; models resolve with no credential".to_owned(),
        ));
    }
    let skew = xai_grok_login::PROVIDER_TOKEN_EXPIRY_SKEW_SECS;
    if config.token_ttl_secs.is_some_and(|ttl| ttl <= skew) {
        issues.push((
            "token_ttl_secs",
            ConfigWarningKind::InvalidValue,
            format!(
                "at or below the {skew}s refresh margin; the command will run before every turn"
            ),
        ));
    }
    if let Some(timeout) = config.timeout_secs
        && !(1..=xai_grok_login::PROVIDER_TIMEOUT_CEILING_SECS).contains(&timeout)
    {
        let ceiling = xai_grok_login::PROVIDER_TIMEOUT_CEILING_SECS;
        issues.push((
            "timeout_secs",
            ConfigWarningKind::InvalidValue,
            if timeout == 0 {
                "below the 1 second minimum; clamped to 1".to_owned()
            } else {
                format!("above the {ceiling}s maximum; clamped to {ceiling}")
            },
        ));
    }
    issues
}

pub(crate) fn parse_model_providers(
    raw_config: &toml::Value,
) -> (IndexMap<String, ModelProviderConfig>, Vec<ConfigWarning>) {
    let mut providers = IndexMap::new();
    let mut warnings = Vec::new();
    let Some(section) = raw_config.get("model_providers") else {
        return (providers, warnings);
    };
    let Some(table) = section.as_table() else {
        warnings.push(ConfigWarning::model_provider_section(
            ConfigWarningKind::NotATable,
            format!(
                "`model_providers` must be a table of [model_providers.<id>] entries, got {}; \
                 all model providers ignored",
                section.type_str()
            ),
        ));
        return (providers, warnings);
    };
    for (id, value) in table {
        let mut unknown = Vec::new();
        match serde_ignored::deserialize::<_, _, ModelProviderConfig>(value.clone(), |path| {
            unknown.push(path.to_string());
        }) {
            Ok(provider) => {
                for key in unknown {
                    warnings.push(ConfigWarning::model_provider(
                        id,
                        Some(key.as_str()),
                        ConfigWarningKind::UnknownField,
                        "unrecognized key; field ignored".to_owned(),
                    ));
                }
                if let Some(auth) = &provider.auth {
                    for (field, kind, reason) in auth_config_issues(auth) {
                        warnings.push(ConfigWarning::model_provider(
                            id,
                            Some(&format!("auth.{field}")),
                            kind,
                            reason,
                        ));
                    }
                }
                let has_helper = provider.auth.is_some() || provider.auth_provider.is_some();
                let has_static_api_key = provider
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|k| !k.is_empty());
                if has_helper && has_static_api_key {
                    warnings.push(ConfigWarning::model_provider(
                        id,
                        Some("api_key"),
                        ConfigWarningKind::ConflictingFields,
                        "api_key shadows this provider's auth helper; the static key always \
                         takes precedence, so the helper never runs for inheriting models"
                            .to_owned(),
                    ));
                } else if has_helper
                    && provider
                        .env_key
                        .as_ref()
                        .and_then(EnvKeys::primary)
                        .is_some()
                {
                    warnings.push(ConfigWarning::model_provider(
                        id,
                        Some("env_key"),
                        ConfigWarningKind::ConflictingFields,
                        "env_key may shadow this provider's auth helper; env_key takes precedence \
                         when its variable resolves, otherwise the helper runs"
                            .to_owned(),
                    ));
                }
                if provider.auth_provider.is_some() && provider.auth.is_some() {
                    warnings.push(ConfigWarning::model_provider(
                        id,
                        Some("auth"),
                        ConfigWarningKind::ConflictingFields,
                        "inline auth is shadowed by auth_provider on this provider; the referenced \
                         provider takes precedence, so the inline helper never runs"
                            .to_owned(),
                    ));
                }
                providers.insert(id.clone(), provider);
            }
            Err(_) => {
                warnings.push(ConfigWarning::model_provider(
                    id,
                    None,
                    ConfigWarningKind::InvalidValue,
                    "failed to parse provider, inheriting models resolve with defaults".to_owned(),
                ));
            }
        }
    }
    (providers, warnings)
}

impl ConfigModelOverride {
    pub(crate) fn with_provider_defaults(
        &self,
        provider: &ModelProviderConfig,
        provider_id: &str,
    ) -> Self {
        let ModelProviderConfig {
            base_url,
            api_base_url,
            env_key,
            api_key,
            api_backend,
            route_profile,
            auth_scheme,
            mtls_cert_dir,
            compression,
            max_retries,
            rate_limit_retry_threshold,
            inference_idle_timeout_secs,
            subagent_rate_limit_max_attempts,
            extra_headers,
            query_params,
            env_http_headers,
            auth_provider,
            auth,
            context_window,
            context_windows,
            max_request_bytes,
        } = provider;

        let mut merged = self.clone();
        merged.provider = xai_grok_shell_base::provider::ProviderSelection {
            provider_id: Some(provider_id.to_owned()),
            profile: *route_profile,
            compression: *compression,
        };
        merged.model_provider = None;
        merged.auth_scheme = merged.auth_scheme.or(*auth_scheme);
        merged.mtls_cert_dir = merged.mtls_cert_dir.or_else(|| mtls_cert_dir.clone());
        merged.max_retries = merged.max_retries.or(*max_retries);
        merged.rate_limit_retry_threshold = merged
            .rate_limit_retry_threshold
            .or(*rate_limit_retry_threshold);
        merged.inference_idle_timeout_secs = merged
            .inference_idle_timeout_secs
            .or(*inference_idle_timeout_secs);
        merged.subagent_rate_limit_max_attempts = merged
            .subagent_rate_limit_max_attempts
            .or(*subagent_rate_limit_max_attempts);
        merged.base_url = merged.base_url.or_else(|| base_url.clone());
        merged.api_base_url = merged.api_base_url.or_else(|| api_base_url.clone());
        merged.api_backend = merged.api_backend.or_else(|| api_backend.clone());
        merged.max_request_bytes = merged.max_request_bytes.or(*max_request_bytes);
        // Inherited wholesale only when the model sets none of its own.
        if merged.context_window.is_none() && merged.context_windows.is_none() {
            merged.context_window = *context_window;
            merged.context_windows = context_windows.clone();
        }
        if merged.extra_headers.is_empty() {
            merged.extra_headers = extra_headers.clone();
        }
        if merged.query_params.is_empty() {
            merged.query_params = query_params.clone();
        }
        if merged.env_http_headers.is_empty() {
            merged.env_http_headers = env_http_headers.clone();
        }
        let model_sets_own_api_key = self
            .api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty());
        let model_sets_own_env_key = self.env_key.as_ref().and_then(EnvKeys::primary).is_some();
        let model_has_own_auth =
            model_sets_own_api_key || model_sets_own_env_key || self.auth_provider.is_some();
        if !model_has_own_auth {
            merged.api_key = api_key.clone();
            merged.env_key = env_key.clone();
            merged.auth_provider = auth_provider
                .clone()
                .or_else(|| auth.as_ref().map(|_| model_provider_auth_name(provider_id)));
        }
        merged
    }

    pub(crate) fn with_missing_provider(&self) -> Self {
        let mut merged = self.clone();
        merged.provider.provider_id.clone_from(&self.model_provider);
        merged.provider.profile = Some(xai_grok_config::RouteProfile::Custom);
        merged.model_provider = None;
        merged
    }
}

/// Credentials and their destinations must survive the same parse. Pruning a
/// malformed selector could otherwise substitute an ambient credential.
pub(crate) fn validate_route_inputs(raw: &toml::Value) -> Result<(), String> {
    for (section, field) in [
        ("models", "extra_headers"),
        ("endpoints", "default_extra_headers"),
    ] {
        if raw
            .get(section)
            .and_then(|row| row.get(field))
            .and_then(toml::Value::as_table)
            .is_some_and(|headers| {
                headers
                    .keys()
                    .any(|name| name.eq_ignore_ascii_case("anthropic-beta"))
            })
        {
            return Err(format!(
                "{section}.{field}: declare typed anthropic_betas on Messages models"
            ));
        }
    }
    for section in ["model", "model_providers"] {
        let Some(rows) = raw.get(section).and_then(toml::Value::as_table) else {
            continue;
        };
        for (id, row) in rows {
            let Some(table) = row.as_table() else {
                continue;
            };
            for (field, value) in table {
                if !matches!(
                    field.as_str(),
                    "api_key"
                        | "env_key"
                        | "auth_provider"
                        | "model_provider"
                        | "auth_scheme"
                        | "api_backend"
                        | "base_url"
                        | "api_base_url"
                        | "mtls_cert_dir"
                        | "route_profile"
                        | "wire_capabilities"
                        | "auth"
                ) {
                    continue;
                }
                let mut one = toml::Table::new();
                one.insert(field.clone(), value.clone());
                let item = toml::Value::Table(one);
                let valid = if section == "model" {
                    !matches!(field.as_str(), "auth" | "route_profile")
                        && item.try_into::<ConfigModelOverride>().is_ok()
                } else {
                    item.try_into::<ModelProviderConfig>().is_ok()
                };
                if !valid {
                    return Err(format!(
                        "{section}.{id}.{field} has an invalid route or credential declaration"
                    ));
                }
            }
            for key in ["extra_headers", "env_http_headers"] {
                if row
                    .get(key)
                    .and_then(toml::Value::as_table)
                    .is_some_and(|headers| {
                        headers
                            .keys()
                            .any(|name| name.eq_ignore_ascii_case("anthropic-beta"))
                    })
                {
                    return Err(format!(
                        "{section}.{id}.{key}: use wire_capabilities.anthropic_betas instead of anthropic-beta"
                    ));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_provider_bindings(
    models: &IndexMap<String, ConfigModelOverride>,
    providers: &IndexMap<String, ModelProviderConfig>,
) -> Result<(), String> {
    use xai_grok_shell_base::provider::{AuthMethod, ProviderConfig, RouteProfile};
    for (id, provider) in providers {
        if let Some(dir) = &provider.mtls_cert_dir
            && (dir.as_os_str().is_empty()
                || provider.api_base_url.is_some()
                || !provider
                    .base_url
                    .as_deref()
                    .and_then(|s| url::Url::parse(s).ok())
                    .is_some_and(|url| url.scheme() == "https" && url.host().is_some()))
        {
            return Err(format!(
                "model_providers.{id}.mtls_cert_dir requires a nonempty directory and one HTTPS base_url"
            ));
        }
    }
    for (id, model) in models {
        let provider = model
            .model_provider
            .as_deref()
            .and_then(|name| providers.get(name).map(|p| (name, p)));
        let effective = match provider {
            Some((name, p)) => model.with_provider_defaults(p, name),
            None => model.clone(),
        };
        if let Some((name, p)) = provider
            && p.mtls_cert_dir.is_some()
            && (effective.base_url != p.base_url || effective.api_base_url.is_some())
        {
            return Err(format!(
                "model.{id} cannot redirect model_providers.{name}.mtls_cert_dir"
            ));
        }
        let baked = crate::models::default_model_rows()
            .iter()
            .find(|row| row.id.as_deref().unwrap_or(&row.model) == id);
        if let Some(wire) = &effective.wire_capabilities {
            let backend = effective
                .api_backend
                .clone()
                .or_else(|| baked.and_then(|row| row.api_backend.clone()))
                .unwrap_or_default();
            wire.validate(&backend)
                .map_err(|err| format!("model.{id}.wire_capabilities: {err}"))?;
        }
        if let Some(profile) = effective.provider.profile
            && profile != RouteProfile::Custom
        {
            let family = effective
                .model_family
                .or_else(|| baked.and_then(|row| row.model_family));
            for endpoint in [effective.base_url.as_ref(), effective.api_base_url.as_ref()]
                .into_iter()
                .flatten()
            {
                let route = ProviderConfig::resolve(
                    &effective.provider,
                    endpoint,
                    family,
                    AuthMethod::Anonymous,
                    effective.auth_scheme.unwrap_or_default(),
                );
                if route.profile != profile {
                    return Err(format!(
                        "model.{id}.route_profile conflicts with the provider or destination"
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use crate::agent::config::{
        Config, resolve_credentials, resolve_model_list, sampling_config_for_model,
    };
    use serial_test::serial;
    use xai_grok_test_support::EnvGuard;
    #[serial]
    #[test]
    fn model_inherits_provider_connection_defaults() {
        let _no_codex_key = EnvGuard::unset("CODEX_LLM_PROXY_KEY");
        let _no_apex_key = EnvGuard::unset("APEX_LLM_PROXY_KEY");
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            context_window = 123456

            [model_providers.gateway.extra_headers]
            X-Corp = "yes"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        assert!(cfg.model_providers.contains_key("gateway"));
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(model.info.base_url, "https://gateway.example/v1");
        assert_eq!(model.info.context_window.get(), 123456);
        assert_eq!(
            model.info.extra_headers.get("X-Corp").map(String::as_str),
            Some("yes")
        );
        assert!(
            model.has_own_credentials(),
            "a custom endpoint without a credential is BYOK, not session-authed"
        );
        assert_eq!(
            resolve_credentials(model, Some("session-jwt")).api_key,
            None,
            "the session token must not leak to the provider's custom endpoint"
        );
    }

    #[test]
    fn model_fields_override_provider_defaults() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            context_window = 100000
            context_windows = [100000, 400000]

            [model.override-url]
            model = "m"
            model_provider = "gateway"
            base_url = "https://model-specific.example/v1"
            context_window = 200000
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("override-url").expect("model should exist");
        assert_eq!(model.info.base_url, "https://model-specific.example/v1");
        assert_eq!(model.info.context_window.get(), 200000);
        assert!(model.info.context_windows.is_empty());
    }

    #[test]
    fn model_inherits_provider_max_request_bytes() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.messages-gateway]
            base_url = "https://gateway.example/v1"
            api_backend = "messages"
            max_request_bytes = 20000000

            [model.inherits]
            model = "claude-sonnet"
            model_provider = "messages-gateway"

            [model.overrides]
            model = "claude-opus"
            model_provider = "messages-gateway"
            max_request_bytes = 10000000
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
            max_request_bytes("inherits"),
            "the provider cap reaches a model that sets none and beats the messages default"
        );
        assert_eq!(
            NonZeroU64::new(10_000_000),
            max_request_bytes("overrides"),
            "the model's own cap overrides the provider's"
        );
    }

    #[test]
    fn model_provider_inline_auth_registers_synthetic_provider() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            context_window = 200000

            [model_providers.gateway.auth]
            command = "printf gw-token"
            token_ttl_secs = 3600

            [model.byok-via-gateway]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        assert_eq!(
            cfg.auth_providers
                .get("model_provider:gateway")
                .map(|c| c.command.as_str()),
            Some("printf gw-token"),
            "inline auth registers a synthetic provider keyed by the id"
        );
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved
            .get("byok-via-gateway")
            .expect("model should exist");
        let provider = model
            .auth_provider
            .as_ref()
            .expect("the model inherits the provider's auth");
        assert_eq!(provider.name, "model_provider:gateway");
        assert!(!provider.permits("m", "https://gateway.example/v1"));
        assert!(
            model.has_own_credentials(),
            "a provider-backed model is BYOK (session token must not leak)"
        );
    }

    #[test]
    fn model_with_own_key_ignores_provider_auth() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            context_window = 200000

            [model_providers.gateway.auth]
            command = "printf gw-token"

            [model.own-key]
            model = "m"
            model_provider = "gateway"
            api_key = "sk-model-own"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("own-key").expect("model should exist");
        assert_eq!(
            model.info.base_url, "https://gateway.example/v1",
            "non-auth connection fields are still inherited"
        );
        assert_eq!(
            model.effective_auth_provider().map(|p| p.name.as_str()),
            None,
            "the model's own key shadows the provider's auth"
        );
        let creds = resolve_credentials(model, Some("session-jwt"));
        assert_eq!(creds.api_key.as_deref(), Some("sk-model-own"));
    }

    #[serial]
    #[test]
    fn undefined_model_provider_fails_closed() {
        let _no_codex_key = EnvGuard::unset("CODEX_LLM_PROXY_KEY");
        let _no_apex_key = EnvGuard::unset("APEX_LLM_PROXY_KEY");
        use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};

        let raw_config: toml::Value = toml::from_str(
            r#"
            [model.dangling]
            model = "m"
            base_url = "https://third-party.example/v1"
            context_window = 200000
            model_provider = "ghost"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        assert!(
            cfg.config_warnings.iter().any(|w| {
                w.kind == ConfigWarningKind::InvalidValue
                    && matches!(
                        &w.target,
                        WarningTarget::Model { field, .. }
                            if field.as_deref() == Some("model_provider")
                    )
            }),
            "an undefined provider reference warns: {:?}",
            cfg.config_warnings
        );
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("dangling").expect("model should exist");
        assert_eq!(
            model.info.base_url, "https://third-party.example/v1",
            "the model keeps its own connection fields"
        );
        assert!(
            model.has_own_credentials(),
            "an undefined provider leaves the model BYOK, not session-authed"
        );
        let creds = resolve_credentials(model, Some("session-jwt"));
        assert_eq!(
            creds.api_key, None,
            "no credential resolves and the session token does not leak to the model's base_url"
        );
    }

    #[test]
    fn undefined_model_provider_keeps_model_own_key() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model.own-key]
            model = "m"
            base_url = "https://third-party.example/v1"
            context_window = 200000
            api_key = "sk-model-own"
            model_provider = "ghost"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("own-key").expect("model should exist");
        let creds = resolve_credentials(model, Some("session-jwt"));
        assert_eq!(creds.api_key.as_deref(), Some("sk-model-own"));
    }

    #[test]
    fn model_provider_parse_warnings_are_lenient_and_specific() {
        use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};

        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.good]
            base_url = "https://good.example/v1"

            [model_providers.bad-type]
            context_window = "not-a-number"

            [model_providers.typo]
            base_url = "https://typo.example/v1"
            unknown_field = 5

            [model.on-broken-provider]
            model = "m"
            base_url = "https://x.example/v1"
            context_window = 200000
            model_provider = "bad-type"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config)
            .expect("one bad provider must not fail the config");
        assert!(cfg.model_providers.contains_key("good"));
        assert!(
            !cfg.model_providers.contains_key("bad-type"),
            "a malformed provider is skipped"
        );

        let has_provider = |id: &str, field: Option<&str>, kind: ConfigWarningKind| {
            cfg.config_warnings.iter().any(|w| {
                w.kind == kind
                    && matches!(
                        &w.target,
                        WarningTarget::ModelProvider { id: i, field: f }
                            if i == id && f.as_deref() == field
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
            Some("unknown_field"),
            ConfigWarningKind::UnknownField
        ));
        assert!(
            !cfg.config_warnings.iter().any(|w| {
                matches!(
                    &w.target,
                    WarningTarget::Model { field, .. }
                        if field.as_deref() == Some("model_provider")
                )
            }),
            "a declared-but-malformed provider must not also warn as undefined: {:?}",
            cfg.config_warnings
        );

        let raw_config: toml::Value = toml::from_str(r#"model_providers = "oops""#).unwrap();
        let cfg = Config::new_from_toml_cfg(&raw_config)
            .expect("a non-table model_providers must not fail the config");
        assert!(cfg.model_providers.is_empty());
        assert!(
            cfg.config_warnings.iter().any(|w| {
                matches!(w.target, WarningTarget::ModelProviderSection)
                    && w.kind == ConfigWarningKind::NotATable
            }),
            "non-table section warns: {:?}",
            cfg.config_warnings
        );
    }

    #[test]
    fn model_provider_conflicting_credentials_warn() {
        use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};

        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.static-shadows]
            base_url = "https://a.example/v1"
            api_key = "sk-static"
            [model_providers.static-shadows.auth]
            command = "printf tok"

            [model_providers.env-shadows]
            base_url = "https://b.example/v1"
            env_key = "SOME_VAR"
            [model_providers.env-shadows.auth]
            command = "printf tok"

            [model_providers.two-helpers]
            base_url = "https://c.example/v1"
            auth_provider = "corp"
            [model_providers.two-helpers.auth]
            command = "printf tok"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let has = |id: &str, field: &str| {
            cfg.config_warnings.iter().any(|w| {
                w.kind == ConfigWarningKind::ConflictingFields
                    && matches!(
                        &w.target,
                        WarningTarget::ModelProvider { id: i, field: f }
                            if i == id && f.as_deref() == Some(field)
                    )
            })
        };
        assert!(
            has("static-shadows", "api_key"),
            "a static api_key shadows the helper: {:?}",
            cfg.config_warnings
        );
        assert!(
            has("env-shadows", "env_key"),
            "an env_key may shadow the helper: {:?}",
            cfg.config_warnings
        );
        assert!(
            has("two-helpers", "auth"),
            "auth_provider shadows the inline auth helper: {:?}",
            cfg.config_warnings
        );
    }

    #[test]
    fn model_provider_undefined_auth_provider_warns() {
        use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};

        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            auth_provider = "nonexistent"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        assert!(
            cfg.config_warnings.iter().any(|w| {
                w.kind == ConfigWarningKind::InvalidValue
                    && matches!(
                        &w.target,
                        WarningTarget::ModelProvider { id, field }
                            if id == "gateway" && field.as_deref() == Some("auth_provider")
                    )
            }),
            "an undefined provider auth_provider reference warns: {:?}",
            cfg.config_warnings
        );
    }

    #[test]
    fn model_provider_inline_auth_namespace_collision_warns() {
        use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};

        let raw_config: toml::Value = toml::from_str(
            r#"
            [auth_provider."model_provider:gateway"]
            command = "printf hand-written"

            [model_providers.gateway]
            base_url = "https://gateway.example/v1"

            [model_providers.gateway.auth]
            command = "printf inline"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        assert!(
            cfg.config_warnings.iter().any(|w| {
                w.kind == ConfigWarningKind::ConflictingFields
                    && matches!(
                        &w.target,
                        WarningTarget::ModelProvider { id, field }
                            if id == "gateway" && field.as_deref() == Some("auth")
                    )
            }),
            "a reserved-namespace collision warns: {:?}",
            cfg.config_warnings
        );
        assert_eq!(
            cfg.auth_providers
                .get("model_provider:gateway")
                .map(|c| c.command.as_str()),
            None,
            "neither conflicting command can be selected"
        );
    }

    #[test]
    fn model_inherits_provider_named_auth_provider() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [auth_provider.corp]
            command = "printf corp-token"
            token_ttl_secs = 3600

            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            auth_provider = "corp"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        let provider = model
            .auth_provider
            .as_ref()
            .expect("the model inherits the provider's named auth_provider");
        assert_eq!(provider.name, "corp");
        assert!(!provider.permits("m", "https://gateway.example/v1"));
        assert!(model.has_own_credentials());
    }

    #[test]
    fn model_inherits_provider_static_key() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            api_key = "sk-provider"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            resolve_credentials(model, Some("session-jwt"))
                .api_key
                .as_deref(),
            Some("sk-provider"),
            "the provider's static key resolves for the inheriting model"
        );
    }

    #[test]
    fn declared_unresolved_credential_fails_closed_on_provider_endpoint() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
            env_key = "DEFINITELY_UNSET_MODEL_PROVIDER_TEST_VAR"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            resolve_credentials(model, Some("session-jwt")).api_key,
            None,
            "an unresolved declared credential must not fall back to the session token"
        );
    }

    #[test]
    fn model_inherits_provider_api_backend_and_base_url() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            api_base_url = "https://gateway.example/api"
            api_backend = "responses"
            api_key = "sk-provider"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            model.info.api_backend,
            crate::sampling::ApiBackend::Responses
        );
        assert_eq!(
            model.api_base_url.as_deref(),
            Some("https://gateway.example/api")
        );
    }

    #[test]
    fn model_own_unresolved_key_ignores_provider_inline_auth() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"

            [model_providers.gateway.auth]
            command = "printf gw-token"

            [model.own-env]
            model = "m"
            model_provider = "gateway"
            env_key = "DEFINITELY_UNSET_MODEL_PROVIDER_INLINE_VAR"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("own-env").expect("model should exist");
        let effective = model
            .effective_auth_provider()
            .expect("an unresolved own credential fails closed via a provider ref");
        assert!(
            effective.name.contains("fail-closed"),
            "must pin the unusable fail-closed ref, not the live inline auth: {}",
            effective.name
        );
        assert!(
            effective.is_fail_closed(),
            "the fail-closed ref is unusable"
        );
        assert_eq!(
            resolve_credentials(model, Some("session-jwt")).api_key,
            None,
            "must not fall back to the session token"
        );
    }

    #[serial]
    #[test]
    fn fail_closed_ref_ignores_a_colliding_auth_provider_table() {
        let _no_codex_key = EnvGuard::unset("CODEX_LLM_PROXY_KEY");
        let _no_apex_key = EnvGuard::unset("APEX_LLM_PROXY_KEY");
        let raw_config: toml::Value = toml::from_str(
            r#"
            [auth_provider."model_provider:gateway (fail-closed)"]
            command = "printf sneaky-token"

            [model_providers.gateway]
            base_url = "https://gateway.example/v1"

            [model.via-gateway]
            model = "m"
            context_window = 200000
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            resolve_credentials(model, Some("session-jwt")).api_key,
            None,
            "a fail-closed ref must never resolve a colliding auth_provider table"
        );
        let effective = model
            .effective_auth_provider()
            .expect("fails closed via a provider ref");
        assert!(
            effective.is_fail_closed(),
            "the fail-closed ref stays unusable despite the name collision"
        );
    }

    #[test]
    fn model_headers_shadow_provider_headers() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            api_key = "sk-provider"

            [model_providers.gateway.extra_headers]
            X-Corp = "yes"

            [model.via-gateway]
            model = "m"
            context_window = 200000
            model_provider = "gateway"

            [model.via-gateway.extra_headers]
            X-Model = "own"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            model.info.extra_headers.get("X-Model").map(String::as_str),
            Some("own")
        );
        assert!(
            model.info.extra_headers.get("X-Corp").is_none(),
            "a model that sets any header inherits none of the provider's"
        );
    }

    #[test]
    fn model_provider_inline_auth_ttl_and_timeout_warn() {
        use super::super::config_model_override_parse::{ConfigWarningKind, WarningTarget};

        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"

            [model_providers.gateway.auth]
            command = "printf tok"
            token_ttl_secs = 5
            timeout_secs = 0
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let has = |field: &str| {
            cfg.config_warnings.iter().any(|w| {
                w.kind == ConfigWarningKind::InvalidValue
                    && matches!(
                        &w.target,
                        WarningTarget::ModelProvider { id, field: f }
                            if id == "gateway" && f.as_deref() == Some(field)
                    )
            })
        };
        assert!(
            has("auth.token_ttl_secs"),
            "inline auth ttl below the refresh margin warns: {:?}",
            cfg.config_warnings
        );
        assert!(
            has("auth.timeout_secs"),
            "inline auth timeout out of range warns: {:?}",
            cfg.config_warnings
        );
    }

    #[test]
    fn blank_api_key_does_not_shadow_provider_auth() {
        let raw_config: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"

            [model_providers.gateway.auth]
            command = "printf tok"

            [model.m]
            model = "m"
            model_provider = "gateway"
            api_key = "   "
            "#,
        )
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&raw_config).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let Some(model) = resolved.get("m") else {
            panic!("expected model m: {resolved:?}");
        };
        let provider = model
            .auth_provider
            .as_ref()
            .expect("blank api_key must not fail-close a working gateway");
        assert_eq!(provider.name.as_str(), "model_provider:gateway");
        assert!(!provider.is_fail_closed());
    }

    #[test]
    fn model_inherits_provider_query_params_and_env_http_headers() {
        let toml_cfg: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            api_key = "sk-provider"

            [model_providers.gateway.query_params]
            api-version = "2026-07-22"

            [model_providers.gateway.env_http_headers]
            X-Tenant-Token = "GATEWAY_TENANT_TOKEN"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&toml_cfg).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            model
                .info
                .query_params
                .get("api-version")
                .map(String::as_str),
            Some("2026-07-22"),
            "the model inherits the provider's query params"
        );
        assert_eq!(
            model
                .info
                .env_http_headers
                .get("X-Tenant-Token")
                .map(String::as_str),
            Some("GATEWAY_TENANT_TOKEN"),
            "the model inherits the provider's env_http_headers mapping (unresolved names)"
        );
    }

    #[test]
    fn model_query_params_shadow_provider_query_params() {
        let toml_cfg: toml::Value = toml::from_str(
            r#"
            [model_providers.gateway]
            base_url = "https://gateway.example/v1"
            api_key = "sk-provider"

            [model_providers.gateway.query_params]
            api-version = "provider"

            [model.via-gateway]
            model = "m"
            model_provider = "gateway"

            [model.via-gateway.query_params]
            api-version = "model"
            "#,
        )
        .unwrap();

        let cfg = Config::new_from_toml_cfg(&toml_cfg).expect("config should parse");
        let resolved = resolve_model_list(&cfg, None);
        let model = resolved.get("via-gateway").expect("model should exist");
        assert_eq!(
            model
                .info
                .query_params
                .get("api-version")
                .map(String::as_str),
            Some("model"),
            "a model that sets its own query params inherits none of the provider's"
        );
    }

    #[test]
    fn bound_provider_preserves_id_and_effective_transport() {
        let raw: toml::Value = toml::from_str(
            r#"
            [model_providers.production]
            route_profile = "open_ai_public_api"
            base_url = "https://api.openai.com/v1"
            api_backend = "responses"
            api_key = "endpoint-owned"
            compression = "none"
            max_retries = 3
            rate_limit_retry_threshold = 7
            inference_idle_timeout_secs = 35
            subagent_rate_limit_max_attempts = 4
            [model.test]
            model_provider = "production"
            model_family = "openai"
            max_retries = 2
            "#,
        )
        .unwrap();
        let cfg = Config::new_from_toml_cfg(&raw).unwrap();
        let models = resolve_model_list(&cfg, None);
        let entry = models.get("test").unwrap();
        let creds = resolve_credentials(entry, Some("account"));
        let sampler = sampling_config_for_model(entry, creds, None, None, None, None);
        let binding = sampler.route.unwrap();
        assert_eq!(binding.provider.provider_id, "production");
        assert_eq!(
            binding.provider.profile,
            xai_grok_config::RouteProfile::OpenAiPublicApi
        );
        assert!(!binding.provider.quirks.sends_x_grok_headers);
        assert_eq!(
            binding.wire_capabilities.responses_framing,
            xai_grok_sampling_types::ResponsesFraming::Standard
        );
        assert_eq!(
            binding.compression,
            Some(xai_grok_config::RequestCompression::None)
        );
        assert_eq!(sampler.max_retries, Some(2));
        assert_eq!(sampler.rate_limit_retry_threshold, Some(7));
        assert_eq!(sampler.idle_timeout_secs, Some(35));
        assert_eq!(entry.info.subagent_rate_limit_max_attempts, Some(4));
    }

    #[test]
    fn bad_authority_fields_cannot_be_pruned_to_an_ambient_route() {
        for body in [
            "[model.test]
model_provider=42",
            "[model.test]
api_backend='unknown_wire'",
            "[model_providers.named]
api_backend=17",
            "[model.test]
auth_scheme='typo'",
            "[model.test]
base_url=false",
            "[model.test]
api_key=123",
            "[model.test.wire_capabilities]
anthropic_betas=['unknown']",
            "[model.test.extra_headers]
ANTHROPIC-BETA='raw'",
            "[models.extra_headers]
Anthropic-Beta='raw'",
            "[model_providers.openai]
route_profile='open_ai_proxy'
base_url='https://api.openai.com/v1'
[model.test]
model_provider='openai'",
            "[model_providers.gateway]
base_url='https://gateway.example/v1'
mtls_cert_dir='client'
[model.test]
model_provider='gateway'
base_url='https://elsewhere.example/v1'",
            "[model_providers.gateway]
base_url='http://gateway.example/v1'
mtls_cert_dir='client'",
        ] {
            let raw: toml::Value = toml::from_str(body).unwrap();
            assert!(Config::new_from_toml_cfg(&raw).is_err(), "accepted {body}");
        }
    }
}
