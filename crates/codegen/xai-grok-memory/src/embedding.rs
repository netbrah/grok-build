//! Legacy vector search binds one checked transport for the entire operation.
//! Memory v2 stays lexical-only.

use async_trait::async_trait;
use serde_json::{Value, json};
use xai_grok_config_types::MemoryEmbeddingConfig;
use xai_grok_sampler::{AuthScheme, SamplerConfig, SamplingClient};
use xai_grok_sampling_types::Embeddings;
use xai_grok_shell_base::provider::AuthMethod;

const MAX_ATTEMPTS: usize = 3;
const MAX_BATCH_SIZE: usize = 32;

/// The session supplies one immutable snapshot per operation, including any
/// required export acknowledgement. Failure or absence always means FTS only.
#[async_trait]
pub trait EmbeddingRouteResolver: Send + Sync {
    async fn resolve(&self, config: &MemoryEmbeddingConfig) -> Option<ApiEmbeddingProvider>;
}

#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    /// One finite vector of the expected dimension per input, in input order.
    async fn embed_batch(
        &self,
        texts: &[&str],
    ) -> Result<Vec<Vec<f32>>, Box<dyn std::error::Error>>;

    fn model_name(&self) -> &str;

    fn dimensions(&self) -> usize;

    fn cache_scope(&self) -> &str {
        self.model_name()
    }
}

pub struct ApiEmbeddingProvider {
    client: SamplingClient,
    protocol: Embeddings,
    path: String,
    model: String,
    dimensions: usize,
    supports_dimensions: bool,
    cache_scope: String,
}

fn valid_resource(path: &str) -> bool {
    path.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._:@~".contains(&b))
    })
}

impl ApiEmbeddingProvider {
    pub fn from_binding(config: SamplerConfig, dimensions: usize) -> Option<Self> {
        let binding = config.route.as_ref()?;
        let provider = &binding.provider;
        let wire = &binding.wire_capabilities;
        let protocol = wire.embeddings;
        if protocol == Embeddings::None
            || dimensions == 0
            || config.model.trim().is_empty()
            || !provider.matches_endpoint(&config.base_url)
            || provider.auth_scheme != config.auth_scheme
            || provider.auth_method == AuthMethod::Anonymous
            || config.uses_session_token != (provider.auth_method == AuthMethod::SessionToken)
            || (config.uses_session_token && !provider.allows_session(&config.base_url))
            || (config
                .api_key
                .as_deref()
                .is_none_or(|key| key.trim().is_empty())
                && config.bearer_resolver.is_none())
        {
            return None;
        }
        let base = reqwest::Url::parse(&config.base_url).ok()?;
        if !matches!(base.scheme(), "http" | "https")
            || !base.username().is_empty()
            || base.password().is_some()
            || base.fragment().is_some()
        {
            return None;
        }
        let model = config.model.clone();
        let path = match protocol {
            Embeddings::None => return None,
            Embeddings::OpenAiCompatible => {
                let path = wire.embedding_path.as_deref().unwrap_or("embeddings");
                let path = path.strip_prefix('/').unwrap_or(path);
                valid_resource(path).then(|| path.to_owned())?
            }
            Embeddings::GoogleEmbedContent => {
                let name = model.strip_prefix("models/").unwrap_or(&model);
                if config.auth_scheme != AuthScheme::XGoogApiKey
                    || name.contains('/')
                    || !valid_resource(name)
                {
                    return None;
                }
                format!("models/{name}:batchEmbedContents")
            }
            Embeddings::VertexPredict => {
                if config.auth_scheme != AuthScheme::Bearer || !valid_resource(&model) {
                    return None;
                }
                format!("{model}:predict")
            }
        };
        let supports_dimensions = wire.embedding_supports_dimensions == Some(true);
        // Never store URL credentials, query parameters or request text in the index.
        let identity = serde_json::to_vec(&(
            &provider.provider_id,
            base.origin().ascii_serialization(),
            base.path(),
            protocol,
            &path,
            &model,
            dimensions,
        ))
        .ok()?;
        Some(Self {
            cache_scope: blake3::hash(&identity).to_hex().to_string(),
            client: SamplingClient::new(config).ok()?,
            protocol,
            path,
            model,
            dimensions,
            supports_dimensions,
        })
    }

