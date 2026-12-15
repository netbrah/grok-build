//! The HTTP client every rmcp OAuth manager in this crate uses.
//!
//! `AuthorizationManager::new` builds rmcp's own reqwest client, which knows nothing about `GROK_EXTRA_CA_BUNDLE` /
//! `SSL_CERT_FILE`. Behind a TLS-intercepting proxy with a private root, discovery, registration, refresh and token exchange then
//! fail while the MCP transport (which does apply the extra roots) works. Every manager is built here instead, over clients that go
//! through [`with_extra_root_certificates`] and keep reqwest's environment-proxy defaults.
//!
//! rmcp's `AuthorizationManager::with_client` would also take a client and keeps rmcp's 1 MiB response cap, but it uses one client for
//! every operation, so token and refresh requests follow redirects, and it drops rmcp's resolved-address filter. This adapter keeps
//! both: a follow and a no-redirect client, each resolving through [`MetadataAddressResolver`], with every redirect hop and every
//! IP-literal request checked against the same policy.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use rmcp::transport::auth::{
    AuthError, AuthorizationManager, OAuthHttpClient, OAuthHttpClientError, OAuthHttpClientFuture,
    OAuthHttpRedirectPolicy, OAuthHttpRequest,
};
use url::Url;

use crate::oauth_address_policy::MetadataAddressResolver;

const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OAUTH_RESPONSE_BODY_BYTES: usize = 1024 * 1024;
const MAX_OAUTH_REDIRECTS: usize = 10;

#[derive(Debug, thiserror::Error)]
#[error("OAuth HTTP response body exceeds {0} bytes")]
struct ResponseBodyTooLarge(usize);

#[derive(Debug, thiserror::Error)]
#[error("OAuth request to `{0}` rejected: address not allowed for this resource")]
struct AddressNotAllowed(Url);

#[derive(Debug, thiserror::Error)]
#[error("OAuth request exceeded {0} redirects")]
struct TooManyRedirects(usize);

struct ExtraCaOAuthHttpClient {
    follow_redirects: reqwest::Client,
    stop_redirects: reqwest::Client,
    address_policy: Arc<MetadataAddressResolver>,
}

impl ExtraCaOAuthHttpClient {
    /// Both clients resolve names through `resolver`; the follow client checks every redirect hop against it, and `send` checks
    /// IP-literal hosts, which reqwest connects to without resolving.
    fn with_resolver(resolver: Arc<MetadataAddressResolver>) -> Result<Self, reqwest::Error> {
        let build = |redirect: reqwest::redirect::Policy| {
            // reqwest 0.13; the policy chokepoint is typed for 0.12 and cannot wrap this builder.
            #[allow(clippy::disallowed_methods)]
            let client = crate::servers::with_extra_root_certificates(reqwest::Client::builder())
                .timeout(OAUTH_HTTP_TIMEOUT)
                .redirect(redirect)
                .dns_resolver(Arc::clone(&resolver))
                .build();
            client
        };
        let hop_policy = Arc::clone(&resolver);
        let follow = reqwest::redirect::Policy::custom(move |attempt| {
            if !hop_policy.allows_url(attempt.url()) {
                let error = AddressNotAllowed(attempt.url().clone());
                tracing::warn!("{error}");
                attempt.error(error)
            } else if attempt.previous().len() > MAX_OAUTH_REDIRECTS {
                attempt.error(TooManyRedirects(MAX_OAUTH_REDIRECTS))
            } else {
                attempt.follow()
            }
        });
        Ok(Self {
            follow_redirects: build(follow)?,
            stop_redirects: build(reqwest::redirect::Policy::none())?,
            address_policy: resolver,
        })
    }

    async fn send(
        &self,
        request: http::Request<Vec<u8>>,
        follow: bool,
    ) -> Result<http::Response<Vec<u8>>, OAuthHttpClientError> {
        let client = if follow {
            &self.follow_redirects
        } else {
            &self.stop_redirects
        };
        let request =
            reqwest::Request::try_from(request).map_err(|e| Box::new(e) as OAuthHttpClientError)?;
        if !self.address_policy.allows_url(request.url()) {
            let error = AddressNotAllowed(request.url().clone());
            tracing::warn!("{error}");
            return Err(Box::new(error));
        }
        let response = client
            .execute(request)
            .await
            .map_err(surface_policy_error)?;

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
                return Err(Box::new(ResponseBodyTooLarge(
                    MAX_OAUTH_RESPONSE_BODY_BYTES,
                )));
            }
            body.extend_from_slice(&chunk);
        }
        builder
            .body(body)
            .map_err(|e| Box::new(e) as OAuthHttpClientError)
    }
}

/// reqwest hides a policy rejection raised during a redirect behind "error following redirect"; callers (rmcp) print only the top-level message, so lift it.
fn surface_policy_error(error: reqwest::Error) -> OAuthHttpClientError {
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        if let Some(rejected) = cause.downcast_ref::<AddressNotAllowed>() {
            return Box::new(AddressNotAllowed(rejected.0.clone()));
        }
        if let Some(rejected) = cause.downcast_ref::<TooManyRedirects>() {
            return Box::new(TooManyRedirects(rejected.0));
        }
        source = cause.source();
    }
    Box::new(error)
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
            let follow = matches!(redirect_policy, OAuthHttpRedirectPolicy::Follow);
            self.send(request, follow).await
        })
    }
}

/// The only way this crate builds an rmcp `AuthorizationManager`.
pub(crate) async fn new_authorization_manager(
    base_url: &str,
) -> Result<AuthorizationManager, AuthError> {
    let base_url = Url::parse(base_url)
        .map_err(|e| AuthError::InternalError(format!("invalid OAuth base URL: {e}")))?;
    let resolver = Arc::new(MetadataAddressResolver::new(&base_url));
    let client = ExtraCaOAuthHttpClient::with_resolver(resolver)
        .map_err(|e| AuthError::InternalError(format!("building OAuth HTTP client: {e}")))?;
    AuthorizationManager::new_with_oauth_http_client(base_url, Arc::new(client)).await
}

#[cfg(test)]
mod tests;
