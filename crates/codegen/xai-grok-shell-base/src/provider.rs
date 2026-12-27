//! Bind the selected endpoint after credential selection. Recheck the actual
//! destination independently of the requested profile at every HTTP boundary.
use crate::util::{is_trusted_cli_chat_proxy_url, is_trusted_xai_https_url, is_xai_api_bearer_url};
use url::Url;
pub use xai_grok_config::{RequestCompression, RouteProfile};
use xai_grok_sampling_types::{ApiBackend, AuthScheme, ModelFamily, WireCapabilities};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthMethod {
    SessionToken,
    ApiKey,
    ExecCommand,
    LeasedCredential,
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
    pub supports_websockets: bool,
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
        let id = selection.provider_id.as_deref().unwrap_or(match selection.profile {
            Some(ChatGptPlan) => "chatgpt_plan",
            Some(CopilotPlan) => "copilot_plan",
            _ => default_id,
        });
        let profile = match selection.profile {
            // Explicit leased routes never silently downgrade to `Custom` or BYOK.
            Some(ChatGptPlan) => ChatGptPlan,
            Some(CopilotPlan) => CopilotPlan,
            Some(requested) if requested != native => Custom,
            _ => native,
        };
        let is_leased = matches!(profile, ChatGptPlan | CopilotPlan);
        let leased_origin_valid = auth_scheme == AuthScheme::Bearer
            && match profile {
                ChatGptPlan => {
                    auth_method == AuthMethod::LeasedCredential
                        && is_pinned_chatgpt_plan_url(endpoint.as_ref())
                }
                CopilotPlan => {
                    auth_method == AuthMethod::LeasedCredential
                        && is_pinned_copilot_plan_url(endpoint.as_ref())
                }
                _ => false,
            };
        let deployment = if profile == Custom {
            Deployment::Custom
        } else if is_leased {
            if leased_origin_valid {
                Deployment::Direct
            } else {
                Deployment::Custom
            }
        } else if proxy {
            Deployment::ManagedProxy
        } else {
            Deployment::Direct
        };
        let private = !is_leased && first_party && profile != Custom;
        let xai_hosted =
            profile == XaiFirstParty && (!proxy || matches!(family, None | Some(ModelFamily::Xai)));
        let managed_openai = profile == OpenAiProxy && deployment == Deployment::ManagedProxy;
        let quirks = ProviderQuirks {
            sends_x_grok_headers: private,
            sends_proxy_auth_headers: private && proxy && auth_method == AuthMethod::SessionToken,
            sends_internal_lite_header: false,
            allow_24h_cache_retention: managed_openai,
            requires_prompt_cache_key: managed_openai,
            supports_store_false: deployment == Deployment::ManagedProxy
                || !matches!(profile, AnthropicFirstParty | GoogleGemini | Vertex),
            rejects_x_search_custom_call: profile != XaiFirstParty || openai,
            supports_no_inline_citations: private && xai_hosted,
            accepts_client_tool_search: !xai_hosted && !is_leased,
            supports_websockets: !is_leased
                && ((managed_openai
                    && auth_method == AuthMethod::SessionToken
                    && endpoint.as_ref().is_some_and(has_clean_https_origin))
                    || (profile == OpenAiPublicApi
                        && deployment == Deployment::Direct
                        && auth_method == AuthMethod::ApiKey
                        && auth_scheme == AuthScheme::Bearer
                        && is_exact_openai_public_v1_url(endpoint.as_ref()))),
        };
        Self {
            provider_id: id.to_owned(),
            profile,
            deployment,
            auth_method,
            auth_scheme,
            endpoint,
            session_token_allowed: !is_leased
                && private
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
                (RouteProfile::ChatGptPlan, Deployment::Direct) => {
                    self.auth_method == AuthMethod::LeasedCredential
                        && self.auth_scheme == AuthScheme::Bearer
                        && is_pinned_chatgpt_plan_url(self.endpoint.as_ref())
                }
                (RouteProfile::CopilotPlan, Deployment::Direct) => {
                    self.auth_method == AuthMethod::LeasedCredential
                        && self.auth_scheme == AuthScheme::Bearer
                        && is_pinned_copilot_plan_url(self.endpoint.as_ref())
                }
                _ => self.admits_lite(base_url),
            }
    }

    /// Strict route, credential, and wire eligibility gate for OpenAI Responses WebSocket v2.
    /// Permits WS ONLY when `backend == ApiBackend::Responses` and one of:
    /// - `RouteProfile::OpenAiProxy` with `Deployment::ManagedProxy` and `AuthMethod::SessionToken`, OR
    /// - `RouteProfile::OpenAiPublicApi` with `Deployment::Direct`, exact URL
    ///   `https://api.openai.com/v1` (zero userinfo, query string, or fragment), and static
    ///   `AuthMethod::ApiKey`.
    /// Explicitly rejects `ExecCommand`, `LeasedCredential` (`ChatGptPlan`/`CopilotPlan`),
    /// `Custom`, Azure/Bedrock/Vertex, and any mismatched origin or auth method.
    pub fn admits_responses_ws(
        &self,
        base_url: &str,
        auth_method: AuthMethod,
        backend: ApiBackend,
    ) -> bool {
        if backend != ApiBackend::Responses
            || !self.quirks.supports_websockets
            || self.auth_method != auth_method
            || !self.matches_endpoint(base_url)
        {
            return false;
        }
        match (self.profile, self.deployment, auth_method) {
            (RouteProfile::OpenAiProxy, Deployment::ManagedProxy, AuthMethod::SessionToken) => {
                self.session_token_allowed
                    && self.endpoint.as_ref().is_some_and(has_clean_https_origin)
                    && is_trusted_cli_chat_proxy_url(base_url)
            }
            (RouteProfile::OpenAiPublicApi, Deployment::Direct, AuthMethod::ApiKey) => {
                self.auth_scheme == AuthScheme::Bearer
                    && is_exact_openai_public_v1_url(self.endpoint.as_ref())
            }
            _ => false,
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

    pub fn is_leased(&self) -> bool {
        matches!(
            self.profile,
            RouteProfile::ChatGptPlan | RouteProfile::CopilotPlan
        ) || self.auth_method == AuthMethod::LeasedCredential
    }

    pub fn permits_header(&self, name: &str, actual_url: &str) -> bool {
        let bound_origin = || {
            self.endpoint.as_ref().is_some_and(|base| {
                Url::parse(actual_url).is_ok_and(|dest| base.origin() == dest.origin())
            })
        };
        let name = name.to_ascii_lowercase();
        match name.as_str() {
            "cookie"
            | "proxy-authorization"
            | "chatgpt-account-id"
            | "openai-organization"
            | "openai-project"
            | "x-codex-beta-features"
            | "session-id"
            | "x-api-key"
            | "x-goog-api-key"
                if self.is_leased() =>
            {
                false
            }
            "anthropic-beta"
            | "x-openai-internal-codex-responses-lite"
            | "x-openai-subagent"
            | "x-codex-parent-thread-id"
            | "x-codex-window-id"
            | "x-codex-turn-metadata" => false,
            "copilot-integration-id" if self.profile == RouteProfile::CopilotPlan => false,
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

fn has_clean_https_origin(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

fn is_exact_openai_public_v1_url(url: Option<&Url>) -> bool {
    url.is_some_and(|u| {
        has_clean_https_origin(u)
            && u.host_str() == Some("api.openai.com")
            && u.path() == "/v1"
    })
}

fn is_pinned_chatgpt_plan_url(url: Option<&Url>) -> bool {
    url.is_some_and(|u| {
        has_clean_https_origin(u)
            && u.host_str() == Some("api.openai.com")
            && (u.path() == "/v1" || u.path().starts_with("/v1/"))
    })
}

fn is_pinned_copilot_plan_url(url: Option<&Url>) -> bool {
    url.is_some_and(|u| has_clean_https_origin(u) && u.host_str() == Some("api.githubcopilot.com"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn managed_responses_accept_store_false_for_google_and_anthropic() {
        for family in [ModelFamily::Google, ModelFamily::Anthropic] {
            let route = ProviderConfig::resolve(
                &ProviderSelection::default(),
                crate::env::PROD_CLI_CHAT_PROXY_BASE_URL,
                Some(family),
                AuthMethod::SessionToken,
                AuthScheme::Bearer,
            );
            assert_eq!(route.deployment, Deployment::ManagedProxy);
            assert!(route.quirks.supports_store_false);
        }
    }

    #[test]
    fn plans_require_bearer_and_reject_ambient_headers() {
        for (profile, url) in [
            (RouteProfile::ChatGptPlan, "https://api.openai.com/v1"),
            (RouteProfile::CopilotPlan, "https://api.githubcopilot.com"),
        ] {
            let resolve = |scheme| {
                ProviderConfig::resolve(
                    &ProviderSelection {
                        profile: Some(profile),
                        ..Default::default()
                    },
                    url,
                    None,
                    AuthMethod::LeasedCredential,
                    scheme,
                )
            };
            let wrong = resolve(AuthScheme::XApiKey);
            assert_eq!(wrong.deployment, Deployment::Custom);
            assert!(!wrong.admits_openai(url));
            let route = resolve(AuthScheme::Bearer);
            for name in [
                "Cookie",
                "ChatGPT-Account-Id",
                "OpenAI-Organization",
                "OpenAI-Project",
                "x-codex-beta-features",
                "Session-Id",
                "X-Api-Key",
                "X-Goog-Api-Key",
            ] {
                assert!(!route.permits_header(name, url));
            }
        }
    }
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

    #[test]
    fn leased_routes_are_strictly_opt_in_pinned_and_strip_override_headers() {
        // Without explicit opt-in, api.githubcopilot.com stays Custom.
        let ambient = ProviderConfig::resolve(
            &ProviderSelection::default(),
            "https://api.githubcopilot.com",
            Some(ModelFamily::OpenAi),
            AuthMethod::LeasedCredential,
            AuthScheme::Bearer,
        );
        assert_eq!(ambient.profile, RouteProfile::Custom);

        // ChatGptPlan requires LeasedCredential + pinned https://api.openai.com/v1.
        let chatgpt = ProviderConfig::resolve(
            &ProviderSelection {
                profile: Some(RouteProfile::ChatGptPlan),
                ..Default::default()
            },
            "https://api.openai.com/v1",
            Some(ModelFamily::OpenAi),
            AuthMethod::LeasedCredential,
            AuthScheme::Bearer,
        );
        assert_eq!(chatgpt.profile, RouteProfile::ChatGptPlan);
        assert_eq!(chatgpt.deployment, Deployment::Direct);
        assert!(!chatgpt.session_token_allowed);
        assert!(!chatgpt.quirks.sends_x_grok_headers);
        assert!(!chatgpt.quirks.sends_proxy_auth_headers);
        assert!(!chatgpt.quirks.sends_internal_lite_header);
        assert!(!chatgpt.quirks.allow_24h_cache_retention);
        assert!(!chatgpt.quirks.accepts_client_tool_search);
        assert!(!chatgpt.quirks.supports_websockets);
        assert!(chatgpt.admits_openai("https://api.openai.com/v1"));

        // Wrong origin or wrong auth method must NEVER silently downgrade to Custom/BYOK;
        // profile stays ChatGptPlan while deployment/admits_openai fail closed.
        let wrong_origin = ProviderConfig::resolve(
            &ProviderSelection {
                profile: Some(RouteProfile::ChatGptPlan),
                ..Default::default()
            },
            "https://evil.example.com/v1",
            Some(ModelFamily::OpenAi),
            AuthMethod::LeasedCredential,
            AuthScheme::Bearer,
        );
        assert_eq!(wrong_origin.profile, RouteProfile::ChatGptPlan);
        assert_eq!(wrong_origin.deployment, Deployment::Custom);
        assert!(!wrong_origin.admits_openai("https://evil.example.com/v1"));
        assert!(!wrong_origin.session_token_allowed);

        let wrong_auth = ProviderConfig::resolve(
            &ProviderSelection {
                profile: Some(RouteProfile::ChatGptPlan),
                ..Default::default()
            },
            "https://api.openai.com/v1",
            Some(ModelFamily::OpenAi),
            AuthMethod::ApiKey,
            AuthScheme::Bearer,
        );
        assert_eq!(wrong_auth.profile, RouteProfile::ChatGptPlan);
        assert_eq!(wrong_auth.deployment, Deployment::Custom);
        assert!(!wrong_auth.admits_openai("https://api.openai.com/v1"));

        // CopilotPlan pins https://api.githubcopilot.com and strips user Copilot-Integration-Id.
        let copilot = ProviderConfig::resolve(
            &ProviderSelection {
                profile: Some(RouteProfile::CopilotPlan),
                ..Default::default()
            },
            "https://api.githubcopilot.com",
            Some(ModelFamily::OpenAi),
            AuthMethod::LeasedCredential,
            AuthScheme::Bearer,
        );
        assert_eq!(copilot.profile, RouteProfile::CopilotPlan);
        assert!(!copilot.session_token_allowed);
        assert!(!copilot.quirks.sends_x_grok_headers);
        assert!(!copilot.quirks.sends_proxy_auth_headers);
        assert!(!copilot.quirks.sends_internal_lite_header);
        assert!(!copilot.quirks.allow_24h_cache_retention);
        assert!(!copilot.quirks.accepts_client_tool_search);
        assert!(!copilot.quirks.supports_websockets);
        assert!(
            !copilot.permits_header("Copilot-Integration-Id", "https://api.githubcopilot.com"),
            "user extra_headers copy of Copilot-Integration-Id must be stripped"
        );
    }

    #[test]
    fn admits_responses_ws_enforces_strict_route_and_credential_restrictions() {
        let proxy_url = crate::env::PROD_CLI_CHAT_PROXY_BASE_URL;
        let openai_proxy = ProviderConfig::resolve(
            &ProviderSelection::default(),
            proxy_url,
            Some(ModelFamily::Codex),
            AuthMethod::SessionToken,
            AuthScheme::Bearer,
        );
        assert!(openai_proxy.admits_responses_ws(
            proxy_url,
            AuthMethod::SessionToken,
            ApiBackend::Responses
        ));
        assert!(!openai_proxy.admits_responses_ws(
            proxy_url,
            AuthMethod::SessionToken,
            ApiBackend::ChatCompletions
        ));
        assert!(!openai_proxy.admits_responses_ws(
            proxy_url,
            AuthMethod::ApiKey,
            ApiBackend::Responses
        ));
        assert!(!openai_proxy.admits_responses_ws(
            "https://api.openai.com/v1",
            AuthMethod::SessionToken,
            ApiBackend::Responses
        ));

        let openai_proxy_apikey = ProviderConfig::resolve(
            &ProviderSelection::default(),
            proxy_url,
            Some(ModelFamily::OpenAi),
            AuthMethod::ApiKey,
            AuthScheme::Bearer,
        );
        assert!(!openai_proxy_apikey.admits_responses_ws(
            proxy_url,
            AuthMethod::ApiKey,
            ApiBackend::Responses
        ));

        let openai_public = ProviderConfig::resolve(
            &ProviderSelection::default(),
            "https://api.openai.com/v1",
            Some(ModelFamily::OpenAi),
            AuthMethod::ApiKey,
            AuthScheme::Bearer,
        );
        assert!(openai_public.admits_responses_ws(
            "https://api.openai.com/v1",
            AuthMethod::ApiKey,
            ApiBackend::Responses
        ));
        assert!(!openai_public.admits_responses_ws(
            "https://api.openai.com/v1",
            AuthMethod::ApiKey,
            ApiBackend::Messages
        ));
        assert!(!openai_public.admits_responses_ws(
            "https://evil.example.com/v1",
            AuthMethod::ApiKey,
            ApiBackend::Responses
        ));

        // Reject OpenAiProxy URLs carrying userinfo, non-default ports, query strings, or fragments.
        let parsed_proxy = Url::parse(proxy_url).expect("valid prod proxy url");
        let proxy_host = parsed_proxy.host_str().expect("proxy host");
        let proxy_path = parsed_proxy.path();
        for tainted_proxy_url in [
            format!("https://user:pass@{proxy_host}{proxy_path}"),
            format!("https://user@{proxy_host}{proxy_path}"),
            format!("https://{proxy_host}:8443{proxy_path}"),
            format!("{proxy_url}?override=1"),
            format!("{proxy_url}#frag"),
            format!("https://user:pass@{proxy_host}{proxy_path}?override=1#frag"),
        ] {
            let route = ProviderConfig::resolve(
                &ProviderSelection::default(),
                &tainted_proxy_url,
                Some(ModelFamily::Codex),
                AuthMethod::SessionToken,
                AuthScheme::Bearer,
            );
            assert!(
                !route.quirks.supports_websockets,
                "tainted OpenAiProxy URL {tainted_proxy_url} must not set supports_websockets"
            );
            assert!(
                !route.admits_responses_ws(
                    &tainted_proxy_url,
                    AuthMethod::SessionToken,
                    ApiBackend::Responses
                ),
                "tainted OpenAiProxy URL {tainted_proxy_url} must not admit Responses WS"
            );
        }

        // Reject dynamic ExecCommand, LeasedCredential (ChatGptPlan / CopilotPlan), Custom,
        // Azure/Vertex/Anthropic, and any URL with userinfo, query, fragment, port, or extra path.
        for (selection, url, auth) in [
            (
                ProviderSelection::default(),
                "https://api.openai.com/v1",
                AuthMethod::ExecCommand,
            ),
            (
                ProviderSelection::default(),
                "https://api.openai.com/v1",
                AuthMethod::SessionToken,
            ),
            (
                ProviderSelection {
                    profile: Some(RouteProfile::ChatGptPlan),
                    ..Default::default()
                },
                "https://api.openai.com/v1",
                AuthMethod::LeasedCredential,
            ),
            (
                ProviderSelection {
                    profile: Some(RouteProfile::CopilotPlan),
                    ..Default::default()
                },
                "https://api.githubcopilot.com",
                AuthMethod::LeasedCredential,
            ),
            (
                ProviderSelection {
                    profile: Some(RouteProfile::Custom),
                    ..Default::default()
                },
                "https://api.openai.com/v1",
                AuthMethod::ApiKey,
            ),
            (
                ProviderSelection::default(),
                "https://example.openai.azure.com/v1",
                AuthMethod::ApiKey,
            ),
            (
                ProviderSelection::default(),
                "https://us-east1-aiplatform.googleapis.com/v1",
                AuthMethod::ApiKey,
            ),
            (
                ProviderSelection::default(),
                "https://bedrock-runtime.us-east-1.amazonaws.com/v1",
                AuthMethod::ApiKey,
            ),
            (
                ProviderSelection::default(),
                "https://user:pass@api.openai.com/v1",
                AuthMethod::ApiKey,
            ),
            (
                ProviderSelection::default(),
                "https://api.openai.com/v1?foo=bar",
                AuthMethod::ApiKey,
            ),
            (
                ProviderSelection::default(),
                "https://api.openai.com/v1#frag",
                AuthMethod::ApiKey,
            ),
            (
                ProviderSelection::default(),
                "https://api.openai.com:8443/v1",
                AuthMethod::ApiKey,
            ),
            (
                ProviderSelection::default(),
                "https://api.openai.com/v1/extra",
                AuthMethod::ApiKey,
            ),
        ] {
            let route = ProviderConfig::resolve(
                &selection,
                url,
                Some(ModelFamily::OpenAi),
                auth,
                AuthScheme::Bearer,
            );
            assert!(
                !route.admits_responses_ws(url, auth, ApiBackend::Responses),
                "route {selection:?} url={url} auth={auth:?} must not admit Responses WS"
            );
        }
    }
}