    fn body(&self, batch: &[&str]) -> Value {
        match self.protocol {
            Embeddings::OpenAiCompatible => {
                let mut body = json!({"model": self.model, "input": batch});
                if self.supports_dimensions
                    && let Some(fields) = body.as_object_mut()
                {
                    fields.insert("dimensions".into(), self.dimensions.into());
                }
                body
            }
            Embeddings::GoogleEmbedContent => {
                let resource = self.path.trim_end_matches(":batchEmbedContents");
                let requests: Vec<_> = batch
                    .iter()
                    .map(|text| {
                        let mut request = json!({
                            "model": resource,
                            "content": {"parts": [{"text": text}]}
                        });
                        if self.supports_dimensions
                            && let Some(fields) = request.as_object_mut()
                        {
                            fields.insert("outputDimensionality".into(), self.dimensions.into());
                        }
                        request
                    })
                    .collect();
                json!({"requests": requests})
            }
            Embeddings::VertexPredict => {
                let instances: Vec<_> = batch.iter().map(|text| json!({"content": text})).collect();
                let mut body = json!({"instances": instances});
                if self.supports_dimensions
                    && let Some(fields) = body.as_object_mut()
                {
                    fields.insert(
                        "parameters".into(),
                        json!({"outputDimensionality": self.dimensions}),
                    );
                }
                body
            }
            Embeddings::None => unreachable!("disabled routes cannot construct a provider"),
        }
    }

    fn decode(&self, body: &Value, count: usize) -> Result<Vec<Vec<f32>>, &'static str> {
        let (key, pointer) = match self.protocol {
            Embeddings::OpenAiCompatible => ("data", "/embedding"),
            Embeddings::GoogleEmbedContent => ("embeddings", "/values"),
            Embeddings::VertexPredict => ("predictions", "/embeddings/values"),
            Embeddings::None => return Err("embeddings unavailable"),
        };
        let rows = body
            .get(key)
            .and_then(Value::as_array)
            .filter(|rows| rows.len() == count)
            .ok_or("embedding response count mismatch")?;
        rows.iter()
            .enumerate()
            .map(|(offset, row)| {
                // Google and Vertex specify positional order. OpenAI additionally
                // identifies every result by the zero-based input index.
                if (self.protocol == Embeddings::OpenAiCompatible || row.get("index").is_some())
                    && row.get("index").and_then(Value::as_u64) != Some(offset as u64)
                {
                    return Err("embedding response order mismatch");
                }
                row.pointer(pointer)
                    .and_then(Value::as_array)
                    .filter(|values| values.len() == self.dimensions)
                    .ok_or("embedding dimensions mismatch")?
                    .iter()
                    .map(|n| {
                        n.as_f64()
                            .map(|v| v as f32)
                            .filter(|v| v.is_finite())
                            .ok_or("invalid embedding component")
                    })
                    .collect()
            })
            .collect()
    }

    async fn send(&self, batch: &[&str]) -> Result<Vec<Vec<f32>>, &'static str> {
        let body = self.body(batch);
        for attempt in 0..MAX_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(1 << (attempt - 1))).await;
            }
            let response = match self.client.post_embedding(&self.path, &body).await {
                Ok(response) => response,
                Err(error) if error.is_retryable() => continue,
                Err(_) => return Err("embedding transport failed"),
            };
            let status = response.status();
            if status.is_success() {
                let result: Value = response
                    .json()
                    .await
                    .map_err(|_| "invalid embedding response")?;
                return self.decode(&result, batch.len());
            }
            if status != reqwest::StatusCode::TOO_MANY_REQUESTS && !status.is_server_error() {
                // Never expose a provider error body. It can echo memory text.
                return Err("embedding request rejected");
            }
        }
        Err("embedding service unavailable")
    }
}

