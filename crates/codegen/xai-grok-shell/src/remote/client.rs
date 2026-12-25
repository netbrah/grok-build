use crate::session::export::{ExportedMessage, ExportedMetadata, ExportedSession};
use indexmap::IndexMap;
use prod_mc_cli_chat_proxy_types::SubagentBundle;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use xai_grok_login::backend::{ActiveAuthBackend, AuthBackend};
use xai_grok_login::{GrokAuth, GrokComConfig};
use xai_grok_sampling_types::{MODEL_NOTICE_META_KEY, ModelNotice};

const GROK_CODE_BACKEND_URL: &str = "https://code.grok.com";

#[cfg(test)]
thread_local! {
    /// Thread-scoped on purpose: a test that sets the guard redirects only the code running on its own thread (its current-thread runtime), so no other test, serial or not, can observe the override.
    static TEST_BACKEND_BASE_URL_OVERRIDE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn test_backend_base_url_override() -> Option<String> {
    let url = TEST_BACKEND_BASE_URL_OVERRIDE.with(|slot| slot.borrow().clone());
    if url.is_none() {
        crate::session::persistence::assert_seam_read_on_guard_thread("the backend base-url seam");
    }
    url
}

#[cfg(test)]
pub(crate) struct TestBackendBaseUrlGuard {
    prev: Option<String>,
    _not_send: std::marker::PhantomData<*const ()>,
}

#[cfg(test)]
impl TestBackendBaseUrlGuard {
    pub(crate) fn set(url: impl Into<String>) -> Self {
        crate::session::persistence::assert_guard_runtime_is_current_thread(
            "the backend base-url seam",
        );
        let prev =
            TEST_BACKEND_BASE_URL_OVERRIDE.with(|slot| slot.borrow_mut().replace(url.into()));
        Self {
            prev,
            _not_send: std::marker::PhantomData,
        }
    }
}

#[cfg(test)]
impl Drop for TestBackendBaseUrlGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        TEST_BACKEND_BASE_URL_OVERRIDE.with(|slot| *slot.borrow_mut() = prev);
    }
}

pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Connect timeout of the default backend client.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const GROK_CODE_WEB_URL: &str = "https://grok.com";

pub fn share_url(permission_id: &str) -> String {
    let web_url =
        std::env::var("GROK_CODE_WEB_URL").unwrap_or_else(|_| GROK_CODE_WEB_URL.to_string());
    format!("{}/build/share/{}", web_url, permission_id)
}

async fn parse_json_response<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, BackendError> {
    let bytes = response.bytes().await?;
    serde_json::from_slice(&bytes).map_err(BackendError::from)
}

async fn add_bundle_fetch_headers(
    builder: reqwest::RequestBuilder,
    auth_manager: Option<&std::sync::Arc<xai_grok_login::AuthManager>>,
    deployment_key: Option<&str>,
    alpha_test_key: Option<&str>,
    url: &str,
) -> reqwest::RequestBuilder {
    // Every caller here targets cli-chat-proxy, an xAI host, so a session from another authority must not resolve
    let resolved_auth = match auth_manager {
        Some(am) if ActiveAuthBackend::default().is_xai_authority() => am.auth().await.ok(),
        _ => None,
    };

    let mut credentials = crate::util::grok_auth_credentials::GrokAuthCredentials::new(
        resolved_auth.as_ref().map(|auth| auth.key.clone()),
    );
    credentials.deployment_key = deployment_key.map(str::to_owned);
    credentials.alpha_test_key = alpha_test_key.map(str::to_owned);

    let mut builder = credentials
        .apply(builder, url)
        .header("x-grok-client-version", xai_grok_version::VERSION);

    if deployment_key.is_none()
        && let Some(auth) = &resolved_auth
    {
        builder = builder.header("x-userid", &auth.user_id);
        if let Some(email) = &auth.email {
            builder = builder.header("x-email", email);
        }
    }

    builder = builder
        .header(
            "x-grok-client-identifier",
            crate::http::process_client_identifier(),
        )
        .header(
            crate::http::CLIENT_MODE_HEADER,
            crate::http::process_client_mode(),
        );

    xai_grok_otel::inject_trace_context_into_request(builder)
}

/// Fetch the bundled subagent cache payload from cli-chat-proxy `GET /v1/subagents/bundle`.
///
/// Uses the shell's standard auth for proxy requests: a configured deployment key takes precedence; otherwise the user-session token is used.
pub async fn fetch_subagent_bundle(
    cli_chat_proxy_base_url: &str,
    auth_manager: Option<&std::sync::Arc<xai_grok_login::AuthManager>>,
    deployment_key: Option<&str>,
    alpha_test_key: Option<&str>,
) -> Result<SubagentBundle, BackendError> {
    let url = format!("{}/subagents/bundle", cli_chat_proxy_base_url);
    let response = add_bundle_fetch_headers(
        crate::http::shared_client()
            .get(&url)
            .timeout(std::time::Duration::from_secs(10)),
        auth_manager,
        deployment_key,
        alpha_test_key,
        &url,
    )
    .await
    .send()
    .await?;

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        return Err(BackendError::RequestFailed { status, body });
    }

    let bundle: SubagentBundle = parse_json_response(response).await?;
    tracing::debug!(
        version = %bundle.version,
        personas = bundle.personas.len(),
        roles = bundle.roles.len(),
        agents = bundle.agents.len(),
        "Fetched subagent bundle from cli-chat-proxy"
    );
    Ok(bundle)
}

/// The result of fetching a bundle: either raw tar.gz bytes from the new archive endpoint, or a parsed JSON bundle from the legacy endpoint.
#[derive(Debug)]
pub enum FetchedBundle {
    Archive(Vec<u8>),
    Legacy(SubagentBundle),
}

/// Fetch a bundle, trying the archive endpoint first and falling back to legacy JSON on any non-success HTTP status.
pub async fn fetch_bundle(
    cli_chat_proxy_base_url: &str,
    auth_manager: Option<&std::sync::Arc<xai_grok_login::AuthManager>>,
    deployment_key: Option<&str>,
    alpha_test_key: Option<&str>,
) -> Result<FetchedBundle, BackendError> {
    fetch_bundle_inner(
        cli_chat_proxy_base_url,
        auth_manager,
        deployment_key,
        alpha_test_key,
    )
    .await
}

