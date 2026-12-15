//! The HTTP client every rmcp OAuth manager in this crate uses.
//!
//! `AuthorizationManager::new` builds rmcp's own reqwest client, which knows nothing about `GROK_EXTRA_CA_BUNDLE` /
//! `SSL_CERT_FILE`. Behind a TLS-intercepting proxy with a private root, discovery, registration, refresh and token exchange then
//! fail while the MCP transport (which does apply the extra roots) works. Every manager is built here instead, over clients that go
//! through [`with_extra_root_certificates`] and keep reqwest's environment-proxy defaults.
//!
//! rmcp's `AuthorizationManager::with_client` would also take a client, but it applies one client to every operation: token
//! requests would follow redirects and rmcp's no-redirect guarantee for them would be lost. This adapter keeps both modes.
//!
//! Not carried over: rmcp's default client also filters the addresses a discovered host resolves to; that resolver is private to
//! rmcp. The host-string checks on discovered URLs stay in rmcp.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, OAuthHttpClient, OAuthHttpClientError, OAuthHttpClientFuture,
    OAuthHttpRedirectPolicy, OAuthHttpRequest,
};

const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OAUTH_RESPONSE_BODY_BYTES: usize = 1024 * 1024;
const MAX_OAUTH_REDIRECTS: usize = 10;

#[derive(Debug, thiserror::Error)]
#[error("OAuth HTTP response body exceeds {0} bytes")]
struct ResponseBodyTooLarge(usize);

struct ExtraCaOAuthHttpClient {
    follow_redirects: reqwest::Client,
    stop_redirects: reqwest::Client,
}

impl ExtraCaOAuthHttpClient {
    fn new() -> Result<Self, reqwest::Error> {
        let build = |redirect: reqwest::redirect::Policy| {
            // reqwest 0.13; the policy chokepoint is typed for 0.12 and cannot wrap this builder.
            #[allow(clippy::disallowed_methods)]
            let client = crate::servers::with_extra_root_certificates(reqwest::Client::builder())
                .timeout(OAUTH_HTTP_TIMEOUT)
                .redirect(redirect)
                .build();
            client
        };
        Ok(Self {
            follow_redirects: build(reqwest::redirect::Policy::limited(MAX_OAUTH_REDIRECTS))?,
            stop_redirects: build(reqwest::redirect::Policy::none())?,
        })
    }
}

impl OAuthHttpClient for ExtraCaOAuthHttpClient {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(async move {
            let OAuthHttpRequest {
                request,
                redirect_policy,
                ..
            } = request;
            // The policy enum is non-exhaustive: anything but an explicit Follow stops, so an unknown mode fails closed.
            let client = match redirect_policy {
                OAuthHttpRedirectPolicy::Follow => &self.follow_redirects,
                _ => &self.stop_redirects,
            };
            let request = reqwest::Request::try_from(request)
                .map_err(|e| Box::new(e) as OAuthHttpClientError)?;
            let response = client
                .execute(request)
                .await
                .map_err(|e| Box::new(e) as OAuthHttpClientError)?;

            let mut builder = http::Response::builder()
                .status(response.status())
                .version(response.version());
            for (name, value) in response.headers() {
                builder = builder.header(name, value);
            }
            let mut body = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| Box::new(e) as OAuthHttpClientError)?;
                if chunk.len() > MAX_OAUTH_RESPONSE_BODY_BYTES - body.len() {
                    return Err(
                        Box::new(ResponseBodyTooLarge(MAX_OAUTH_RESPONSE_BODY_BYTES))
                            as OAuthHttpClientError,
                    );
                }
                body.extend_from_slice(&chunk);
            }
            builder
                .body(body)
                .map_err(|e| Box::new(e) as OAuthHttpClientError)
        })
    }
}

/// The only way this crate builds an rmcp `AuthorizationManager`.
pub(crate) async fn new_authorization_manager(
    base_url: &str,
) -> Result<AuthorizationManager, AuthError> {
    let client = ExtraCaOAuthHttpClient::new()
        .map_err(|e| AuthError::InternalError(format!("building OAuth HTTP client: {e}")))?;
    AuthorizationManager::new_with_oauth_http_client(base_url, Arc::new(client)).await
}
