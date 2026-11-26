use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{CacheResult, ModelsCacheManager, ModelsCacheScope, evaluate_models_commit};
use crate::Commit;

pub enum ModelsPrefetch<E> {
    Cached(CacheResult<E>),
    Fetched(ModelsCacheWrite<E>),
    Unavailable,
}

impl<E> ModelsPrefetch<E>
where
    E: Serialize + DeserializeOwned + Clone,
{
    fn commit(self) -> Option<CacheResult<E>> {
        match self {
            Self::Cached(catalog) => Some(catalog),
            Self::Fetched(write) => Some(write.commit()),
            Self::Unavailable => None,
        }
    }
}

pub struct ModelsCacheWrite<E> {
    models: IndexMap<String, E>,
    model_groups: IndexMap<String, serde_json::Value>,
    etag: Option<String>,
    scope: ModelsCacheScope,
    fetched_at: DateTime<Utc>,
    cache: ModelsCacheManager<E>,
}

impl<E> ModelsCacheWrite<E> {
    /// The fetched catalog without persisting it.
    pub fn into_catalog(self) -> CacheResult<E> {
        CacheResult {
            models: self.models,
            model_groups: self.model_groups,
            etag: self.etag,
        }
    }
}

impl<E> ModelsCacheWrite<E>
where
    E: Serialize + DeserializeOwned + Clone,
{
    fn commit(self) -> CacheResult<E> {
        self.cache.persist(
            &self.models,
            &self.model_groups,
            self.etag.as_deref(),
            &self.scope,
            self.fetched_at,
        );
        self.into_catalog()
    }
}

pub fn fetch_catalog<E>(
    cache: &ModelsCacheManager<E>,
    scope: &ModelsCacheScope,
    remote_fetch_enabled: bool,
    fetch: impl FnOnce() -> Option<CacheResult<E>>,
) -> ModelsPrefetch<E>
where
    E: Serialize + DeserializeOwned + Clone,
{
    if let Some(cached) = cache.load_fresh(scope) {
        return ModelsPrefetch::Cached(cached);
    }

    if !remote_fetch_enabled {
        tracing::info!("models fetch skipped: remote_fetch disabled");
        return ModelsPrefetch::Unavailable;
    }

    let fetched_at = Utc::now();
    match fetch() {
        Some(CacheResult {
            models,
            model_groups,
            etag,
        }) => ModelsPrefetch::Fetched(ModelsCacheWrite {
            models,
            model_groups,
            etag,
            scope: scope.clone(),
            fetched_at,
            cache: cache.clone(),
        }),
        None => ModelsPrefetch::Unavailable,
    }
}

/// Persist without the policy/identity gate because the caller resolved auth synchronously before any session exists.
/// Catalog loads go through `commit_catalog_fetch`.
pub fn prefetch_catalog_blocking<E>(
    manager: &ModelsCacheManager<E>,
    scope: &ModelsCacheScope,
    remote_fetch_enabled: bool,
    fetch: impl FnOnce() -> Option<CacheResult<E>>,
) -> Option<CacheResult<E>>
where
    E: Serialize + DeserializeOwned + Clone,
{
    fetch_catalog(manager, scope, remote_fetch_enabled, fetch).commit()
}

/// Apply the commit gate. `live` runs only after a real fetch, so a cache hit does not re-read disk auth.
/// Its fetch policy is read after the fetch so a mid-fetch disable abandons the result.
pub fn commit_catalog_fetch<E>(
    expected: &ModelsCacheScope,
    fetched: ModelsPrefetch<E>,
    live: impl FnOnce() -> (ModelsCacheScope, bool),
) -> Option<CacheResult<E>>
where
    E: Serialize + DeserializeOwned + Clone,
{
    match fetched {
        ModelsPrefetch::Cached(models) => Some(models),
        ModelsPrefetch::Fetched(write) => {
            let (live_scope, fetch_enabled) = live();
            apply_models_commit(
                evaluate_models_commit(expected, &live_scope, fetch_enabled),
                write,
            )
        }
        ModelsPrefetch::Unavailable => None,
    }
}

