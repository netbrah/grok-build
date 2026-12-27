//! Legacy memory operations resolve against one committed chat-state binding.
//! A model switch can affect the next operation, never the rest of a batch.

use std::sync::Arc;

use xai_chat_state::{AuthType, ChatStateHandle, RequestTransportBinding};
use xai_grok_config_types::MemoryEmbeddingConfig;
use xai_grok_login::AuthManager;
use xai_grok_memory::embedding::{ApiEmbeddingProvider, EmbeddingRouteResolver};
use xai_grok_sampler::{BearerResolver as _, SamplerConfig};
use xai_grok_sampling_types::Embeddings;
use xai_grok_shell_base::provider::AuthMethod;

use super::sampler_turn::{AccountScope, TurnBearer};
use crate::agent::config;
use crate::agent::remote_config::ModelsManager;
use crate::session::persistence::{PersistenceMsg, close_memory_export};

pub(super) struct SessionEmbeddingResolver {
    pub(super) chat: ChatStateHandle,
    pub(super) models: ModelsManager,
    pub(super) auth_manager: Option<Arc<AuthManager>>,
    pub(super) persistence: tokio::sync::mpsc::UnboundedSender<PersistenceMsg>,
    pub(super) session_id: String,
}

fn active_config(binding: RequestTransportBinding, model: &str) -> Option<SamplerConfig> {
    let cfg = binding.config;
    let credentials = binding.credentials;
    let route = credentials.route?;
    let provider = &route.provider;
    let session = credentials.auth_type == AuthType::SessionToken;
    if route.wire_capabilities.embeddings == Embeddings::None
        || !provider.matches_endpoint(&cfg.base_url)
        || session != (provider.auth_method == AuthMethod::SessionToken)
        || (session && !provider.allows_session(&cfg.base_url))
    {
        return None;
    }
    let mut extra_headers = cfg.extra_headers;
    config::inject_route_headers(&mut extra_headers, provider, &cfg.base_url);
    Some(SamplerConfig {
        model: model.to_owned(),
        auth_scheme: provider.auth_scheme,
        route: Some(route),
        base_url: cfg.base_url,
        mtls_cert_dir: cfg.mtls_cert_dir,
        api_backend: cfg.api_backend,
        query_params: cfg.query_params,
        extra_headers,
        env_http_headers: cfg.env_http_headers,
        uses_session_token: session,
        api_key: credentials.api_key.filter(|_| !session),
        client_version: credentials.client_version,
        ..Default::default()
    })
}

impl SessionEmbeddingResolver {
    fn explicit_config(
        &self,
        id: &str,
        model: &str,
        client_version: Option<String>,
    ) -> Option<SamplerConfig> {
        let rows = self.models.models();
        let selected = super::memory_route::memory_model(&rows, model, Some(id)).ok()?;
        let mut candidates = rows.values().filter(|entry| {
            entry
                .info()
                .wire_capabilities
                .as_ref()
                .is_some_and(|wire| wire.embeddings != Embeddings::None)
                && super::memory_route::matches_provider(entry, id)
        });
        let (entry, wire_model) = match selected {
            Some(selected) => selected,
            None => (candidates.next()?, model),
        };
        let disabled = self
            .auth_manager
            .as_ref()
            .is_some_and(|manager| manager.grok_com_config().api_key_auth_disabled());
        let bind = |entry: &config::ModelEntry| {
            // Never offer a chat token to an explicit destination.
            let credentials = config::resolve_credentials_enforced(entry, None, disabled);
            if credentials.auth_type == AuthType::SessionToken {
                return None;
            }
            let sampler = config::sampling_config_for_model(
                entry,
                credentials,
                None,
                client_version.clone(),
                None,
                None,
            );
            let route = sampler.route.as_ref()?;
            if route.provider.provider_id != id
                || !route.provider.matches_endpoint(&sampler.base_url)
                || route.wire_capabilities.embeddings == Embeddings::None
            {
                return None;
            }
            Some(sampler)
        };
        let mut sampler = bind(entry)?;
        // An embedding-only slug may share one transport across many chat rows.
        if selected.is_none() {
            let route = sampler.route.as_ref()?;
            let wire = &route.wire_capabilities;
            for other in candidates {
                let next = bind(other)?;
                let other = next.route.as_ref()?;
                let caps = &other.wire_capabilities;
                // Each row owns a distinct slot and generation, even when
                // both refer to the same currently trusted named helper.
                let same_auth = match (&route.helper_scope, &other.helper_scope) {
                    (Some(a), Some(b)) => {
                        a.name == b.name
                            && [a, b].iter().all(|scope| {
                                xai_grok_config::VerifiedModelCommand::is_current_generation(
                                    &scope.model_key,
                                    scope.generation,
                                )
                            })
                    }
                    (None, None) => sampler.api_key == next.api_key,
                    _ => false,
                };
                if route.provider != other.provider
                    || !same_auth
                    || sampler.base_url != next.base_url
                    || sampler.extra_headers != next.extra_headers
                    || sampler.env_http_headers != next.env_http_headers
                    || sampler.query_params != next.query_params
                    || sampler.mtls_cert_dir != next.mtls_cert_dir
                    || wire.embeddings != caps.embeddings
                    || wire.embedding_path != caps.embedding_path
                    || wire.embedding_supports_dimensions != caps.embedding_supports_dimensions
                {
                    return None;
                }
            }
        }
        sampler.model = wire_model.to_owned();
        Some(sampler)
    }