async fn fetch_bundle_inner(
    cli_chat_proxy_base_url: &str,
    auth_manager: Option<&std::sync::Arc<xai_grok_login::AuthManager>>,
    deployment_key: Option<&str>,
    alpha_test_key: Option<&str>,
) -> Result<FetchedBundle, BackendError> {
    let archive_url = format!("{}/bundle/archive", cli_chat_proxy_base_url);

    let raw_client = crate::http::shared_client();
    let client: reqwest_middleware::ClientWithMiddleware = if let Some(am) = auth_manager {
        let provider: std::sync::Arc<dyn xai_grok_auth::AuthCredentialProvider> =
            std::sync::Arc::new(
                xai_grok_login::credential_provider::ShellAuthCredentialProvider::with_deployment_id_resolver(
                    am.clone(),
                    deployment_key.map(str::to_owned),
                    alpha_test_key.map(str::to_owned),
                    std::sync::Arc::new(xai_grok_cloud_config::managed_config::resolve_deployment_id),
                ),
            );
        crate::http::with_auth_retry(raw_client, provider)
    } else {
        reqwest_middleware::ClientBuilder::new(raw_client).build()
    };

    let mut request = client
        .get(&archive_url)
        .timeout(std::time::Duration::from_secs(30))
        .header("x-grok-client-version", xai_grok_version::VERSION)
        .header(
            crate::http::CLIENT_MODE_HEADER,
            crate::http::process_client_mode(),
        );

    if deployment_key.is_none()
        && let Some(am) = auth_manager
        && let Some(auth) = am.current()
    {
        request = request.header("x-userid", &auth.user_id);
        if let Some(ref email) = auth.email {
            request = request.header("x-email", email);
        }
    }

    let archive_response = request.send().await.map_err(|e| match e {
        reqwest_middleware::Error::Reqwest(e) => BackendError::Network(e),
        reqwest_middleware::Error::Middleware(e) => BackendError::Auth(e.to_string()),
    })?;

    if archive_response.status().is_success() {
        let bytes = archive_response.bytes().await?;
        return Ok(FetchedBundle::Archive(bytes.to_vec()));
    }

    // Propagate 401 immediately; don't fall through to legacy with stale creds.
    if archive_response.status() == reqwest::StatusCode::UNAUTHORIZED {
        let body = archive_response.text().await.unwrap_or_default();
        return Err(BackendError::RequestFailed { status: 401, body });
    }

    tracing::debug!(
        status = %archive_response.status(),
        "archive endpoint unavailable, falling back to legacy JSON"
    );

    let bundle = fetch_subagent_bundle(
        cli_chat_proxy_base_url,
        auth_manager,
        deployment_key,
        alpha_test_key,
    )
    .await?;
    Ok(FetchedBundle::Legacy(bundle))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShareResponse {
    pub permission_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LoadDataResponse {
    pub messages: Option<Vec<LoadedMessage>>,
    pub session: Option<SessionInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LoadedMessage {
    pub id: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub session_id: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub status: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SaveDataRequest {
    pub messages: Vec<ExportedMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpsertSessionRequest {
    pub session: SessionUpdate,
    pub agent_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("Network error: {0}")]
    Network(#[from] reqwest::Error),

    #[error("Request failed: {status} - {body}")]
    RequestFailed { status: u16, body: String },

    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("Session not found: {session_id}")]
    SessionNotFound { session_id: String },

    #[error("Hydration I/O error at {path}: {source}")]
    Hydration {
        path: std::path::PathBuf,
        source: std::io::Error,
    },

    #[error("Auth error: {0}")]
    Auth(String),

    /// R-pr80-fence: the session has a local tombstone, so the write was dropped before it was sent.
    #[error("Session was deleted: {session_id}")]
    SessionDeleted { session_id: String },
}

pub struct BackendClient {
    reqwest_client: reqwest::Client,
    client: reqwest_middleware::ClientWithMiddleware,
    base_url: String,
    pub(crate) auth_manager: Option<std::sync::Arc<xai_grok_login::AuthManager>>,
}

impl Default for BackendClient {
    fn default() -> Self {
        Self::new()
    }
}

impl BackendClient {
    fn build_default_client() -> reqwest::Client {
        xai_grok_extra_ca::build_reqwest_client(|builder| {
            builder
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(DEFAULT_TIMEOUT)
        })
        .unwrap_or_else(|e| {
            // The CLI runs panic=abort; fall back rather than panic.
            tracing::warn!(error = %e, "failed to build backend HTTP client; falling back to shared client");
            crate::http::shared_client()
        })
    }

    pub fn new() -> Self {
        let reqwest_client = Self::build_default_client();
        Self {
            client: reqwest_middleware::ClientBuilder::new(reqwest_client.clone()).build(),
            reqwest_client,
            base_url: std::env::var("GROK_CODE_BACKEND_URL")
                .unwrap_or_else(|_| GROK_CODE_BACKEND_URL.to_string()),
            auth_manager: None,
        }
    }

    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        let reqwest_client = Self::build_default_client();
        Self {
            client: reqwest_middleware::ClientBuilder::new(reqwest_client.clone()).build(),
            reqwest_client,
            base_url: base_url.into(),
            auth_manager: None,
        }
    }

    /// Attach a live `AuthManager` so every request resolves a fresh token instead of requiring the caller to pass `&GrokAuth`.
    pub(crate) fn with_auth_manager(
        mut self,
        manager: std::sync::Arc<xai_grok_login::AuthManager>,
    ) -> Self {
        let credentials: std::sync::Arc<dyn xai_grok_auth::AuthCredentialProvider> =
            std::sync::Arc::new(
                xai_grok_login::credential_provider::ShellAuthCredentialProvider::new(
                    manager.clone(),
                    None,
                    None,
                ),
            );
        // Writeback fixtures install a thread-scoped mock. Never give a
        // loopback server access to session credentials, even in test builds.
        #[cfg(test)]
        let credentials: std::sync::Arc<dyn xai_grok_auth::AuthCredentialProvider> =
            if TEST_BACKEND_BASE_URL_OVERRIDE
                .with(|slot| slot.borrow().as_ref() == Some(&self.base_url))
                && reqwest::Url::parse(&self.base_url).is_ok_and(|url| {
                    url.scheme() == "http"
                        && url.host_str().is_some_and(|host| {
                            host.parse::<std::net::IpAddr>()
                                .is_ok_and(|ip| ip.is_loopback())
                        })
                })
            {
                std::sync::Arc::new(xai_grok_auth::StaticAuthCredentialProvider::new(
                    Box::new(crate::util::grok_auth_credentials::GrokAuthCredentials::new(None)),
                    None,
                ))
            } else {
                credentials
            };
        self.client = reqwest_middleware::ClientBuilder::new(self.reqwest_client.clone())
            .with(xai_grok_auth::AuthRetryMiddleware::new(
                credentials,
                crate::http::AUTH_RETRY_MAX_RETRIES,
            ))
            // R-pr80-fence D2: inner to the auth retry, so the 401 resend passes through it and is re-checked.
            .with(xai_grok_auth::GuardMiddleware(deleted_session_write_guard))
            .build();
        self.auth_manager = Some(manager);
        self
    }

    async fn resolve_auth(&self) -> Result<GrokAuth, BackendError> {
        let manager = self
            .auth_manager
            .as_ref()
            .ok_or_else(|| BackendError::Auth("No AuthManager configured".into()))?;
        manager
            .auth()
            .await
            .map_err(|e| BackendError::Auth(format!("{e}")))
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The session data (`save_session_data`) is sent inline to the backend.
    /// If the backend responds with 413 (payload too large), the error is logged as a warning and the share continues.
    /// The caller is expected to have already uploaded the data to GCS via a signed URL as a fallback.
    pub async fn share_session(
        &self,
        session: &ExportedSession,
        agent_id: &str,
    ) -> Result<String, BackendError> {
        self.share_session_with_metadata(session, serde_json::to_value(&session.metadata).ok(), agent_id)
            .await
    }

    /// [`Self::share_session`] with the metadata body supplied by the caller (a dormant share passes the body from
    /// `remote::latch_carry`, so the remote latch is not replaced by the local copy).
    pub(crate) async fn share_session_with_metadata(
        &self,
        session: &ExportedSession,
        metadata_body: Option<serde_json::Value>,
        agent_id: &str,
    ) -> Result<String, BackendError> {
        self.upsert_session_value(
            &session.session_id,
            &session.metadata,
            metadata_body.clone(),
            agent_id,
        )
        .await?;

        match self
            .save_session_data_value(&session.session_id, &session.messages, metadata_body)
            .await
        {
            Ok(()) => {}
            Err(BackendError::RequestFailed { status: 413, .. }) => {
                tracing::warn!(
                    session_id = %session.session_id,
                    "Backend returned 413 for save_session_data; \
                     session data should already be in GCS via signed URL"
                );
            }
            Err(e) => return Err(e),
        }

        let share_response = self.create_share_link(&session.session_id).await?;
        Ok(share_url(&share_response.permission_id))
    }

    /// Must include X-XAI-Token-Auth so nginx auth subrequest routes to OAuth.
    /// See: crates/codegen/xai-grok-shell/src/agent/app.rs:run_headless
    // Returns a HeaderMap; reqwest .header() appends, so we must not touch a builder that already has Content-Type from .json()
    async fn auth_header_map(&self) -> Result<reqwest::header::HeaderMap, BackendError> {
        use reqwest::header::{HeaderMap, HeaderValue};

        let auth = self.resolve_auth().await?;
        let mut headers = HeaderMap::new();

        // Helper: propagate parse errors instead of silently falling back to empty.
        let required = |value: &str, name: &str| -> Result<HeaderValue, BackendError> {
            HeaderValue::from_str(value)
                .map_err(|e| BackendError::Auth(format!("invalid {name} header: {e}")))
        };

        headers.insert(
            "X-XAI-Token-Auth",
            required(&GrokComConfig::default().token_header, "X-XAI-Token-Auth")?,
        );
        headers.insert("x-userid", required(&auth.user_id, "x-userid")?);
        if let Some(email) = &auth.email
            && let Ok(v) = HeaderValue::from_str(email)
        {
            headers.insert("x-email", v);
        }
        if let Ok(v) = HeaderValue::from_str(&crate::http::process_client_identifier()) {
            headers.insert("x-grok-client-identifier", v);
        }
        headers.insert(
            crate::http::CLIENT_MODE_HEADER,
            HeaderValue::from_static(crate::http::process_client_mode()),
        );
        headers.insert(
            "x-grok-client-version",
            HeaderValue::from_static(xai_grok_version::VERSION),
        );
        Ok(headers)
    }

    async fn send_with_auth(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, BackendError> {
        self.send_with_auth_inner(builder, None).await
    }

    /// A session write (PUT row, POST data, POST share). R-pr80-fence: the tombstone check runs here, after the last await
    /// before the request goes out, so every writer (sync_task arms, fork, dormant rename/unpin, share) is fenced at send time.
    async fn send_write(
        &self,
        session_id: &str,
        builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, BackendError> {
        self.send_with_auth_inner(builder, Some(session_id)).await
    }

    async fn send_with_auth_inner(
        &self,
        builder: reqwest::RequestBuilder,
        write_session_id: Option<&str>,
    ) -> Result<reqwest::Response, BackendError> {
        let headers = self.auth_header_map().await?;
        let builder = xai_grok_otel::inject_trace_context_into_request(
            // Per-request timeout so the bound holds on any stored client (the shared_client fallback has no client-level timeout)
            builder.timeout(DEFAULT_TIMEOUT).headers(headers),
        );
        let request = builder.build()?;
        if let Some(session_id) = write_session_id {
            #[cfg(test)]
            test_send_gate::pass(session_id).await;
            if crate::session::tombstone::is_deleted(session_id) {
                if crate::session::tombstone::first_dropped_write(session_id) {
                    tracing::warn!(session_id, "dropping a write to a deleted session (R-pr80-fence); further drops for this id are not logged");
                }
                return Err(BackendError::SessionDeleted {
                    session_id: session_id.to_owned(),
                });
            }
        }
        self.client.execute(request).await.map_err(|e| match e {
            reqwest_middleware::Error::Reqwest(e) => BackendError::Network(e),
            reqwest_middleware::Error::Middleware(e) => BackendError::Auth(e.to_string()),
        })
    }

    pub async fn upsert_session(
        &self,
        session_id: &str,
        metadata: &ExportedMetadata,
        agent_id: &str,
    ) -> Result<(), BackendError> {
        self.upsert_session_value(session_id, metadata, serde_json::to_value(metadata).ok(), agent_id)
            .await
    }

    /// Like [`Self::upsert_session`] with the metadata body already serialized (e.g. carrying a raw remote latch);
    /// `metadata` still supplies the row title and cwd.
    pub(crate) async fn upsert_session_value(
        &self,
        session_id: &str,
        metadata: &ExportedMetadata,
        metadata_body: Option<serde_json::Value>,
        agent_id: &str,
    ) -> Result<(), BackendError> {
        let url = format!("{}/sessions/{}", self.base_url, session_id);

        let request = UpsertSessionRequest {
            session: SessionUpdate {
                title: metadata.title.clone(),
                cwd: Some(metadata.cwd.clone()),
                status: Some("active".to_string()),
                metadata: metadata_body,
            },
            agent_id: agent_id.to_string(),
        };

        let response = self
            .send_write(session_id, self.reqwest_client.put(&url).json(&request))
            .await?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(BackendError::RequestFailed { status, body });
        }
        Ok(())
    }

    pub(crate) async fn save_session_data(
        &self,
        session_id: &str,
        messages: &[ExportedMessage],
        metadata: Option<&ExportedMetadata>,
    ) -> Result<(), BackendError> {
        self.save_session_data_value(
            session_id,
            messages,
            metadata.and_then(|m| serde_json::to_value(m).ok()),
        )
        .await
    }

    /// Like [`Self::save_session_data`] with metadata already serialized (e.g. carrying a raw remote latch).
    pub(crate) async fn save_session_data_value(
        &self,
        session_id: &str,
        messages: &[ExportedMessage],
        metadata: Option<serde_json::Value>,
    ) -> Result<(), BackendError> {
        let url = format!("{}/sessions/{}/data", self.base_url, session_id);

        let request = SaveDataRequest {
            messages: messages.to_vec(),
            metadata,
        };

        let response = self
            .send_write(session_id, self.reqwest_client.post(&url).json(&request))
            .await?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(BackendError::RequestFailed { status, body });
        }
        Ok(())
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>, BackendError> {
        let url = format!("{}/sessions", self.base_url);

        let response = self.send_with_auth(self.reqwest_client.get(&url)).await?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(BackendError::RequestFailed { status, body });
        }

        #[derive(Deserialize)]
        struct ListResponse {
            sessions: Vec<SessionInfo>,
        }
        let data: ListResponse = response.json().await?;
        Ok(data.sessions)
    }

    pub(crate) async fn load_session_data(
        &self,
        session_id: &str,
    ) -> Result<LoadDataResponse, BackendError> {
        let url = format!("{}/sessions/{}/data", self.base_url, session_id);

        let response = self.send_with_auth(self.reqwest_client.get(&url)).await?;
        if response.status().as_u16() == 404 {
            return Err(BackendError::SessionNotFound {
                session_id: session_id.to_string(),
            });
        }

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(BackendError::RequestFailed { status, body });
        }

        let data: LoadDataResponse = response.json().await?;
        Ok(data)
    }

    pub(crate) async fn create_share_link(
        &self,
        session_id: &str,
    ) -> Result<ShareResponse, BackendError> {
        let url = format!("{}/sessions/{}/share", self.base_url, session_id);
        let response = self.send_write(session_id, self.reqwest_client.post(&url)).await?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(BackendError::RequestFailed { status, body });
        }

        let share_response: ShareResponse = response.json().await?;
        Ok(share_response)
    }

    /// `DELETE /sessions/{id}/data`: clears the stored messages only.
    /// The backend answers 200 and leaves the session row readable, so a full delete must follow it with [`Self::delete_session_row`].
    pub(crate) async fn delete_session_data(&self, session_id: &str) -> Result<(), BackendError> {
        self.delete_ok(&format!("{}/sessions/{}/data", self.base_url, session_id))
            .await
    }

    /// `DELETE /sessions/{id}`: removes the session row itself.
    pub(crate) async fn delete_session_row(&self, session_id: &str) -> Result<(), BackendError> {
        self.delete_ok(&format!("{}/sessions/{}", self.base_url, session_id))
            .await
    }

    async fn delete_ok(&self, url: &str) -> Result<(), BackendError> {
        let response = self
            .send_with_auth(self.reqwest_client.delete(url))
            .await?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(BackendError::RequestFailed { status, body });
        }

        Ok(())
    }
}

/// Default context window when the remote endpoint doesn't provide one.
pub(crate) const DEFAULT_CONTEXT_WINDOW: u64 = 256_000;

/// CATALOG-LIVEHYDRATE-1 (apex-8jo, R2): one baked-catalog row's cap
/// observations, for the null/absent live-cap backfill at parse time.
/// `None` fields are observations the capture lacked — deliberately NOT the
/// 200k fold of `entry_config_from_default_row`, so a cap-less baked row
/// contributes nothing and the pre-cut last resort stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BakedCapRow {
    pub tool_search: Option<xai_grok_sampling_types::ToolSearchMode>,
    pub supports_search_tool: Option<bool>,
    pub context_window: Option<std::num::NonZeroU64>,
    pub max_completion_tokens: Option<u32>,
}