#[async_trait]
impl EmbeddingProvider for ApiEmbeddingProvider {
    #[tracing::instrument(name = "memory.embed_batch", skip_all, fields(batch_size = texts.len()))]
    async fn embed_batch(
        &self,
        texts: &[&str],
    ) -> Result<Vec<Vec<f32>>, Box<dyn std::error::Error>> {
        let mut embeddings = Vec::with_capacity(texts.len());
        for batch in texts.chunks(MAX_BATCH_SIZE) {
            embeddings.extend(self.send(batch).await?);
        }
        Ok(embeddings)
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    fn dimensions(&self) -> usize {
        self.dimensions
    }

    fn cache_scope(&self) -> &str {
        &self.cache_scope
    }
}

/// A mock provider for tests: each vector is derived from the blake3 hash of the text, so results are deterministic.
#[cfg(any(test, feature = "test-support"))]
pub struct MockEmbeddingProvider {
    pub dimensions: usize,
}

#[cfg(any(test, feature = "test-support"))]
#[async_trait]
impl EmbeddingProvider for MockEmbeddingProvider {
    async fn embed_batch(
        &self,
        texts: &[&str],
    ) -> Result<Vec<Vec<f32>>, Box<dyn std::error::Error>> {
        Ok(texts
            .iter()
            .map(|text| {
                let hash = blake3::hash(text.as_bytes());
                let bytes = hash.as_bytes();
                bytes
                    .iter()
                    .cycle()
                    .take(self.dimensions)
                    .map(|&b| b as f32 / 255.0)
                    .collect()
            })
            .collect())
    }

    fn model_name(&self) -> &str {
        "mock-embedding"
    }