    async fn authenticate(&self, config: &mut SamplerConfig) -> Option<()> {
        let route = config.route.as_ref()?;
        match route.provider.auth_method {
            AuthMethod::Anonymous | AuthMethod::LeasedCredential => return None,
            AuthMethod::ApiKey => {}
            AuthMethod::SessionToken => {
                if !route.provider.allows_session(&config.base_url) {
                    return None;
                }
                let manager = self.auth_manager.clone()?;
                let scope = AccountScope::from(&manager.current_or_expired()?);
                let bearer = Arc::new(TurnBearer {
                    manager,
                    scope: Some(scope),
                });
                bearer.prepare_for_send().await;
                bearer.current_bearer()?;
                config.bearer_resolver = Some(bearer);
                return Some(());
            }
            AuthMethod::ExecCommand => super::memory_route::refresh_exec(config, None).await?,
        }
        config
            .api_key
            .as_deref()
            .filter(|key| !key.trim().is_empty())
            .map(|_| ())
    }
}

#[async_trait::async_trait]
impl EmbeddingRouteResolver for SessionEmbeddingResolver {
    async fn resolve(&self, settings: &MemoryEmbeddingConfig) -> Option<ApiEmbeddingProvider> {
        let model = settings.enabled_model()?;
        let binding = self.chat.capture_transport_binding().await?;
        let active = &binding.credentials.route.as_ref()?.provider;
        if !active.matches_endpoint(&binding.config.base_url) {
            return None;
        }
        let (mut sampler, export) = match settings.provider.as_str() {
            "api" | "auto" => (active_config(binding, model)?, false),
            id => {
                let sampler =
                    self.explicit_config(id, model, binding.credentials.client_version)?;
                let export = !super::memory_route::same_provider(
                    active,
                    &sampler.route.as_ref()?.provider,
                    &sampler.base_url,
                );
                (sampler, export)
            }
        };
        self.authenticate(&mut sampler).await?;
        let provider = ApiEmbeddingProvider::from_binding(sampler, settings.dimensions)?;
        if export {
            close_memory_export(&self.persistence, &self.session_id)
                .await
                .ok()?;
        }
        Some(provider)
    }
}

#[cfg(test)]
mod tests {
    use super::super::support::{actor_on_row, entry_with_search_flag, manager_with_entries};
    use super::*;
    use xai_grok_memory::embedding::EmbeddingProvider as _;
    use xai_grok_sampling_types::{AuthScheme, WireCapabilities};