/// Raw `DefaultModelEntry` fields only (curated values win over the
/// generated proxy-named aliases). No fold may enter the table.
pub(crate) fn baked_cap_row_from_entry(row: &crate::models::DefaultModelEntry) -> BakedCapRow {
    BakedCapRow {
        tool_search: row.tool_search,
        supports_search_tool: row.supports_search_tool,
        context_window: row
            .context_window
            .or_else(|| row.max_input_tokens.and_then(std::num::NonZeroU64::new)),
        max_completion_tokens: row
            .max_completion_tokens
            .or_else(|| row.max_output_tokens.and_then(|v| u32::try_from(v).ok())),
    }
}

/// The full baked-cap table keyed by the same id-or-model rule
/// `build_prefetched_map` uses as its catalog key.
pub(crate) fn baked_cap_rows() -> IndexMap<String, BakedCapRow> {
    crate::models::default_model_rows()
        .iter()
        .map(|row| {
            let key = row.id.clone().unwrap_or_else(|| row.model.clone());
            (key, baked_cap_row_from_entry(row))
        })
        .collect()
}

/// CATALOG-LIVEHYDRATE-1 (apex-8jo): parse the `/model_group/info` batch
/// into the observed-shape second cache section.
///
/// Zero-assumption contract (SDD §2.1): the only read-side assumptions are
/// the observed container (a top-level object with a `"data"` array) and the
/// observed key field (a non-empty string `model_group`). Records are stored
/// VERBATIM as `Value` — every field, unknown or future fields included,
/// nulls preserved as nulls. Anything else degrades to `None` (no section),
/// never an invented value. Unkeyable records are skipped + warned; duplicate
/// names: first occurrence wins (observed population: 0 duplicates).
pub(crate) fn parse_model_group_info(
    value: &serde_json::Value,
) -> Option<IndexMap<String, serde_json::Value>> {
    let data = value.get("data")?.as_array()?;
    let mut rows: IndexMap<String, serde_json::Value> = IndexMap::new();
    for record in data {
        let Some(obj) = record.as_object() else {
            tracing::warn!("model_group/info record is not an object; skipping");
            continue;
        };
        let Some(name) = obj.get("model_group").and_then(|v| v.as_str()) else {
            tracing::warn!("model_group/info record has no usable model_group; skipping");
            continue;
        };
        if name.is_empty() {
            tracing::warn!("model_group/info record has empty model_group; skipping");
            continue;
        }
        if rows.contains_key(name) {
            // IndexMap::insert would replace the stored value; the contract
            // is first-occurrence-wins, so skip the later record instead.
            tracing::warn!(group = %name, "duplicate model_group record; first wins");
            continue;
        }
        rows.insert(name.to_string(), record.clone());
    }
    Some(rows)
}

