//! Bind the selected endpoint after credential selection. Recheck the actual
//! destination independently of the requested profile at every HTTP boundary.
use crate::util::{is_trusted_cli_chat_proxy_url, is_trusted_xai_https_url, is_xai_api_bearer_url};
use url::Url;
pub use xai_grok_config::{RequestCompression, RouteProfile};
use xai_grok_sampling_types::{AuthScheme, ModelFamily, WireCapabilities};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthMethod {
    SessionToken,
    ApiKey,
    ExecCommand,
    Anonymous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deployment {
    ManagedProxy,
    Direct,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProviderSelection {
    pub provider_id: Option<String>,
    pub profile: Option<RouteProfile>,
    pub compression: Option<RequestCompression>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderQuirks {
    pub sends_x_grok_headers: bool,
    pub sends_proxy_auth_headers: bool,
    pub sends_internal_lite_header: bool,
    pub allow_24h_cache_retention: bool,
    pub requires_prompt_cache_key: bool,
    pub supports_store_false: bool,
    pub rejects_x_search_custom_call: bool,
    pub supports_no_inline_citations: bool,
    pub accepts_client_tool_search: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfig {
    pub provider_id: String,
    pub profile: RouteProfile,
    pub deployment: Deployment,
    pub auth_method: AuthMethod,
    pub auth_scheme: AuthScheme,
    pub session_token_allowed: bool,
    pub quirks: ProviderQuirks,
    endpoint: Option<Url>,
}

/// Distinguish model table keys that share a wire slug and destination.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HelperScope {
    pub model_key: String,
    pub name: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelBinding {
    pub provider: ProviderConfig,
    pub helper_scope: Option<HelperScope>,
    pub wire_capabilities: WireCapabilities,
    pub model_family: Option<ModelFamily>,
    pub compression: Option<RequestCompression>,
    pub strict_responses_input: bool,
    pub normalize_content_types: bool,
}

impl ProviderConfig {
    pub fn resolve(
        selection: &ProviderSelection,
        base_url: &str,
        family: Option<ModelFamily>,
        auth_method: AuthMethod,
        auth_scheme: AuthScheme,
    ) -> Self {
        use RouteProfile::*;
        let endpoint = Url::parse(base_url).ok();
        let host = endpoint
            .as_ref()
            .filter(|url| url.scheme() == "https")
            .and_then(Url::host_str)
            .unwrap_or_default();
        let proxy = is_trusted_cli_chat_proxy_url(base_url);
        let first_party = is_trusted_xai_https_url(base_url);
        let openai = matches!(family, Some(ModelFamily::OpenAi | ModelFamily::Codex));
        // The table key is provenance. Only the destination and, on the
        // managed proxy, the selected model family determine route behavior.
        let (native, default_id) = if proxy {
            match family {
                Some(ModelFamily::OpenAi | ModelFamily::Codex) => (OpenAiProxy, "openai"),
                Some(ModelFamily::Google) => (GoogleGemini, "google"),
                Some(ModelFamily::Anthropic) => (AnthropicFirstParty, "anthropic"),
                _ => (XaiFirstParty, "xai"),
            }
        } else {
            match host {
                "api.openai.com" => (OpenAiPublicApi, "openai"),
                "api.anthropic.com" => (AnthropicFirstParty, "anthropic"),
                "generativelanguage.googleapis.com" => (GoogleGemini, "google"),
                _ if vertex_host(host) => (Vertex, "vertex"),
                _ if first_party => (XaiFirstParty, "xai"),
                _ => (Custom, "custom"),
            }
        };
        let id = selection.provider_id.as_deref().unwrap_or(default_id);
        let profile = match selection.profile {
            Some(requested) if requested != native => Custom,
            _ => native,
        };
        let deployment = if profile == Custom {
            Deployment::Custom
        } else if proxy {
            Deployment::ManagedProxy
        } else {
            Deployment::Direct
        };
        let private = first_party && profile != Custom;
        let xai_hosted =
            profile == XaiFirstParty && (!proxy || matches!(family, None | Some(ModelFamily::Xai)));
        let managed_openai = profile == OpenAiProxy && deployment == Deployment::ManagedProxy;
        let quirks = ProviderQuirks {
            sends_x_grok_headers: private,
            sends_proxy_auth_headers: private && proxy && auth_method == AuthMethod::SessionToken,
            sends_internal_lite_header: false,
            allow_24h_cache_retention: managed_openai,
            requires_prompt_cache_key: managed_openai,
            supports_store_false: !matches!(profile, AnthropicFirstParty | GoogleGemini | Vertex),
            rejects_x_search_custom_call: profile != XaiFirstParty || openai,
            supports_no_inline_citations: private && xai_hosted,
            accepts_client_tool_search: !xai_hosted,
        };
        Self {
            provider_id: id.to_owned(),
            profile,
            deployment,
            auth_method,
            auth_scheme,
            endpoint,
            session_token_allowed: private
                && auth_scheme == AuthScheme::Bearer
                && is_xai_api_bearer_url(base_url),
            quirks,
        }
    }

    pub fn utility(base_url: &str, session: bool) -> Self {
        let method = if session {
            AuthMethod::SessionToken
        } else {
            AuthMethod::ApiKey
        };
        Self::resolve(
            &ProviderSelection::default(),
            base_url,
            None,
            method,
            AuthScheme::Bearer,
        )
    }

    /// A private extension must be bound to this exact authenticated endpoint.
    /// Public BYOK and the managed OpenAI proxy always use Standard.
    pub fn admits_lite(&self, base_url: &str) -> bool {
        self.quirks.sends_internal_lite_header
            && self.profile == RouteProfile::XaiFirstParty
            && self.deployment == Deployment::Direct
            && self.auth_method != AuthMethod::Anonymous
            && self.matches_endpoint(base_url)
            && is_trusted_xai_https_url(base_url)
            && !is_trusted_cli_chat_proxy_url(base_url)
    }

    pub fn admits_openai(&self, base_url: &str) -> bool {
        self.matches_endpoint(base_url)
            && match (self.profile, self.deployment) {
                (RouteProfile::OpenAiProxy, Deployment::ManagedProxy) => {
                    is_trusted_cli_chat_proxy_url(base_url)
                }
                (RouteProfile::OpenAiPublicApi, Deployment::Direct) => {
                    self.endpoint.as_ref().is_some_and(|url| {
                        url.scheme() == "https"
                            && url.host_str() == Some("api.openai.com")
                            && url.port().is_none()
                    })
                }
                _ => self.admits_lite(base_url),
            }
    }

    pub fn matches_endpoint(&self, base_url: &str) -> bool {
        self.endpoint
            .as_ref()
            .is_some_and(|url| Url::parse(base_url).as_ref() == Ok(url))
    }

    pub fn allows_session(&self, base_url: &str) -> bool {
        self.auth_method == AuthMethod::SessionToken
            && self.session_token_allowed
            && self.matches_endpoint(base_url)
            && is_xai_api_bearer_url(base_url)
    }

    pub fn permits_header(&self, name: &str, actual_url: &str) -> bool {
        let bound_origin = || {
            self.endpoint.as_ref().is_some_and(|base| {
                Url::parse(actual_url).is_ok_and(|dest| base.origin() == dest.origin())
            })
        };
        let name = name.to_ascii_lowercase();
        match name.as_str() {
            "anthropic-beta"
            | "x-openai-internal-codex-responses-lite"
            | "x-openai-subagent"
            | "x-codex-parent-thread-id"
            | "x-codex-window-id"
            | "x-codex-turn-metadata" => false,
            "x-xai-token-auth" | "x-authenticateresponse" => {
                self.quirks.sends_x_grok_headers
                    && self.quirks.sends_proxy_auth_headers
                    && self.auth_method == AuthMethod::SessionToken
                    && self.session_token_allowed
                    && bound_origin()
                    && is_trusted_cli_chat_proxy_url(actual_url)
            }
            "x-compaction-at" | "x-compactions-remaining" => {
                self.quirks.sends_x_grok_headers
                    && bound_origin()
                    && is_trusted_xai_https_url(actual_url)
            }
            _ if name.starts_with("x-grok-") || name.starts_with("x-xai-") => {
                self.quirks.sends_x_grok_headers
                    && bound_origin()
                    && is_trusted_xai_https_url(actual_url)
            }
            _ => true,
        }
    }
}

fn vertex_host(host: &str) -> bool {
    host == "aiplatform.googleapis.com"
        || host
            .strip_suffix("-aiplatform.googleapis.com")
            .is_some_and(|region| !region.is_empty() && !region.contains('.'))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_managed_openai_allows_extended_retention() {
        for (base, allowed) in [
            (crate::env::PROD_CLI_CHAT_PROXY_BASE_URL, true),
            ("https://api.openai.com/v1", false),
            ("https://example.openai.azure.com/v1", false),
            ("https://api.x.ai/v1", false),
        ] {
            let p = ProviderConfig::resolve(
                &ProviderSelection::default(),
                base,
                Some(ModelFamily::Codex),
                AuthMethod::ApiKey,
                AuthScheme::Bearer,
            );
            assert_eq!(p.quirks.allow_24h_cache_retention, allowed);
            assert!(!p.quirks.sends_internal_lite_header);
        }
    }
    #[test]
    fn named_providers_keep_their_identity_and_native_profile() {
        for (id, url, profile) in [
            (
                "personal",
                "https://api.x.ai/v1",
                RouteProfile::XaiFirstParty,
            ),
            (
                "us",
                "https://us-east1-aiplatform.googleapis.com/v1",
                RouteProfile::Vertex,
            ),
            (
                "messages",
                "https://api.anthropic.com",
                RouteProfile::AnthropicFirstParty,
            ),
            (
                "primary",
                "https://api.openai.com/v1",
                RouteProfile::OpenAiPublicApi,
            ),
        ] {
            for requested in [None, Some(profile)] {
                let route = ProviderConfig::resolve(
                    &ProviderSelection {
                        provider_id: Some(id.to_owned()),
                        profile: requested,
                        ..Default::default()
                    },
                    url,
                    None,
                    AuthMethod::SessionToken,
                    AuthScheme::Bearer,
                );
                assert_eq!(route.provider_id, id);
                assert_eq!(route.profile, profile);
                assert_eq!(
                    route.allows_session(url),
                    profile == RouteProfile::XaiFirstParty
                );
            }
        }
    }

    #[test]
    fn managed_proxy_separates_model_quirks_from_destination_trust() {
        let url = crate::env::PROD_CLI_CHAT_PROXY_BASE_URL;
        for (family, profile) in [
            (ModelFamily::Google, RouteProfile::GoogleGemini),
            (ModelFamily::Anthropic, RouteProfile::AnthropicFirstParty),
            (ModelFamily::Codex, RouteProfile::OpenAiProxy),
            (ModelFamily::Xai, RouteProfile::XaiFirstParty),
        ] {
            let route = ProviderConfig::resolve(
                &ProviderSelection::default(),
                url,
                Some(family),
                AuthMethod::SessionToken,
                AuthScheme::Bearer,
            );
            assert_eq!(route.profile, profile);
            assert_eq!(route.deployment, Deployment::ManagedProxy);
            assert!(route.allows_session(url));
            assert!(route.permits_header("x-xai-token-auth", url));
            assert_eq!(
                route.quirks.supports_no_inline_citations,
                family == ModelFamily::Xai
            );
            assert_eq!(
                route.quirks.accepts_client_tool_search,
                family != ModelFamily::Xai
            );
        }
    }

    #[test]
    fn flags_cannot_override_origin_or_provider() {
        let mut p = ProviderConfig::utility("https://api.x.ai/v1", true);
        p.quirks.sends_proxy_auth_headers = true;
        for url in [
            "http://api.x.ai",
            "https://api.x.ai.example.org",
            "https://localhost",
            "invalid",
            "https://api.openai.com/v1",
        ] {
            assert!(!p.allows_session(url));
            for name in [
                "X-GroK-Session-Id",
                "x-xai-token-auth",
                "X-XaI-Experimental",
                "X-AuthenticateResponse",
            ] {
                assert!(!p.permits_header(name, url));
            }
        }
        let selection = ProviderSelection {
            provider_id: Some("named".into()),
            profile: Some(RouteProfile::OpenAiPublicApi),
            ..Default::default()
        };
        let p = ProviderConfig::resolve(
            &selection,
            "https://api.x.ai/v1",
            None,
            AuthMethod::SessionToken,
            AuthScheme::Bearer,
        );
        assert!(!p.session_token_allowed && !p.quirks.sends_x_grok_headers);
    }
}