    fn row(id: &str, protocol: Embeddings) -> config::ModelEntry {
        let mut entry = entry_with_search_flag(id, false);
        entry.info.provider.provider_id = Some(id.to_owned());
        entry.info.model = format!("{id}-wire");
        entry.info.base_url = format!("https://{id}.example/v1");
        entry.api_key = Some(format!("{id}-fixture"));
        entry.info.wire_capabilities = Some(WireCapabilities {
            embeddings: protocol,
            ..Default::default()
        });
        if protocol == Embeddings::GoogleEmbedContent {
            entry.info.auth_scheme = AuthScheme::XGoogApiKey;
        }
        entry
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn memory_exec_helper_binds_chat_rows_for_embedding_and_effort_slugs() {
        use xai_grok_sampling_types::ReasoningEffort;
        use xai_grok_test_support::EnvGuard;

        let home = tempfile::tempdir().unwrap();
        let _home = EnvGuard::set("GROK_HOME", home.path());
        let _managed = EnvGuard::set("GROK_MANAGED_CONFIG_PATH", home.path().join("managed.toml"));
        let _campaign = EnvGuard::set("GROK_CAMPAIGNS_OVERRIDE", "[]");
        let file = home.path().join("config.toml");
        let source = r#"
            [auth_provider.local]
            command = "printf minted"
            [model.chat1]
            base_url = "https://chat.example/v1"
            auth_provider = "local"
            [model.chat2]
            base_url = "https://chat.example/v1"
            auth_provider = "local"
        "#;
        std::fs::write(&file, source).unwrap();
        let (models, _temp) = manager_with_entries();
        let resolver = SessionEmbeddingResolver {
            chat: ChatStateHandle::noop(),
            models,
            auth_manager: None,
            persistence: tokio::sync::mpsc::unbounded_channel().0,
            session_id: "session".into(),
        };
        for key in ["chat1", "chat2"] {
            let (mut entry, _) = config::resolve_routed_model(key, None, None)
                .unwrap()
                .unwrap();
            assert!(entry.effective_auth_provider().unwrap().scope().is_some());
            entry.info.wire_capabilities = Some(WireCapabilities {
                embeddings: Embeddings::VertexPredict,
                ..Default::default()
            });
            entry.info.variants = vec![config::ModelVariant {
                effort: ReasoningEffort::High,
                model_id: format!("{key}-high"),
            }];
            resolver.models.insert_test_entry(key, entry);
        }
        let slug = "projects/test/locations/global/publishers/google/models/text-embedding-005";
        let mut embedding = resolver.explicit_config("custom", slug, None).unwrap();
        resolver.authenticate(&mut embedding).await.unwrap();
        assert_eq!(embedding.api_key.as_deref(), Some("minted"));
        assert_eq!(embedding.model, slug);
        // Only one slot has a token. A sibling's empty cache is not a different authority.
        assert!(resolver.explicit_config("custom", slug, None).is_some());
        let mut effort = resolver
            .explicit_config("custom", "chat1-high", None)
            .unwrap();
        resolver.authenticate(&mut effort).await.unwrap();
        assert_eq!(effort.model, "chat1-high");
        let mut wrong = effort.clone();
        wrong.base_url = "https://other.example/v1".into();
        assert!(resolver.authenticate(&mut wrong).await.is_none());
        std::fs::write(&file, source.replace("printf minted", "printf changed")).unwrap();
        assert!(resolver.authenticate(&mut effort).await.is_none());
    }

    #[tokio::test]
    async fn memory_embedding_slug_uses_one_effective_transport() {
        let (models, _temp) = manager_with_entries();
        let resolver = SessionEmbeddingResolver {
            chat: ChatStateHandle::noop(),
            models,
            auth_manager: None,
            persistence: tokio::sync::mpsc::unbounded_channel().0,
            session_id: "session".into(),
        };
        for id in ["custom", "named"] {
            let mut first = row(id, Embeddings::OpenAiCompatible);
            if id == "custom" {
                first.info.provider.provider_id = None;
            }
            let resolve = || resolver.explicit_config(id, "encoder", None);
            resolver.models.insert_test_entry("one", first.clone());
            assert_eq!(resolve().unwrap().model, "encoder");
            first.info.model = "another-chat-model".into();
            resolver.models.insert_test_entry("two", first.clone());
            assert_eq!(resolve().unwrap().model, "encoder");
            let mut conflict = first.clone();
            conflict.api_key = None;
            resolver.models.insert_test_entry("two", conflict);
            assert!(resolve().is_none());
            first.info.base_url = "https://elsewhere.example/v1".into();
            resolver.models.insert_test_entry("two", first);
            assert!(resolve().is_none());
        }
    }

    async fn publish(chat: &ChatStateHandle, entry: &config::ModelEntry) {
        let mut binding = chat.capture_transport_binding().await.unwrap();
        binding.config.model.clone_from(&entry.info.model);
        binding
            .config
            .api_backend
            .clone_from(&entry.info.api_backend);
        binding.config.base_url.clone_from(&entry.info.base_url);
        binding.credentials = xai_chat_state::Credentials {
            route: Some(entry.info.bind(&entry.info.base_url, AuthMethod::ApiKey)),
            api_key: entry.api_key.clone(),
            auth_type: AuthType::ApiKey,
            ..Default::default()
        };
        chat.install_transport_binding(binding).await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn memory_embedding_switch_uses_fts_only_on_anthropic_and_pins_inflight_operations() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (models, _temp) = manager_with_entries();
                let actor = actor_on_row("first", models.clone()).await;
                let (persistence, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let resolver = SessionEmbeddingResolver {
                    chat: actor.chat_state_handle.clone(),
                    models,
                    auth_manager: None,
                    persistence,
                    session_id: "session".into(),
                };
                let settings = MemoryEmbeddingConfig {
                    model: Some("encoder".into()),
                    ..Default::default()
                };
                publish(&resolver.chat, &row("first", Embeddings::OpenAiCompatible)).await;
                let first = resolver.resolve(&settings).await.unwrap();
                let scope = first.cache_scope().to_owned();
                let mut anthropic = row("anthropic", Embeddings::None);
                anthropic.info.api_backend = xai_grok_sampling_types::ApiBackend::Messages;
                publish(&resolver.chat, &anthropic).await;
                assert!(resolver.resolve(&settings).await.is_none());
                publish(
                    &resolver.chat,
                    &row("second", Embeddings::GoogleEmbedContent),
                )
                .await;
                let next = resolver.resolve(&settings).await.unwrap();
                assert_ne!(next.cache_scope(), scope);
                assert_eq!(first.cache_scope(), scope);
                let mut binding = resolver.chat.capture_transport_binding().await.unwrap();
                binding.config.base_url = "https://stale.example".into();
                resolver
                    .chat
                    .install_transport_binding(binding)
                    .await
                    .unwrap();
                assert!(resolver.resolve(&settings).await.is_none());
                assert!(rx.try_recv().is_err());
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn memory_embedding_named_route_requires_own_key_and_ack() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (models, _temp) = manager_with_entries();
                let actor = actor_on_row("first", models.clone()).await;
                let (persistence, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let resolver = SessionEmbeddingResolver {
                    chat: actor.chat_state_handle.clone(),
                    models,
                    auth_manager: None,
                    persistence,
                    session_id: "session".into(),
                };
                publish(&resolver.chat, &row("first", Embeddings::None)).await;
                let settings = MemoryEmbeddingConfig {
                    provider: "target".into(),
                    model: Some("encoder".into()),
                    ..Default::default()
                };
                let mut target = row("target", Embeddings::OpenAiCompatible);
                let key = target.api_key.take();
                resolver.models.insert_test_entry("encoder", target.clone());
                assert!(resolver.resolve(&settings).await.is_none());
                assert!(rx.try_recv().is_err());
                target.api_key = key;
                resolver.models.insert_test_entry("encoder", target);
                let config = resolver.explicit_config("target", "encoder", None).unwrap();
                assert_eq!(config.api_key.as_deref(), Some("target-fixture"));
                assert!(resolver.explicit_config("wrong", "encoder", None).is_none());
                for allowed in [false, true] {
                    let resolve = resolver.resolve(&settings);
                    tokio::pin!(resolve);
                    let message = tokio::select! {
                        _ = &mut resolve => panic!("provider returned before acknowledgement"),
                        message = rx.recv() => message.unwrap(),
                    };
                    let PersistenceMsg::CloseMemoryExport {
                        session_id,
                        respond_to,
                    } = message
                    else {
                        panic!("expected memory export acknowledgement request")
                    };
                    assert_eq!(session_id, "session");
                    respond_to
                        .send(if allowed {
                            Ok(())
                        } else {
                            Err(std::io::Error::other("denied"))
                        })
                        .unwrap();
                    let result = resolve.await;
                    assert_eq!(result.is_some(), allowed);
                    if let Some(provider) = result {
                        assert_eq!(provider.model_name(), "target-wire");
                    }
                }
                drop(rx);
                assert!(resolver.resolve(&settings).await.is_none());
            })
            .await;
    }
}