pub struct FetchModelsResult {
    pub models: Vec<crate::agent::config::ModelEntryConfig>,
    pub etag: Option<String>,
}

/// Parse a single model entry from the /models-v2 response.
/// Used by both initial model fetch and session-resume metadata refresh.
pub(crate) fn parse_remote_model_value(
    value: &serde_json::Value,
    default_base_url: &str,
    baked: &IndexMap<String, BakedCapRow>,
) -> Option<crate::agent::config::ModelEntryConfig> {
    let obj = value.as_object()?;
    let meta = obj.get("_meta").and_then(|v| v.as_object());
    let id = get_string(obj, "id");
    let model = get_string(obj, "model")
        .or_else(|| get_string(obj, "modelId"))
        .or_else(|| id.clone()) // OpenAI standard field
        .or_else(|| meta.and_then(|m| get_string(m, "model")))
        .or_else(|| meta.and_then(|m| get_string(m, "modelId")))?;
    let model_family = get_string(obj, "modelFamily")
        .or_else(|| get_string(obj, "model_family"))
        .or_else(|| meta.and_then(|m| get_string(m, "modelFamily")))
        .or_else(|| meta.and_then(|m| get_string(m, "model_family")))
        .map(xai_grok_sampling_types::ModelFamily::from);
    // MA-3 (spec Q1.2/F-b): the proxy catalog carries no capability field
    // today, so this stays None in practice; the parse seam is in place for
    // a future catalog `multiAgentV2`, mirroring the `modelFamily` read.
    let multi_agent_v2 = obj
        .get("multiAgentV2")
        .or_else(|| obj.get("multi_agent_v2"))
        .and_then(|v| v.as_bool());
    // np-fix-strict-infer: keep "absent" distinct from an explicit `false`.
    // `resolve_model_list` donates the bundled row's flag or infers it from
    // the model family when the row omits it; an explicit value always wins.
    let feed_strict_responses_input = obj
        .get("strictResponsesInput")
        .or_else(|| obj.get("strict_responses_input"))
        .and_then(|v| v.as_bool());
    let strict_responses_input = feed_strict_responses_input.unwrap_or(false);
    let observed_search_tool = obj
        .get("supportsSearchTool")
        .or_else(|| obj.get("supports_search_tool"))
        .and_then(|v| v.as_bool());
    if obj.contains_key("useResponsesLite") || obj.contains_key("use_responses_lite") {
        tracing::warn!("ignoring retired use_responses_lite field in model feed");
    }
    let wire_capabilities = match obj
        .get("wireCapabilities")
        .or_else(|| obj.get("wire_capabilities"))
    {
        Some(value) => Some(
            serde_json::from_value::<xai_grok_sampling_types::WireCapabilities>(value.clone())
                .ok()?,
        ),
        None => None,
    };
    let base_url = get_string(obj, "baseUrl")
        .or_else(|| get_string(obj, "base_url"))
        .unwrap_or_else(|| default_base_url.to_owned());
    let name = get_string(obj, "name").or_else(|| Some(model.clone()));
    // CATALOG-HYDRATE-1 (apex-93d): observe the raw feed window BEFORE the
    // default fold so provenance survives (feed-value vs config-row vs
    // default). The or-chain — keys, order, zero-guard — is byte-identical
    // to the ANTHROPIC-WIRE-2 cut 6 mapping; only the result is now named.
    let feed_max_input_tokens = get_u64(obj, "contextWindow")
        .or_else(|| get_u64(obj, "context_window"))
        .or_else(|| meta.and_then(|m| get_u64(m, "contextWindow")))
        .or_else(|| meta.and_then(|m| get_u64(m, "totalContextTokens")))
        // ANTHROPIC-WIRE-2 (cut 6): the proxy's v1 /models rows report the
        // window as max_input_tokens. 0 means absent (a zero window would
        // drop the row at the NonZeroU64 guard below), absent keeps the
        // DEFAULT_CONTEXT_WINDOW fallback.
        .or_else(|| get_u64(obj, "max_input_tokens").filter(|v| *v > 0));
    // CATALOG-LIVEHYDRATE-1 (apex-8jo, R2): when the LIVE feed's cap
    // observation is null/absent, the resolved cap backfills from the BAKED
    // catalog row's observation for the same model (id-or-model key, the
    // same expression build_prefetched_map uses). A present live value
    // always wins; the baked table carries observations, never folds.
    // Provenance (feed_*) below keeps recording the live feed only.
    let baked_key = id.clone().unwrap_or_else(|| model.clone());
    let baked_row = baked.get(&baked_key);
    let supports_search_tool = observed_search_tool
        .or_else(|| baked_row.and_then(|r| r.supports_search_tool))
        .unwrap_or(false);
    let listed: Vec<std::num::NonZeroU64> = get_u64_array(obj, "contextWindows")
        .or_else(|| get_u64_array(obj, "context_windows"))
        .or_else(|| meta.and_then(|m| get_u64_array(m, "contextWindows")))
        .map(|windows| {
            windows
                .into_iter()
                .filter_map(std::num::NonZeroU64::new)
                .collect()
        })
        .unwrap_or_default();
    // Live feed (including max_input_tokens) wins; a null/absent live window
    // backfills from the baked catalog row before the menu/default fold.
    let scalar = match feed_max_input_tokens
        .or_else(|| baked_row.and_then(|r| r.context_window).map(|nz| nz.get()))
    {
        Some(window) => Some(std::num::NonZeroU64::new(window)?),
        None => None,
    };
    let (context_window, context_windows) =
        crate::agent::config::context_window_choices(scalar, &listed).or_else(|| {
            std::num::NonZeroU64::new(DEFAULT_CONTEXT_WINDOW).map(|w| (w, Vec::new()))
        })?;
    let agent_type = get_string(obj, "systemPromptType")
        .or_else(|| get_string(obj, "system_prompt_type"))
        .or_else(|| get_string(obj, "agent_type"))
        .or_else(|| get_string(obj, "agentType"))
        .or_else(|| meta.and_then(|m| get_string(m, "agentType")))
        .or_else(|| meta.and_then(|m| get_string(m, "agent_type")))
        .unwrap_or_else(crate::agent::config::default_agent_type);
    // Parse an explicit remote-feed `api_backend` (`responses`, `chat_completions`,
    // `messages`, `generate_content`, `interactions`). Unknown values stay `None`
    // so caller fallback / donor backend resolution continues to apply.
    let feed_api_backend = get_string(obj, "apiBackend")
        .or_else(|| get_string(obj, "api_backend"))
        .and_then(|s| {
            let trimmed = s.trim();
            crate::sampling::ApiBackend::from_wire_str(trimmed)
        });
    let api_backend = feed_api_backend.clone().unwrap_or_default();
    let explicit_tool_search = obj
        .get("toolSearch")
        .or_else(|| obj.get("tool_search"))
        .and_then(|value| value.as_str())
        .and_then(|mode| match mode {
            "off" => Some(xai_grok_sampling_types::ToolSearchMode::Off),
            "server" => Some(xai_grok_sampling_types::ToolSearchMode::Server),
            "client" => Some(xai_grok_sampling_types::ToolSearchMode::Client),
            _ => None,
        });
    if let (Some(wire), Some(backend)) = (&wire_capabilities, &feed_api_backend) {
        wire.validate(backend).ok()?;
    }
    let explicit_tool_search = explicit_tool_search.or_else(|| {
        if observed_search_tool.is_some() {
            return None;
        }
        wire_capabilities
            .as_ref()
            .map(|w| w.tool_search)
            .or_else(|| baked_row.and_then(|row| row.tool_search))
    });
    let backend_search = wire_capabilities
        .as_ref()
        .is_some_and(|w| w.hosted_tools.backend_search);
    let tool_search = explicit_tool_search.unwrap_or_else(|| {
        xai_grok_sampling_types::ToolSearchMode::from_legacy_flag(
            supports_search_tool,
            api_backend.clone(),
        )
    });
    let supports_search_tool = if explicit_tool_search.is_some() {
        tool_search.legacy_admission_bit(api_backend.clone())
    } else {
        supports_search_tool
    };
    // CATALOG-HYDRATE-1 (apex-93d): raw feed budget observed BEFORE the u32
    // fold into max_completion_tokens (a >u32::MAX feed value keeps its
    // provenance even when the fold drops it). Chain spellings/order
    // unchanged (ANTHROPIC-WIRE-2 cut 6).
    let feed_max_output_tokens = get_u64(obj, "maxCompletionTokens")
        .or_else(|| get_u64(obj, "max_completion_tokens"))
        // ANTHROPIC-WIRE-2 (cut 6): the proxy's v1 /models rows report
        // the budget as max_output_tokens (absent stays None).
        .or_else(|| get_u64(obj, "max_output_tokens"));
    // R2 backfill: a present live value folds as today (overflow drops to
    // None — "present" is the live observation, not a null); only a
    // null/absent live observation falls through to the baked one.
    let max_completion_tokens = match feed_max_output_tokens {
        Some(v) => u32::try_from(v).ok(),
        None => baked_row.and_then(|r| r.max_completion_tokens),
    };
    // A non-empty explicit menu wins; the public `/v1/models` advertises one under `capabilities` instead.
    let (reasoning_efforts, reasoning_effort_server_default) = obj
        .get("reasoningEfforts")
        .or_else(|| obj.get("reasoning_efforts"))
        .or_else(|| meta.and_then(|m| m.get("reasoningEfforts")))
        .and_then(|v| v.as_array())
        .map(|arr| xai_grok_sampling_types::parse_reasoning_effort_options(arr, "reasoningEfforts"))
        .filter(|options| !options.is_empty())
        .map(|options| (options, false))
        .or_else(|| {
            obj.get("capabilities")
                .and_then(|v| v.as_object())
                .and_then(parse_capabilities_reasoning_efforts)
        })
        .unwrap_or_default();

    Some(crate::agent::config::ModelEntryConfig {
        id,
        model,
        model_family,
        multi_agent_v2,
        strict_responses_input,
        supports_search_tool,
        tool_search,
        wire_capabilities,
        normalize_content_types: false,
        base_url,
        name,
        description: get_string(obj, "description"),
        notice: obj
            .get(MODEL_NOTICE_META_KEY)
            .or_else(|| meta.and_then(|m| m.get(MODEL_NOTICE_META_KEY)))
            .and_then(ModelNotice::from_value),
        feed_max_input_tokens,
        feed_max_output_tokens,
        feed_api_backend,
        feed_strict_responses_input,
        max_completion_tokens,
        temperature: get_f64(obj, "temperature").map(|v| v as f32),
        top_p: get_f64(obj, "topP")
            .or_else(|| get_f64(obj, "top_p"))
            .map(|v| v as f32),
        api_key: get_string(obj, "apiKey").or_else(|| get_string(obj, "api_key")),
        env_key: get_env_keys(obj, "envKey").or_else(|| get_env_keys(obj, "env_key")),
        api_backend,
        context_window,
        context_windows,
        max_request_bytes: get_u64(obj, "maxRequestBytes")
            .or_else(|| get_u64(obj, "max_request_bytes"))
            .and_then(std::num::NonZeroU64::new),
        auto_compact_threshold_percent: get_u64(obj, "autoCompactThresholdPercent")
            .or_else(|| get_u64(obj, "auto_compact_threshold_percent"))
            .and_then(|v| u8::try_from(v).ok()),
        system_prompt_label: get_string(obj, "systemPromptLabel")
            .or_else(|| get_string(obj, "system_prompt_label"))
            .filter(|s| !s.trim().is_empty()),
        extra_headers: get_string_map(obj, "extraHeaders"),
        api_base_url: get_string(obj, "apiBaseUrl").or_else(|| get_string(obj, "api_base_url")),
        use_concise: obj
            .get("useConcise")
            .or_else(|| obj.get("use_concise"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        agent_type,
        inference_idle_timeout_secs: get_u64(obj, "inferenceIdleTimeoutSecs")
            .or_else(|| get_u64(obj, "inference_idle_timeout_secs")),
        max_retries: get_u64(obj, "maxRetries")
            .or_else(|| get_u64(obj, "max_retries"))
            .and_then(|v| u32::try_from(v).ok()),
        rate_limit_retry_threshold: get_u64(obj, "rateLimitRetryThreshold")
            .or_else(|| get_u64(obj, "rate_limit_retry_threshold"))
            .and_then(|v| u32::try_from(v).ok()),
        subagent_rate_limit_max_attempts: get_u64(obj, "subagentRateLimitMaxAttempts")
            .or_else(|| get_u64(obj, "subagent_rate_limit_max_attempts"))
            .and_then(|v| u32::try_from(v).ok()),
        hidden: obj
            .get("hidden")
            .or_else(|| meta.and_then(|m| m.get("hidden")))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        supported_in_api: obj
            .get("supportedInApi")
            .or_else(|| obj.get("supported_in_api"))
            .or_else(|| meta.and_then(|m| m.get("supportedInApi")))
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        auth_scheme: None,
        // This field is from the old format with one reasoning effort. It goes away with reasoning-efforts-deprecation
        reasoning_effort: get_string(obj, "reasoningEffort")
            .or_else(|| get_string(obj, "reasoning_effort"))
            .or_else(|| meta.and_then(|m| get_string(m, "reasoningEffort")))
            .and_then(|s| s.parse().ok()),
        // This field is from the old format with one reasoning effort. It goes away with reasoning-efforts-deprecation
        supports_reasoning_effort: obj
            .get("supportsReasoningEffort")
            .or_else(|| obj.get("supports_reasoning_effort"))
            .or_else(|| meta.and_then(|m| m.get("supportsReasoningEffort")))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        reasoning_efforts,
        reasoning_effort_server_default,
        // Each entry is read on its own so one bad entry costs only its effort, never the whole list.
        variants: obj
            .get("variants")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|value| match serde_json::from_value(value.clone()) {
                        Ok(variant) => Some(variant),
                        Err(e) => {
                            tracing::warn!("Dropping a model variant this build cannot read: {e}");
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default(),
        supports_backend_search: obj
            .get("supportsBackendSearch")
            .or_else(|| obj.get("supports_backend_search"))
            .or_else(|| meta.and_then(|m| m.get("supportsBackendSearch")))
            .and_then(|v| v.as_bool())
            .unwrap_or(backend_search),
        compactions_remaining: obj
            .get("compactionsRemaining")
            .or_else(|| obj.get("compactions_remaining"))
            .or_else(|| meta.and_then(|m| m.get("compactionsRemaining")))
            .and_then(parse_compactions_remaining)
            // Back-compat: honor the legacy bool key as the dynamic variant.
            .or_else(|| {
                obj.get("sendCompactionsRemaining")
                    .or_else(|| obj.get("send_compactions_remaining"))
                    .or_else(|| meta.and_then(|m| m.get("sendCompactionsRemaining")))
                    .and_then(|v| v.as_bool())
                    .map(xai_grok_sampling_types::CompactionsRemaining::Dynamic)
            }),
        compaction_at_tokens: obj
            .get("compactionAtTokens")
            .or_else(|| obj.get("compaction_at_tokens"))
            .or_else(|| meta.and_then(|m| m.get("compactionAtTokens")))
            .and_then(parse_compaction_at_tokens),
        show_model_fingerprint: obj
            .get("showModelFingerprint")
            .or_else(|| obj.get("show_model_fingerprint"))
            .or_else(|| meta.and_then(|m| m.get("showModelFingerprint")))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        stream_tool_calls: obj
            .get("streamToolCalls")
            .or_else(|| obj.get("stream_tool_calls"))
            .and_then(|v| v.as_bool()),
        reasoning_summary: obj
            .get("reasoningSummary")
            .or_else(|| obj.get("reasoning_summary"))
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        laziness_detector: get_object(obj, "lazinessDetector")
            .or_else(|| get_object(obj, "laziness_detector"))
            .or_else(|| meta.and_then(|m| get_object(m, "lazinessDetector")))
            .and_then(|v| {
                match serde_json::from_value::<
                    crate::agent::config::LazinessDetectorPerModelConfig,
                >(v.clone())
                {
                    Ok(cfg) => Some(cfg),
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "Failed to deserialize laziness_detector block from remote model; falling back to default"
                        );
                        None
                    }
                }
            })
            .unwrap_or_default(),
        // Remote catalog rows carry no cache tier; operators set it in
        // config.toml ([model.<id>] / [models] cache_ttl).
        cache_ttl: None,
        // Remote catalog rows carry no thinking-replay tier; operators set
        // it in config.toml ([model.<id>] / [models] thinking_replay).
        thinking_replay: None,
        top_k: None,
        stop_sequences: None,
        disable_parallel_tool_use: None,
        tools_cache_breakpoint: None,
        tool_search_variants: None,
        server_tools: None,
        mcp_servers: None,
        mcp_toolset_server: None,
    })
}

fn get_string(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

/// Effort menu from a `/v1/models` `capabilities` block: `reasoning_effort` is a bare-string list, `default_reasoning_effort` names the marked entry.
/// The second value is true when no entry got marked, so the request omits the effort and the server applies its own.
fn parse_capabilities_reasoning_efforts(
    caps: &serde_json::Map<String, serde_json::Value>,
) -> Option<(Vec<xai_grok_sampling_types::ReasoningEffortOption>, bool)> {
    let arr = caps.get("reasoning_effort")?.as_array()?;
    let mut options = xai_grok_sampling_types::parse_reasoning_effort_options(
        arr,
        "capabilities.reasoning_effort",
    );
    let mut marked = false;
    if let Some(default) = caps
        .get("default_reasoning_effort")
        .filter(|v| !v.is_null())
    {
        let level = default
            .as_str()
            .and_then(|s| s.parse::<xai_grok_sampling_types::ReasoningEffort>().ok());
        for option in &mut options {
            option.default = level == Some(option.value);
            marked |= option.default;
        }
        if !marked {
            tracing::warn!(
                value = %default,
                "capabilities.default_reasoning_effort is not a listed level; leaving the server default"
            );
        }
    }
    Some((options, !marked))
}

/// Parse `env_key` / `envKey` as a single string or a string array.
fn get_env_keys(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<crate::agent::config::EnvKeys> {
    let v = obj.get(key)?;
    if let Some(s) = v.as_str() {
        return Some(crate::agent::config::EnvKeys::single(s));
    }
    if let Some(arr) = v.as_array() {
        let mut names = Vec::with_capacity(arr.len());
        for item in arr {
            // Reject rather than silently narrow, matching serde's strictness.
            let Some(s) = item.as_str() else {
                tracing::warn!(
                    key,
                    "env_key array has a non-string element; ignoring env_key"
                );
                return None;
            };
            if !s.is_empty() {
                names.push(s.to_owned());
            }
        }
        if names.is_empty() {
            return None;
        }
        return Some(crate::agent::config::EnvKeys::new(names));
    }
    None
}

/// Parses `key` as an array of integers; one non-integer element ignores the whole key.
fn get_u64_array(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<Vec<u64>> {
    let values: Option<Vec<u64>> = obj
        .get(key)?
        .as_array()?
        .iter()
        .map(serde_json::Value::as_u64)
        .collect();
    if values.is_none() {
        tracing::warn!(key, "array has a non-integer element; ignoring it");
    }
    values
}

fn parse_compaction_at_tokens(
    v: &serde_json::Value,
) -> Option<xai_grok_sampling_types::CompactionAtTokens> {
    use xai_grok_sampling_types::CompactionAtTokens;
    v.as_bool()
        .map(CompactionAtTokens::Enabled)
        .or_else(|| v.as_u64().map(CompactionAtTokens::Fixed))
}

fn parse_compactions_remaining(
    v: &serde_json::Value,
) -> Option<xai_grok_sampling_types::CompactionsRemaining> {
    use xai_grok_sampling_types::CompactionsRemaining;
    v.as_bool().map(CompactionsRemaining::Dynamic).or_else(|| {
        v.as_u64()
            // u8 is the header's domain; out-of-range counts fall through to disabled.
            .and_then(|n| u8::try_from(n).ok())
            .map(CompactionsRemaining::Fixed)
    })
}

fn get_u64(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<u64> {
    obj.get(key).and_then(|v| v.as_u64())
}

fn get_f64(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<f64> {
    obj.get(key).and_then(|v| v.as_f64())
}

fn get_object<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<&'a serde_json::Value> {
    obj.get(key).filter(|v| v.is_object())
}

fn get_string_map(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> IndexMap<String, String> {
    obj.get(key)
        .and_then(|v| v.as_object())
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;

/// Test-only hold on a session write after it is built and before it is sent, so a test can delete while a send is pending.
#[cfg(test)]
pub(crate) mod test_send_gate {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, LazyLock, Mutex};

    pub(crate) struct Gate {
        arrived: AtomicUsize,
        open: tokio::sync::Semaphore,
    }

    impl Gate {
        pub(crate) fn arrived(&self) -> usize {
            self.arrived.load(Ordering::SeqCst)
        }
    }

    static GATES: LazyLock<Mutex<HashMap<String, Arc<Gate>>>> = LazyLock::new(Default::default);

    pub(crate) fn arm(session_id: &str) -> Arc<Gate> {
        let gate = Arc::new(Gate { arrived: AtomicUsize::new(0), open: tokio::sync::Semaphore::new(0) });
        GATES.lock().unwrap().insert(session_id.to_owned(), gate.clone());
        gate
    }

    pub(crate) fn release(session_id: &str) {
        if let Some(gate) = GATES.lock().unwrap().remove(session_id) {
            gate.open.close();
        }
    }

    pub(super) async fn pass(session_id: &str) {
        let gate = GATES.lock().unwrap().get(session_id).cloned();
        if let Some(gate) = gate {
            gate.arrived.fetch_add(1, Ordering::SeqCst);
            let _ = gate.open.acquire().await;
        }
    }
}

/// R-pr80-fence D2: the session id of a sessions path (/sessions/{id}, /sessions/{id}/data or /sessions/{id}/share).
fn session_id_from_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/sessions/")?;
    let id = rest.split('/').next()?;
    (!id.is_empty()).then_some(id)
}

/// R-pr80-fence D2: refuses a PUT or POST to a tombstoned session id. Installed inside the auth retry, so the resend after a
/// 401 token refresh is checked again right before it reaches the transport.
fn deleted_session_write_guard(req: &reqwest::Request) -> bool {
    let is_write = matches!(*req.method(), reqwest::Method::PUT | reqwest::Method::POST);
    if is_write
        && let Some(id) = session_id_from_path(req.url().path())
        && crate::session::tombstone::is_deleted(id)
    {
        if crate::session::tombstone::first_dropped_write(id) {
            tracing::warn!(session_id = id, "dropping a write to a deleted session at the transport (R-pr80-fence D2)");
        }
        return false;
    }
    true
}