fn apply_models_commit<E>(decision: Commit, write: ModelsCacheWrite<E>) -> Option<CacheResult<E>>
where
    E: Serialize + DeserializeOwned + Clone,
{
    match decision {
        Commit::CacheAndServe => Some(write.commit()),
        Commit::ServeInMemory => {
            tracing::info!("models fetch served in memory; not cached until the session persists");
            Some(write.into_catalog())
        }
        Commit::Retry | Commit::Abandon => {
            tracing::info!("models load discarded fetch: policy or origin changed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_settings::CacheAuthMethod;

    fn scope(origin: &str, identity: &str) -> ModelsCacheScope {
        ModelsCacheScope {
            auth_method: CacheAuthMethod::Session,
            origin: origin.to_string(),
            identity: identity.to_string(),
        }
    }

    fn fetched_write(
        cache: &ModelsCacheManager<String>,
        scope: &ModelsCacheScope,
    ) -> ModelsCacheWrite<String> {
        let mut models = IndexMap::new();
        models.insert("grok".to_string(), "model".to_string());
        match fetch_catalog(cache, scope, true, || {
            Some(CacheResult {
                models,
                model_groups: IndexMap::new(),
                etag: None,
            })
        }) {
            ModelsPrefetch::Fetched(write) => write,
            ModelsPrefetch::Cached(_) | ModelsPrefetch::Unavailable => {
                panic!("expected a fetched catalog")
            }
        }
    }

    #[tokio::test]
    async fn cache_renewal_preserves_observed_model_groups() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ModelsCacheManager::at(
            dir.path().join("models.json"),
            std::time::Duration::from_secs(300),
        );
        let expected = scope("https://origin.example/v1/models", "account-a");
        let models = IndexMap::from([("grok".to_string(), "model".to_string())]);
        cache.persist(
            &models,
            &IndexMap::new(),
            Some("etag"),
            &expected,
            Utc::now(),
        );
        let mut stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&cache.path).unwrap()).unwrap();
        let groups = serde_json::json!({
            "group-a": {"model_group": "group-a", "tpm": null}
        });
        stored["model_groups"] = groups.clone();
        std::fs::write(&cache.path, serde_json::to_vec(&stored).unwrap()).unwrap();

        cache.renew_ttl(&expected).await;

        let renewed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&cache.path).unwrap()).unwrap();
        assert_eq!(renewed["model_groups"], groups);
        assert_eq!(renewed["fetched_at"], stored["fetched_at"]);
        assert_eq!(renewed["etag"], stored["etag"]);
    }

    #[test]
    fn fetched_and_cached_catalogs_preserve_model_groups() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ModelsCacheManager::at(
            dir.path().join("models.json"),
            std::time::Duration::from_secs(300),
        );
        let scope = scope("https://origin.example/v1/models", "account-a");
        let expected = CacheResult {
            models: IndexMap::from([("grok".to_string(), "model".to_string())]),
            model_groups: IndexMap::from([(
                "group-a".to_string(),
                serde_json::json!({"model_group": "group-a", "tpm": null}),
            )]),
            etag: Some("etag".to_string()),
        };
        let fetched = fetch_catalog(&cache, &scope, true, || {
            Some(CacheResult {
                models: expected.models.clone(),
                model_groups: expected.model_groups.clone(),
                etag: expected.etag.clone(),
            })
        });
        let served = commit_catalog_fetch(&scope, fetched, || (scope.clone(), true));
        assert_eq!(served.as_ref(), Some(&expected));

        let cached = fetch_catalog(&cache, &scope, false, || panic!("cache hit must not fetch"));
        let served =
            commit_catalog_fetch(&scope, cached, || panic!("cache hit must not recheck auth"));
        assert_eq!(served.as_ref(), Some(&expected));
    }

    #[test]
    fn empty_model_groups_preserve_legacy_cache_shape() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ModelsCacheManager::at(
            dir.path().join("models.json"),
            std::time::Duration::from_secs(300),
        );
        let scope = scope("https://origin.example/v1/models", "account-a");
        let models = IndexMap::from([("grok".to_string(), "model".to_string())]);
        cache.persist(&models, &IndexMap::new(), None, &scope, Utc::now());
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&cache.path).unwrap()).unwrap();
        assert!(stored.get("model_groups").is_none());
        assert_eq!(
            cache.load_fresh(&scope),
            Some(CacheResult {
                models,
                model_groups: IndexMap::new(),
                etag: None,
            })
        );
    }

    #[tokio::test]
    async fn incompatible_semantics_cannot_load_renew_or_block_a_current_write() {
        for version in [None, Some(0), Some(1), Some(3)] {
            let dir = tempfile::tempdir().unwrap();
            let cache = ModelsCacheManager::at(
                dir.path().join("models.json"),
                std::time::Duration::from_secs(300),
            );
            let scope = scope("https://origin.example/v1/models", "account-a");
            let newer = Utc::now() - chrono::Duration::seconds(1);
            let old = IndexMap::from([("old".to_string(), "old-model".to_string())]);
            cache.persist(&old, &IndexMap::new(), Some("old"), &scope, newer);
            let mut stored: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&cache.path).unwrap()).unwrap();
            match version {
                Some(version) => stored["semantic_version"] = serde_json::json!(version),
                None => {
                    stored.as_object_mut().unwrap().remove("semantic_version");
                }
            }
            std::fs::write(&cache.path, serde_json::to_vec(&stored).unwrap()).unwrap();
            let before = std::fs::read(&cache.path).unwrap();
            assert!(
                cache.load_fresh(&scope).is_none(),
                "incompatible semantic cache must miss"
            );
            cache.renew_ttl(&scope).await;
            assert_eq!(std::fs::read(&cache.path).unwrap(), before);
            let current = IndexMap::from([("current".to_string(), "current-model".to_string())]);
            cache.persist(
                &current,
                &IndexMap::new(),
                Some("current"),
                &scope,
                newer - chrono::Duration::seconds(30),
            );
            assert_eq!(
                cache.load_fresh(&scope),
                Some(CacheResult {
                    models: current,
                    model_groups: IndexMap::new(),
                    etag: Some("current".to_string()),
                })
            );
        }
    }

    #[test]
    fn commit_gate_writes_only_on_cache_and_serve() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ModelsCacheManager::at(
            dir.path().join("models.json"),
            std::time::Duration::from_secs(300),
        );
        let expected = scope("https://origin.example/v1/models", "account-a");
        let cases = [
            (Commit::Retry, false, false),
            (Commit::Abandon, false, false),
            (Commit::ServeInMemory, true, false),
            (Commit::CacheAndServe, true, true),
        ];
        for (decision, serves, writes) in cases {
            let _ = std::fs::remove_file(&cache.path);
            let write = fetched_write(&cache, &expected);
            let served = apply_models_commit(decision, write);
            assert_eq!(served.is_some(), serves);
            assert_eq!(cache.path.exists(), writes);
        }
    }
}