    fn dimensions(&self) -> usize {
        self.dimensions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_mock_embedding_deterministic() {
        let provider = MockEmbeddingProvider { dimensions: 4 };
        let r1 = provider.embed_batch(&["hello"]).await.unwrap();
        let r2 = provider.embed_batch(&["hello"]).await.unwrap();
        assert_eq!(r1, r2);
    }

    #[tokio::test]
    async fn test_mock_embedding_different_texts() {
        let provider = MockEmbeddingProvider { dimensions: 4 };
        let results = provider.embed_batch(&["hello", "world"]).await.unwrap();
        let [a, b] = results.as_slice() else {
            panic!("expected two embeddings: {results:?}");
        };
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn test_mock_embedding_empty_input() {
        let provider = MockEmbeddingProvider { dimensions: 4 };
        let results = provider.embed_batch(&[]).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn test_mock_embedding_correct_dimensions() {
        let provider = MockEmbeddingProvider { dimensions: 128 };
        let results = provider.embed_batch(&["test"]).await.unwrap();
        assert_eq!(results.first().map(Vec::len), Some(128));
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
    };
    use std::sync::Arc;
    use xai_grok_sampling_types::WireCapabilities;
    use xai_grok_shell_base::provider::{ModelBinding, ProviderConfig, ProviderSelection};

    fn sampler(base: &str, protocol: Embeddings, scheme: AuthScheme) -> SamplerConfig {
        let provider = ProviderConfig::resolve(
            &ProviderSelection::default(),
            base,
            None,
            AuthMethod::ApiKey,
            scheme,
        );
        let route = ModelBinding {
            provider,
            helper_scope: None,
            wire_capabilities: WireCapabilities {
                embeddings: protocol,
                ..Default::default()
            },
            model_family: None,
            compression: None,
            strict_responses_input: false,
            normalize_content_types: false,
        };
        let mut config = SamplerConfig {
            route: Some(Arc::new(route)),
            model: "encoder".to_owned(),
            base_url: base.to_owned(),
            api_key: Some("destination".into()),
            auth_scheme: scheme,
            client_version: Some("test".into()),
            ..Default::default()
        };
        for name in [
            "X-GrOk-Session-Id",
            "X-XaI-Private",
            "X-XAI-Token-Auth",
            "X-Tenant",
        ] {
            config
                .extra_headers
                .insert(name.into(), "configured".into());
        }
        config
    }

    #[tokio::test]
    async fn memory_embedding_wires_auth_shape_and_transient_retry() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, Json(body): Json<Value>| {
            let tx = tx.clone();
            let seen = seen.clone();
            async move {
                let path = uri.path().to_owned();
                tx.send((path.clone(), headers, body)).unwrap();
                if !seen.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
                }
                let result = match path.as_str() {
                    "/v1/models/encoder:batchEmbedContents" =>
                        json!({"embeddings":[{"values":[1,2]},{"values":[3,4]}]}),
                    "/v1/projects/p/locations/l/publishers/google/models/encoder:predict" =>
                        json!({"predictions":[{"embeddings":{"values":[1,2]}},{"embeddings":{"values":[3,4]}}]}),
                    _ => json!({"data":[{"index":0,"embedding":[1,2]},{"index":1,"embedding":[3,4]}]}),
                };
                (StatusCode::OK, Json(result))
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (protocol, scheme, key, path, expected) in [
            (
                Embeddings::OpenAiCompatible,
                AuthScheme::Bearer,
                "authorization",
                "/v1/embeddings",
                json!({"input":["one","two"],"model":"encoder"}),
            ),
            (
                Embeddings::OpenAiCompatible,
                AuthScheme::XApiKey,
                "x-api-key",
                "/v1/custom/vectors",
                json!({"input":["one","two"],"model":"encoder","dimensions":2}),
            ),
            (
                Embeddings::GoogleEmbedContent,
                AuthScheme::XGoogApiKey,
                "x-goog-api-key",
                "/v1/models/encoder:batchEmbedContents",
                json!({"requests":[
                   {"model":"models/encoder","content":{"parts":[{"text":"one"}]}},
                   {"model":"models/encoder","content":{"parts":[{"text":"two"}]}}
                ]}),
            ),
            (
                Embeddings::VertexPredict,
                AuthScheme::Bearer,
                "authorization",
                "/v1/projects/p/locations/l/publishers/google/models/encoder:predict",
                json!({"instances":[{"content":"one"},{"content":"two"}]}),
            ),
        ] {
            let mut config = sampler(&base, protocol, scheme);
            if protocol == Embeddings::VertexPredict {
                config.model = "projects/p/locations/l/publishers/google/models/encoder".into();
            }
            if scheme == AuthScheme::XApiKey {
                let wire = &mut Arc::make_mut(config.route.as_mut().unwrap()).wire_capabilities;
                wire.embedding_path = Some("/custom/vectors".into());
                wire.embedding_supports_dimensions = Some(true);
            }
            let provider = ApiEmbeddingProvider::from_binding(config, 2).unwrap();
            let vectors = provider.embed_batch(&["one", "two"]).await.unwrap();
            assert_eq!(vectors, vec![vec![1.0, 2.0], vec![3.0, 4.0]]);
            let attempts = if path == "/v1/embeddings" { 2 } else { 1 };
            for _ in 0..attempts {
                let (received, headers, body) = rx.try_recv().unwrap();
                assert_eq!(received, path);
                assert_eq!(body, expected);
                for name in ["authorization", "x-api-key", "x-goog-api-key"] {
                    if name == key {
                        let wanted = if scheme == AuthScheme::Bearer {
                            "Bearer destination"
                        } else {
                            "destination"
                        };
                        assert_eq!(headers.get(name).unwrap(), wanted);
                    } else {
                        assert!(!headers.contains_key(name));
                    }
                }
                assert_eq!(headers.get("x-tenant").unwrap(), "configured");
                for header in headers.keys() {
                    assert!(!header.as_str().starts_with("x-grok-"));
                    assert!(!header.as_str().starts_with("x-xai-"));
                }
            }
            assert!(rx.try_recv().is_err());
        }
        server.abort();
    }

    #[tokio::test]
    async fn memory_embedding_redirect_and_auth_failure_do_not_resend() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().fallback(move |uri: Uri| {
            let tx = tx.clone();
            async move {
                tx.send(uri.path().to_owned()).unwrap();
                let status = if uri.path().ends_with("/redirect") {
                    StatusCode::TEMPORARY_REDIRECT
                } else {
                    StatusCode::UNAUTHORIZED
                };
                (
                    status,
                    [("location", "/unexpected")],
                    "echo of private text",
                )
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for path in ["redirect", "unauthorized"] {
            let mut config = sampler(&base, Embeddings::OpenAiCompatible, AuthScheme::Bearer);
            Arc::make_mut(config.route.as_mut().unwrap())
                .wire_capabilities
                .embedding_path = Some(path.into());
            let provider = ApiEmbeddingProvider::from_binding(config, 2).unwrap();
            let error = provider.embed_batch(&["private text"]).await.unwrap_err();
            assert!(!error.to_string().contains("private text"));
            assert_eq!(rx.try_recv().unwrap(), format!("/v1/{path}"));
            assert!(rx.try_recv().is_err());
        }
        server.abort();
    }

    #[test]
    fn memory_embedding_rejects_invalid_vectors_and_order() {
        let config = sampler(
            "https://example.org",
            Embeddings::OpenAiCompatible,
            AuthScheme::Bearer,
        );
        let provider = ApiEmbeddingProvider::from_binding(config, 2).unwrap();
        for body in [
            json!({"data":[]}),
            json!({"data":[{"index":0,"embedding":[1,2]},{"index":0,"embedding":[1,2]}]}),
            json!({"data":[{"embedding":[1,2]}]}),
            json!({"data":[{"index":1,"embedding":[1,2]}]}),
            json!({"data":[{"index":0,"embedding":[1]}]}),
            json!({"data":[{"index":0,"embedding":[1,"2"]}]}),
            json!({"data":[{"index":0,"embedding":[1,1e100]}]}),
        ] {
            assert!(provider.decode(&body, 1).is_err());
        }
    }

    #[test]
    fn memory_embedding_disabled_or_unbound_credentials_never_construct_clients() {
        let base = "https://example.org";
        for (protocol, scheme) in [
            (Embeddings::None, AuthScheme::Bearer),
            (Embeddings::GoogleEmbedContent, AuthScheme::Bearer),
            (Embeddings::VertexPredict, AuthScheme::XGoogApiKey),
        ] {
            assert!(
                ApiEmbeddingProvider::from_binding(sampler(base, protocol, scheme), 2).is_none()
            );
        }
        let config = sampler(base, Embeddings::OpenAiCompatible, AuthScheme::Bearer);
        for invalid in [
            SamplerConfig {
                route: None,
                ..config.clone()
            },
            SamplerConfig {
                base_url: "https://elsewhere.example".into(),
                ..config.clone()
            },
            SamplerConfig {
                api_key: None,
                ..config.clone()
            },
            SamplerConfig {
                uses_session_token: true,
                ..config.clone()
            },
        ] {
            assert!(ApiEmbeddingProvider::from_binding(invalid, 2).is_none());
        }
        for path in [
            "//another.example",
            "../escape",
            "https://other.example",
            "/embeddings?key=local",
            "%2e%2e/sibling",
        ] {
            let mut invalid = config.clone();
            Arc::make_mut(invalid.route.as_mut().unwrap())
                .wire_capabilities
                .embedding_path = Some(path.into());
            assert!(ApiEmbeddingProvider::from_binding(invalid, 2).is_none());
        }
    }

    #[test]
    fn memory_embedding_cache_does_not_cross_models_or_adopt_unknown_vectors() {
        crate::init_sqlite_vec();
        let temp = tempfile::tempdir().unwrap();
        let storage = crate::MemoryStorage::with_paths(
            temp.path().join("global"),
            temp.path().join("workspace"),
        );
        let db = temp.path().join("index.sqlite");
        let index = crate::MemoryIndex::open_or_create(&db, storage.clone(), Default::default(), 2)
            .unwrap();
        let mut config = sampler(
            "https://example.org",
            Embeddings::OpenAiCompatible,
            AuthScheme::Bearer,
        );
        let first = ApiEmbeddingProvider::from_binding(config.clone(), 2).unwrap();
        config.model = "another-encoder".to_owned();
        let second = ApiEmbeddingProvider::from_binding(config, 2).unwrap();
        assert!(index.accepts_embeddings(&first));
        assert!(index.accepts_embeddings(&second));
        assert!(index.bind_embeddings(&first));
        index.upsert_embedding("first", &[1.0, 2.0]).unwrap();
        assert!(!index.accepts_embeddings(&second));
        assert!(!index.bind_embeddings(&second));
        drop(index);
        let reopened = crate::MemoryIndex::open_or_create_preserving_dimensions(
            &db,
            storage.clone(),
            Default::default(),
            4,
        )
        .unwrap();
        assert_eq!(reopened.embedding_dimensions(), 2);
        assert!(reopened.accepts_embeddings(&first));
        assert!(!reopened.accepts_embeddings(&second));
        let legacy = crate::MemoryIndex::open_or_create(
            &temp.path().join("old.sqlite"),
            storage,
            Default::default(),
            2,
        )
        .unwrap();
        legacy.upsert_embedding("unknown", &[0.0, 1.0]).unwrap();
        assert!(!legacy.accepts_embeddings(&first));
        assert!(!legacy.bind_embeddings(&first));
    }
}
