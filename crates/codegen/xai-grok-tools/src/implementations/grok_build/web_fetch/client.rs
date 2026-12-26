//! `WebFetchClient` - shared HTTP client with cache, HTML-to-markdown
//! conversion, URL validation, and SSRF protection.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use std::time::Duration;
use url::Url;

use super::WebFetchRemoteRoute;
use super::cache::FetchCache;
use super::config::{MAX_REDIRECTS, MAX_URL_LENGTH, USER_AGENT_STRING, WebFetchParams};
use super::domain::DomainMatcher;
use super::error::WebFetchError;
use super::http::HttpClient;
use super::overflow::{OverflowHandler, RecoveryTools, inline_budget};
use super::ssrf;
use crate::attribution::{SharedAttributionCallback, ToolConsumer};
use crate::implementations::grok_build::storage::SessionFileWriter;
use crate::implementations::web_search::client::{
    apply_utility_auth_header, insert_utility_auth_header,
};
use crate::implementations::web_search::gemini::{
    self, GeminiToolKind, GeminiUtilityRequest, UrlContextParseOutcome,
    parse_generate_content_url_context, parse_interactions_url_context,
};
use crate::implementations::web_search::UtilityApiBackend;
use crate::types::SharedApiKeyProvider;
use crate::types::output::{WebFetchContent, WebFetchOutput, WebFetchSourceArtifact};
use scraper::{Html, Selector};

const DEFAULT_DOWNLOAD_DIR: &str = "downloads";

/// URL destination class after pre-call SSRF classification (Kernel #9, `GeminiUtilityRouting.tla`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchUrlClass {
    /// Globally routable public host.
    Public,
    /// Explicit loopback host (`localhost`, `127.0.0.0/8`, `::1`).
    Localhost,
    /// Private / link-local / metadata / non-public IP (`ssrf::check_ssrf` failure).
    PrivateSsrf,
}

/// Pure routing decision output for Kernel #9a (`U7`–`U10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebFetchRoute {
    /// Blocked by `allowed_domains` before any network I/O (`U7`).
    DenyDomain,
    /// Blocked by SSRF policy before any Google or local network I/O (`U8`, `U9`).
    BlockSsrf,
    /// Route through Google `url_context` (`/v1beta/interactions` or explicit `:generateContent`).
    GoogleUrlContext,
    /// Fetch directly via local `reqwest` + `htmd` (`remote_route == None`, `localhost`, or `proxy_endpoint`).
    LocalReqwest,
}

/// Outcome of a remote Google `url_context` fetch attempt (Kernel #9b input).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteFetchOutcome {
    /// Grounded, retrievable text content returned.
    Ok,
    /// Paywall, binary, PDF, image, unsafe, ungrounded, or non-401 upstream failure.
    PaywallOrBinaryOrUnsupported,
    /// HTTP 401 Unauthorized from the Google endpoint.
    Unauthorized401,
    /// Network / timeout / transport error talking to the Google endpoint.
    TransportOrServerError,
}

/// Pure post-remote fallback decision for Kernel #9b (`U11`, `U12`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebFetchFallback {
    /// Return the remote `url_context` content (after `process_text_content` + cache).
    ReturnRemoteContent,
    /// Fall back cleanly to local `reqwest` + `htmd` (`U11`).
    FallbackToLocal,
    /// Surface 401 Unauthorized and emit `ToolConsumer::WebFetch` attribution (`U12`; no local fallback).
    FailUnauthorized401 { attribute_web_fetch: bool },
}

/// Pure Kernel #9a (`U7`, `U8`, `U9`, `U10` in `GeminiUtilityRouting.tla`):
/// Decide whether a `web_fetch` request is denied by domain allowlist, blocked by SSRF,
/// routed through Google `url_context`, or fetched via local `reqwest`+`htmd`.
pub fn decide_web_fetch_route(
    domain_allowed: bool,
    url_class: FetchUrlClass,
    allow_local: bool,
    has_proxy: bool,
    has_remote: bool,
) -> WebFetchRoute {
    if !domain_allowed {
        return WebFetchRoute::DenyDomain;
    }
    match url_class {
        FetchUrlClass::PrivateSsrf => WebFetchRoute::BlockSsrf,
        FetchUrlClass::Localhost => {
            if allow_local {
                WebFetchRoute::LocalReqwest
            } else {
                WebFetchRoute::BlockSsrf
            }
        }
        FetchUrlClass::Public => {
            if has_remote && !has_proxy {
                WebFetchRoute::GoogleUrlContext
            } else {
                WebFetchRoute::LocalReqwest
            }
        }
    }
}

/// Pure Kernel #9b (`U11`, `U12` in `GeminiUtilityRouting.tla`):
/// Decide the post-remote action after a Google `url_context` attempt.
pub fn decide_web_fetch_fallback(outcome: RemoteFetchOutcome) -> WebFetchFallback {
    match outcome {
        RemoteFetchOutcome::Ok => WebFetchFallback::ReturnRemoteContent,
        RemoteFetchOutcome::PaywallOrBinaryOrUnsupported
        | RemoteFetchOutcome::TransportOrServerError => WebFetchFallback::FallbackToLocal,
        RemoteFetchOutcome::Unauthorized401 => WebFetchFallback::FailUnauthorized401 {
            attribute_web_fetch: true,
        },
    }
}

enum RemoteUrlContextAttempt {
    Content(String),
    Fallback(RemoteFetchOutcome),
    Unauthorized {
        body: String,
        sent_key: Option<String>,
    },
}

/// Shared HTTP client and cache for web fetching.
#[derive(Clone)]
pub struct WebFetchClient {
    http: HttpClient,
    cache: Arc<parking_lot::RwLock<FetchCache>>,
    converter: Arc<htmd::HtmlToMarkdown>,
    params: WebFetchParams,
    remote_route: Option<WebFetchRemoteRoute>,
    remote_http: Option<reqwest::Client>,
    api_key_provider: Option<SharedApiKeyProvider>,
    attribution_callback: Option<SharedAttributionCallback>,
    download_writer: SessionFileWriter,
    image_writer: SessionFileWriter,
    video_writer: SessionFileWriter,
    overflow: OverflowHandler,
}

struct ProcessedText {
    content: String,
    content_type: String,
    bytes: usize,
    was_truncated: bool,
    artifact_path: Option<PathBuf>,
    inline_fallback: Option<String>,
}

impl WebFetchClient {
    pub fn new(params: &WebFetchParams) -> Result<Self, WebFetchError> {
        Self::new_with_remote(params, None, None, None)
    }

    pub fn new_with_remote(
        params: &WebFetchParams,
        remote_route: Option<WebFetchRemoteRoute>,
        api_key_provider: Option<SharedApiKeyProvider>,
        attribution_callback: Option<SharedAttributionCallback>,
    ) -> Result<Self, WebFetchError> {
        let converter = Arc::new(
            htmd::HtmlToMarkdown::builder()
                .skip_tags(vec![
                    "script", "style", "noscript", "svg", "iframe", "object", "embed",
                ])
                .build(),
        );

        let remote_http = match &remote_route {
            Some(route) => {
                let provider = xai_grok_shell_base::provider::ProviderConfig::utility(
                    &route.base_url,
                    route.use_session_provider,
                );
                if route.use_session_provider
                    && (!provider.allows_session(&route.base_url)
                        || route.auth_scheme
                            != crate::implementations::web_search::UtilityAuthScheme::Bearer)
                {
                    return Err(WebFetchError::ProxyConfigError(
                        "untrusted web fetch session destination".into(),
                    ));
                }
                let mut headers = HeaderMap::new();
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                insert_utility_auth_header(&mut headers, route.auth_scheme, &route.api_key)
                    .map_err(|e| {
                        WebFetchError::ProxyConfigError(format!("invalid remote API key header: {e}"))
                    })?;
                for (key, value) in route
                    .extra_headers
                    .iter()
                    .filter(|(key, _)| provider.permits_header(key, &route.base_url))
                {
                    let header_name = HeaderName::from_bytes(key.as_bytes()).map_err(|e| {
                        WebFetchError::ProxyConfigError(format!(
                            "invalid remote header name '{key}': {e}"
                        ))
                    })?;
                    let header_value = HeaderValue::from_str(value).map_err(|e| {
                        WebFetchError::ProxyConfigError(format!(
                            "invalid remote header value for '{key}': {e}"
                        ))
                    })?;
                    headers.insert(header_name, header_value);
                }
                let client = xai_grok_extra_ca::build_reqwest_client(|builder| {
                    builder
                        .redirect(reqwest::redirect::Policy::none())
                        .default_headers(headers.clone())
                        .connect_timeout(Duration::from_secs(gemini::CONNECT_TIMEOUT_SECS))
                })
                .map_err(WebFetchError::ClientBuildError)?;
                Some(client)
            }
            None => None,
        };

        Ok(Self {
            // Reqwest client can fail to build.
            http: HttpClient::new(params)?,
            cache: Arc::new(parking_lot::RwLock::new(FetchCache::new(
                params.cache_ttl_secs(),
                params.max_cache_entries(),
            ))),
            converter,
            params: params.clone(),
            remote_route,
            remote_http,
            api_key_provider,
            attribution_callback,
            download_writer: SessionFileWriter::new(DEFAULT_DOWNLOAD_DIR, "pdf"),
            image_writer: SessionFileWriter::new("images", "jpg"),
            video_writer: SessionFileWriter::new("videos", "mp4"),
            overflow: OverflowHandler::new(),
        })
    }

    async fn current_remote_key(&self, route: &WebFetchRemoteRoute) -> Option<String> {
        if route.auth_scheme != crate::implementations::web_search::UtilityAuthScheme::Bearer
            || !route.use_session_provider
        {
            return None;
        }
        crate::types::api_key_provider::resolve_bearer(self.api_key_provider.as_ref()).await
    }

    fn record_401_attribution(&self, sent_key: Option<&str>) {
        crate::attribution::emit_401(
            self.attribution_callback.as_ref(),
            ToolConsumer::WebFetch,
            sent_key,
        );
    }

    async fn fetch_via_google_url_context(
        &self,
        url: &Url,
        route: &WebFetchRemoteRoute,
    ) -> RemoteUrlContextAttempt {
        let Some(ref client) = self.remote_http else {
            return RemoteUrlContextAttempt::Fallback(RemoteFetchOutcome::TransportOrServerError);
        };
        let prompt = format!(
            "Fetch and return the full content of the following URL as clean markdown without omitting details:\n{url}"
        );
        let request =
            GeminiUtilityRequest::new(route.model.as_str(), prompt, GeminiToolKind::UrlContext);
        let (endpoint, body, use_generate_content) = match route.api_backend {
            UtilityApiBackend::GenerateContent => (
                format!("{}{}", gemini::url_root(&route.base_url), request.path()),
                request.body(),
                true,
            ),
            _ => (
                gemini::interactions_url(&route.base_url),
                request.interactions_body(),
                false,
            ),
        };
        let sent_key = self.current_remote_key(route).await;
        let mut req = client
            .post(&endpoint)
            .json(&body)
            .timeout(self.params.timeout_secs());
        if let Some(ref key) = sent_key {
            req = apply_utility_auth_header(req, route.auth_scheme, key);
        }
        let response = match req.send().await {
            Ok(resp) => resp,
            Err(err) => {
                tracing::debug!(error = %err, "web_fetch url_context transport error; falling back to local");
                return RemoteUrlContextAttempt::Fallback(
                    RemoteFetchOutcome::TransportOrServerError,
                );
            }
        };
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Failed to read error body".to_string());
            let effective_key = sent_key.or_else(|| Some(route.api_key.clone()));
            return RemoteUrlContextAttempt::Unauthorized {
                body,
                sent_key: effective_key,
            };
        }
        if !status.is_success() {
            tracing::debug!(%status, "web_fetch url_context non-2xx; falling back to local");
            return RemoteUrlContextAttempt::Fallback(
                RemoteFetchOutcome::PaywallOrBinaryOrUnsupported,
            );
        }
        let bytes = match response.bytes().await {
            Ok(b) => b,
            Err(err) => {
                tracing::debug!(error = %err, "web_fetch url_context body read error; falling back to local");
                return RemoteUrlContextAttempt::Fallback(
                    RemoteFetchOutcome::TransportOrServerError,
                );
            }
        };
        let value: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(err) => {
                tracing::debug!(error = %err, "web_fetch url_context JSON parse error; falling back to local");
                return RemoteUrlContextAttempt::Fallback(
                    RemoteFetchOutcome::PaywallOrBinaryOrUnsupported,
                );
            }
        };
        let parsed = if use_generate_content {
            parse_generate_content_url_context(&value)
        } else {
            parse_interactions_url_context(&value)
        };
        match parsed {
            UrlContextParseOutcome::Content(text) => RemoteUrlContextAttempt::Content(text),
            UrlContextParseOutcome::PaywallOrUnsupported => {
                tracing::debug!("web_fetch url_context paywall/unsupported; falling back to local");
                RemoteUrlContextAttempt::Fallback(RemoteFetchOutcome::PaywallOrBinaryOrUnsupported)
            }
        }
    }

    /// Fetch a URL and return its content as markdown. Handles: validation, HTTPS upgrade,
    /// allowlist gate (`U7`), SSRF check (`U8`/`U9`), Google `url_context` route + fallback
    /// (`U10`/`U11`/`U12`), local `reqwest` HTTP fetch with same-host redirects, HTML-to-markdown
    /// conversion, truncation, and caching.
    pub async fn fetch(
        &self,
        raw_url: &str,
        session_folder: Option<&Path>,
        read_tool_name: Option<&str>,
        execute_tool_name: Option<&str>,
    ) -> Result<WebFetchOutput, WebFetchError> {
        let mut url = validate_url(raw_url)?;
        upgrade_to_https(&mut url);

        let url_str = url.to_string();

        // Check cache.
        {
            let cache = self.cache.read();
            if let Some(cached) = cache.get(&url_str) {
                tracing::debug!("web_fetch cache hit for {url_str}");
                return Ok(cached.clone());
            }
        }

        // Gate 1 (U7): enforce configured `allowed_domains` BEFORE SSRF or any remote/local I/O.
        if let Some(ref allowed) = self.params.allowed_domains {
            let matcher = DomainMatcher::new(allowed);
            if let Some(denied) = matcher.check(&url) {
                let route = decide_web_fetch_route(
                    false,
                    FetchUrlClass::Public,
                    self.params.allow_local(),
                    self.params.proxy_endpoint.is_some(),
                    self.remote_route.is_some(),
                );
                debug_assert_eq!(route, WebFetchRoute::DenyDomain);
                return Ok(denied);
            }
        }

        // Gate 2 (U8/U9): SSRF check BEFORE any remote Google call or local fetch.
        let is_local_host = url.host_str().is_some_and(ssrf::is_explicit_local_host);
        let url_class = match ssrf::check_ssrf(&url, self.params.allow_local()).await {
            Ok(()) => {
                if is_local_host {
                    FetchUrlClass::Localhost
                } else {
                    FetchUrlClass::Public
                }
            }
            Err(err @ WebFetchError::SsrfBlocked { .. }) => {
                let blocked_class = if is_local_host {
                    FetchUrlClass::Localhost
                } else {
                    FetchUrlClass::PrivateSsrf
                };
                let route = decide_web_fetch_route(
                    true,
                    blocked_class,
                    self.params.allow_local(),
                    self.params.proxy_endpoint.is_some(),
                    self.remote_route.is_some(),
                );
                debug_assert_eq!(route, WebFetchRoute::BlockSsrf);
                return Err(err);
            }
            Err(err) => return Err(err),
        };

        self.fetch_classified(
            &url,
            &url_str,
            url_class,
            session_folder,
            read_tool_name,
            execute_tool_name,
        )
        .await
    }

    async fn fetch_classified(
        &self,
        url: &Url,
        url_str: &str,
        url_class: FetchUrlClass,
        session_folder: Option<&Path>,
        read_tool_name: Option<&str>,
        execute_tool_name: Option<&str>,
    ) -> Result<WebFetchOutput, WebFetchError> {
        let decision = decide_web_fetch_route(
            true,
            url_class,
            self.params.allow_local(),
            self.params.proxy_endpoint.is_some(),
            self.remote_route.is_some(),
        );
        match decision {
            WebFetchRoute::DenyDomain => {
                return Ok(WebFetchOutput::DomainNotAllowed(
                    url.host_str().unwrap_or_default().to_owned(),
                ));
            }
            WebFetchRoute::BlockSsrf => {
                return Err(WebFetchError::SsrfBlocked {
                    host: url.host_str().unwrap_or_default().to_owned(),
                    ip: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                });
            }
            WebFetchRoute::GoogleUrlContext => {
                if let Some(ref route) = self.remote_route {
                    match self.fetch_via_google_url_context(url, route).await {
                        RemoteUrlContextAttempt::Content(text) => {
                            debug_assert_eq!(
                                decide_web_fetch_fallback(RemoteFetchOutcome::Ok),
                                WebFetchFallback::ReturnRemoteContent
                            );
                            let render_span = tracing::info_span!(
                                "web_fetch.render",
                                bytes = tracing::field::Empty
                            );
                            let processed = self
                                .process_text_content(
                                    text.as_bytes(),
                                    "text/markdown",
                                    session_folder,
                                    RecoveryTools {
                                        read: read_tool_name,
                                        execute: execute_tool_name,
                                    },
                                )
                                .await;
                            render_span.record("bytes", processed.bytes as i64);
                            drop(render_span);
                            let was_truncated = processed.was_truncated;
                            let output = WebFetchOutput::Content(WebFetchContent {
                                url: url_str.to_owned(),
                                content: processed.content,
                                content_type: processed.content_type,
                                status_code: 200,
                                bytes: processed.bytes,
                                source_artifact: processed
                                    .artifact_path
                                    .map(|path| WebFetchSourceArtifact { path }),
                                inline_fallback: processed.inline_fallback,
                                output_location: None,
                            });
                            {
                                let mut cache = self.cache.write();
                                cache.insert_text(url_str.to_owned(), output.clone(), was_truncated);
                            }
                            return Ok(output);
                        }
                        RemoteUrlContextAttempt::Unauthorized { body, sent_key } => {
                            if let WebFetchFallback::FailUnauthorized401 {
                                attribute_web_fetch,
                            } = decide_web_fetch_fallback(RemoteFetchOutcome::Unauthorized401)
                                && attribute_web_fetch
                            {
                                self.record_401_attribution(sent_key.as_deref());
                            }
                            return Err(WebFetchError::Unauthorized { body });
                        }
                        RemoteUrlContextAttempt::Fallback(outcome) => {
                            match decide_web_fetch_fallback(outcome) {
                                WebFetchFallback::FallbackToLocal => {
                                    // U11: fall through cleanly to local reqwest + htmd.
                                }
                                WebFetchFallback::FailUnauthorized401 {
                                    attribute_web_fetch,
                                } => {
                                    if attribute_web_fetch {
                                        self.record_401_attribution(None);
                                    }
                                    return Err(WebFetchError::Unauthorized {
                                        body: "Unauthorized".to_owned(),
                                    });
                                }
                                WebFetchFallback::ReturnRemoteContent => {}
                            }
                        }
                    }
                }
            }
            WebFetchRoute::LocalReqwest => {}
        }

        // Local reqwest + htmd path.
        let http = self.http.get_or_rebuild()?;
        let http_span = tracing::info_span!("web_fetch.http", bytes = tracing::field::Empty);
        let result = match fetch_url(
            &http,
            url,
            self.params.max_content_length(),
            self.params.allow_local(),
        )
        .await
        {
            Ok(result) => result,
            Err(e @ WebFetchError::HttpRequest(_)) => {
                self.http.invalidate();
                return Err(e);
            }
            Err(e) => return Err(e),
        };

        let (body, content_type, final_url, status_code) = match result {
            FetchResult::Content {
                body,
                content_type,
                final_url,
                status_code,
            } => (body, content_type, final_url, status_code),
            FetchResult::CrossHostRedirect {
                original_host,
                redirect_url,
            } => {
                return Ok(WebFetchOutput::CrossHostRedirect {
                    original_host,
                    redirect_url,
                });
            }
        };
        http_span.record("bytes", body.len() as i64);
        drop(http_span);

        // PDF: save raw bytes to disk instead of lossy UTF-8 conversion.
        if is_pdf(&content_type) {
            let media_session_folder = require_media_session_folder(session_folder)?;
            let output = save_pdf(
                &self.download_writer,
                media_session_folder,
                &body,
                final_url,
                content_type,
                status_code,
                read_tool_name,
            )
            .await?;
            return Ok(output);
        }

        // Image: validate magic bytes, save to disk.
        if is_image(&content_type) {
            if !validate_media_magic_bytes(&content_type, &body) {
                return Err(WebFetchError::ContentTypeMismatch {
                    content_type,
                    url: final_url,
                });
            }
            let media_session_folder = require_media_session_folder(session_folder)?;
            let output = save_image(
                &self.image_writer,
                media_session_folder,
                &body,
                final_url,
                content_type,
                status_code,
                read_tool_name,
            )
            .await?;
            return Ok(output);
        }

        // Video: validate magic bytes, save to disk.
        if is_video(&content_type) {
            if !validate_media_magic_bytes(&content_type, &body) {
                return Err(WebFetchError::ContentTypeMismatch {
                    content_type,
                    url: final_url,
                });
            }
            let media_session_folder = require_media_session_folder(session_folder)?;
            let output = save_video(
                &self.video_writer,
                media_session_folder,
                &body,
                final_url,
                content_type,
                status_code,
            )
            .await?;
            return Ok(output);
        }

        // Reject binary content types that would produce garbage through lossy UTF-8.
        if is_binary_content_type(&content_type) {
            return Err(WebFetchError::UnsupportedContentType {
                content_type,
                url: final_url,
            });
        }

        let render_span = tracing::info_span!("web_fetch.render", bytes = tracing::field::Empty);
        let processed = self
            .process_text_content(
                &body,
                &content_type,
                session_folder,
                RecoveryTools {
                    read: read_tool_name,
                    execute: execute_tool_name,
                },
            )
            .await;
        render_span.record("bytes", processed.bytes as i64);
        drop(render_span);
        let was_truncated = processed.was_truncated;

        let output = WebFetchOutput::Content(WebFetchContent {
            url: final_url,
            content: processed.content,
            content_type: processed.content_type,
            status_code,
            bytes: processed.bytes,
            source_artifact: processed
                .artifact_path
                .map(|path| WebFetchSourceArtifact { path }),
            inline_fallback: processed.inline_fallback,
            output_location: None,
        });

        // Insert into cache.
        {
            let mut cache = self.cache.write();
            cache.insert_text(url_str.to_owned(), output.clone(), was_truncated);
        }

        Ok(output)
    }

    async fn process_text_content(
        &self,
        body: &[u8],
        content_type: &str,
        session_folder: Option<&Path>,
        tools: RecoveryTools<'_>,
    ) -> ProcessedText {
        let raw_content = String::from_utf8_lossy(body);
        let content = if is_html(content_type) {
            html_to_markdown(&self.converter, &raw_content)
        } else {
            raw_content.into_owned()
        };
        let content = strip_base64_data_uris(content);
        let bytes = content.len();
        let output_content_type = if is_html(content_type) {
            "markdown".to_string()
        } else {
            content_type.to_owned()
        };
        let overflow = self
            .overflow
            .process(
                content,
                inline_budget(
                    self.params.context_window_tokens(),
                    self.params.max_markdown_length(),
                ),
                session_folder,
                &output_content_type,
                tools,
            )
            .await;
        ProcessedText {
            content: overflow.content,
            content_type: output_content_type,
            bytes,
            was_truncated: overflow.was_truncated,
            artifact_path: overflow.artifact_path,
            inline_fallback: overflow.path_free_content,
        }
    }
}

// ───────────────────────────────────────────────────────────────────────────
// URL Validation
// ───────────────────────────────────────────────────────────────────────────

/// Validates URL scheme, length, credentials, and hostname labels.
fn validate_url(raw: &str) -> Result<Url, WebFetchError> {
    if raw.len() > MAX_URL_LENGTH {
        return Err(WebFetchError::UrlTooLong {
            max: MAX_URL_LENGTH,
        });
    }

    let parsed = Url::parse(raw)?; // uses #[from] url::ParseError

    match parsed.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(WebFetchError::UnsupportedScheme {
                scheme: scheme.to_string(),
            });
        }
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(WebFetchError::CredentialsInUrl);
    }

    if let Some(host) = parsed.host_str()
        && host.split('.').count() < 2
        // `localhost` is a single-label name; SSRF still requires
        // allow_local for explicit local hosts.
        && !ssrf::is_explicit_local_host(host)
    {
        return Err(WebFetchError::SingleLabelHost {
            host: host.to_string(),
        });
    }

    Ok(parsed)
}

/// Upgrade `http://` to `https://`, except for explicit loopback hosts. Local dev servers almost
/// always speak plain HTTP; forcing TLS would break `http://127.0.0.1` / `http://localhost` when
/// local binding is opted in.
fn upgrade_to_https(url: &mut Url) {
    if url.scheme() != "http" {
        return;
    }
    if let Some(host) = url.host_str()
        && ssrf::is_explicit_local_host(host)
    {
        return;
    }
    let _ = url.set_scheme("https");
}

// ───────────────────────────────────────────────────────────────────────────
// HTTP Fetching
// ───────────────────────────────────────────────────────────────────────────

enum FetchResult {
    Content {
        body: Vec<u8>,
        content_type: String,
        final_url: String,
        status_code: u16,
    },
    CrossHostRedirect {
        original_host: String,
        redirect_url: String,
    },
}

/// Fetch a URL with manual same-host redirect handling. Re-runs SSRF checks on every hop so DNS
/// rebinding between redirects cannot sneak a previously-blocked address past the initial check
/// (partial TOCTOU mitigation; peer IP on the live TCP connection is not available from reqwest).
async fn fetch_url(
    client: &reqwest::Client,
    url: &Url,
    max_content_length: usize,
    allow_local: bool,
) -> Result<FetchResult, WebFetchError> {
    let mut current_url = url.clone();
    let mut hops = 0;

    // Loop to follow redirects under the same host.
    loop {
        // Re-check on every hop (including the first) so a rebinding name that
        // was public at the pre-fetch check cannot become loopback/private here.
        ssrf::check_ssrf(&current_url, allow_local).await?;

        let resp = client
            .get(current_url.as_str())
            .header(USER_AGENT, USER_AGENT_STRING)
            .header(
                ACCEPT,
                "text/markdown,text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .send()
            .await?;

        let status = resp.status();

        if status.is_redirection() {
            hops += 1;
            if hops > MAX_REDIRECTS {
                return Err(WebFetchError::TooManyRedirects { max: MAX_REDIRECTS });
            }

            // Follow same host; break on cross-host.
            if let Some(location) = resp.headers().get("location") {
                let location_str = location.to_str().unwrap_or("");
                let mut next_url = current_url
                    .join(location_str)
                    .map_err(|e| WebFetchError::InvalidRedirect(format!("{e}")))?;
                if is_same_host(&current_url, &next_url) {
                    // Re-apply https upgrade on every hop: Location may be
                    // absolute `http://…` and would otherwise silently
                    // downgrade an https fetch. Local hosts still skip TLS.
                    upgrade_to_https(&mut next_url);
                    // check_ssrf runs at the top of the next loop iteration.
                    current_url = next_url;
                    continue;
                }
                return Ok(FetchResult::CrossHostRedirect {
                    original_host: current_url.host_str().unwrap_or("unknown").to_string(),
                    redirect_url: next_url.to_string(),
                });
            }
        }

        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("text/html")
            .to_string();
        let final_url = resp.url().to_string();
        let status_code = status.as_u16();

        let body = resp.bytes().await?;

        if body.len() > max_content_length {
            return Err(WebFetchError::ResponseTooLarge {
                max: max_content_length,
            });
        }

        return Ok(FetchResult::Content {
            body: body.to_vec(),
            content_type,
            final_url,
            status_code,
        });
    }
}

/// Exact host equality — no `www.` stripping. Distinct DNS labels (even when
/// one is a `www` subdomain of the other) have independent A records and must
/// surface as cross-host redirects rather than auto-follow.
fn is_same_host(a: &Url, b: &Url) -> bool {
    a.host_str() == b.host_str()
}

// ───────────────────────────────────────────────────────────────────────────
// Content Processing
// ───────────────────────────────────────────────────────────────────────────

fn require_media_session_folder(session_folder: Option<&Path>) -> Result<&Path, WebFetchError> {
    session_folder.ok_or_else(|| {
        WebFetchError::IoError(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "session folder is unavailable",
        ))
    })
}

fn is_html(content_type: &str) -> bool {
    content_type.contains("text/html") || content_type.contains("application/xhtml")
}

fn is_pdf(content_type: &str) -> bool {
    content_type.contains("application/pdf")
}

/// Returns `true` for image content types, excluding SVG (which can contain
/// `<script>` tags and event handlers — an XSS vector if saved and opened).
fn is_image(content_type: &str) -> bool {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_ascii_lowercase();
    mime.starts_with("image/") && mime != "image/svg+xml"
}

fn is_video(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_ascii_lowercase()
        .starts_with("video/")
}

/// Validate that the first bytes of `body` match the magic bytes expected for
/// the claimed `content_type`. Returns `true` when the bytes match or when the
/// subtype is unknown (fail-open for niche formats).
fn validate_media_magic_bytes(content_type: &str, body: &[u8]) -> bool {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "image/png" => body.starts_with(&[0x89, 0x50, 0x4E, 0x47]),
        "image/jpeg" => body.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/gif" => body.starts_with(b"GIF8"),
        "image/webp" => {
            body.len() >= 12
                && body.get(..4) == Some(b"RIFF".as_slice())
                && body.get(8..12) == Some(b"WEBP".as_slice())
        }
        "video/mp4" => body.len() >= 8 && body.get(4..8) == Some(b"ftyp".as_slice()),
        "video/webm" => body.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]),
        _ => true, // unknown subtypes: allow (fail-open for niche formats)
    }
}

/// Map a media Content-Type to the correct file extension.
fn media_extension(content_type: &str) -> &'static str {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "video/x-msvideo" => "avi",
        _ => "bin",
    }
}

/// Returns `true` for content types that are binary and would produce garbage through
/// `String::from_utf8_lossy`. Text-like types (`text/*`, `application/json`, `application/xml`,
/// `application/javascript`, etc.) return `false`.
fn is_binary_content_type(content_type: &str) -> bool {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_ascii_lowercase();

    if mime.starts_with("text/") {
        return false;
    }
    !matches!(
        mime.as_str(),
        "application/json"
            | "application/xml"
            | "application/javascript"
            | "application/ecmascript"
            | "application/x-javascript"
            | "application/xhtml+xml"
            | "application/rss+xml"
            | "application/atom+xml"
            | "application/soap+xml"
            | "application/xslt+xml"
            | "application/mathml+xml"
            | "application/svg+xml"
            | "application/x-www-form-urlencoded"
            | "application/graphql"
            | "application/ld+json"
            | "application/schema+json"
            | "application/vnd.api+json"
            | "application/x-yaml"
            | "application/yaml"
            | "application/toml"
    )
}

/// Save fetched PDF bytes to the session download directory and return a
/// `WebFetchOutput` pointing the model at the saved file.
async fn save_pdf(
    writer: &SessionFileWriter,
    session_folder: &Path,
    body: &[u8],
    final_url: String,
    content_type: String,
    status_code: u16,
    read_tool_name: Option<&str>,
) -> Result<WebFetchOutput, WebFetchError> {
    let path = writer
        .save(session_folder, body, None)
        .await
        .map_err(|e| WebFetchError::IoError(std::io::Error::other(e.to_string())))?;

    tracing::info!(
        path = %path.display(),
        bytes = body.len(),
        "PDF saved to disk"
    );

    let read_hint = read_tool_name.map_or_else(String::new, |name| {
        format!(" Use the {name} tool to view its contents.")
    });
    let content = format!(
        "PDF downloaded ({} bytes) and saved to {}.{}",
        body.len(),
        path.display(),
        read_hint,
    );
    Ok(WebFetchOutput::Content(WebFetchContent {
        url: final_url,
        content: content.clone(),
        content_type,
        status_code,
        bytes: body.len(),
        source_artifact: None,
        inline_fallback: Some(content),
        output_location: None,
    }))
}

/// Save fetched image bytes to the session images directory and return a
/// `WebFetchOutput` pointing the model at the saved file.
async fn save_image(
    writer: &SessionFileWriter,
    session_folder: &Path,
    body: &[u8],
    final_url: String,
    content_type: String,
    status_code: u16,
    read_tool_name: Option<&str>,
) -> Result<WebFetchOutput, WebFetchError> {
    let ext = media_extension(&content_type);
    let path = writer
        .save(session_folder, body, Some(ext))
        .await
        .map_err(|e| WebFetchError::IoError(std::io::Error::other(e.to_string())))?;

    tracing::info!(
        path = %path.display(),
        bytes = body.len(),
        "Image saved to disk"
    );

    let read_hint = read_tool_name.map_or_else(String::new, |name| {
        format!(" Use the {name} tool to view its contents.")
    });
    let content = format!(
        "Image downloaded ({} bytes, {}) and saved to {}.{}",
        body.len(),
        content_type,
        path.display(),
        read_hint,
    );
    Ok(WebFetchOutput::Content(WebFetchContent {
        url: final_url,
        content: content.clone(),
        content_type,
        status_code,
        bytes: body.len(),
        source_artifact: None,
        inline_fallback: Some(content),
        output_location: None,
    }))
}

/// Save fetched video bytes to the session videos directory and return a
/// `WebFetchOutput` pointing the model at the saved file.
async fn save_video(
    writer: &SessionFileWriter,
    session_folder: &Path,
    body: &[u8],
    final_url: String,
    content_type: String,
    status_code: u16,
) -> Result<WebFetchOutput, WebFetchError> {
    let ext = media_extension(&content_type);
    let path = writer
        .save(session_folder, body, Some(ext))
        .await
        .map_err(|e| WebFetchError::IoError(std::io::Error::other(e.to_string())))?;

    tracing::info!(
        path = %path.display(),
        bytes = body.len(),
        "Video saved to disk"
    );

    let content = format!(
        "Video downloaded ({} bytes, {}) and saved to {}.",
        body.len(),
        content_type,
        path.display(),
    );
    Ok(WebFetchOutput::Content(WebFetchContent {
        url: final_url,
        content: content.clone(),
        content_type,
        status_code,
        bytes: body.len(),
        source_artifact: None,
        inline_fallback: Some(content),
        output_location: None,
    }))
}

fn html_to_markdown(converter: &htmd::HtmlToMarkdown, html: &str) -> String {
    let cleaned = clean_html(html);
    converter
        .convert(&cleaned)
        .unwrap_or_else(|_| html.to_string())
}

/// Remove common noisy elements from HTML before markdown conversion.
fn clean_html(html: &str) -> String {
    let mut document = Html::parse_document(html);

    // Never detach the root element itself - the broad selectors below can match
    // attributes on <html> (e.g. class="...advert..."), which would leave the
    // tree with no root element. Looked up fallibly so we never assume one exists.
    let root_id = document
        .tree
        .root()
        .children()
        .find(|child| child.value().is_element())
        .map(|node| node.id());

    let selectors: Vec<Selector> = [
        "nav",
        "header",
        "footer",
        "[class*='cookie']",
        "[class*='sidebar']",
        "[class*='ad-']",
        "[class*='advert']",
        "[id*='cookie']",
        "[id*='sidebar']",
        "[id*='ad-']",
        "[id*='advert']",
    ]
    .iter()
    .filter_map(|s| Selector::parse(s).ok())
    .collect();

    selectors.iter().for_each(|selector| {
        document
            .select(selector)
            .map(|e| e.id())
            .collect::<Vec<_>>()
            .into_iter()
            .for_each(|id| {
                if Some(id) == root_id {
                    return;
                }
                if let Some(mut node) = document.tree.get_mut(id) {
                    node.detach();
                }
            });
    });

    // Serialize the whole document rather than `root_element()`, which panics if
    // the tree somehow has no root element.
    document.html()
}

/// Strip base64 data URIs from content to prevent token bloat. Uses manual scanning (`find` + byte
/// matching) instead of regex for lower overhead — no compilation cost and O(n) linear scanning.
fn strip_base64_data_uris(content: String) -> String {
    // A valid base64 quantum is 4 characters; anything shorter is noise.
    const MIN_BASE64_PAYLOAD: usize = 4;
    // RFC 2397 headers are short (MIME + parameters); reject oversized ones
    // to avoid echoing attacker-controlled megabyte strings into the output.
    const MAX_HEADER_LEN: usize = 120;

    if !content.contains("data:") {
        return content;
    }

    let s = content.as_str();
    let mut result = String::with_capacity(s.len());
    let mut last_end = 0;
    let mut search_from = 0;

    while let Some(rel) = s.get(search_from..).and_then(|tail| tail.find("data:")) {
        let start = search_from + rel;

        // "data:" must look like a URI scheme start, not a substring of
        // another word (e.g. "metadata:", "validata:").
        if start
            .checked_sub(1)
            .and_then(|i| s.as_bytes().get(i))
            .is_some_and(|b| b.is_ascii_alphanumeric())
        {
            search_from = start + 5;
            continue;
        }

        if let Some(rel_comma) = s.get(start..).and_then(|tail| tail.find(',')) {
            let comma = start + rel_comma;
            let Some(header) = s.get(start + 5..comma) else {
                search_from = start + 5;
                continue;
            };

            // RFC 2397 forbids whitespace in the header, and real headers
            // are short ASCII. Reject anything that violates this.
            if header.len() > MAX_HEADER_LEN || header.bytes().any(|b| b.is_ascii_whitespace()) {
                search_from = start + 5;
                continue;
            }

            let mut parts = header.split(';');
            let mime = parts
                .next()
                .expect("split always yields at least one element");
            let mime = if mime.is_empty() { "unknown" } else { mime };

            if parts.any(|p| p.eq_ignore_ascii_case("base64")) {
                // Consume valid base64 characters after the comma.
                let payload_start = comma + 1;
                let Some(payload) = s.get(payload_start..) else {
                    search_from = start + 5;
                    continue;
                };
                let payload_len = payload
                    .bytes()
                    .take_while(|b| {
                        matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'=')
                    })
                    .count();

                if payload_len >= MIN_BASE64_PAYLOAD {
                    let Some(prefix) = s.get(last_end..start) else {
                        search_from = start + 5;
                        continue;
                    };
                    result.push_str(prefix);
                    result.push_str("[base64 ");
                    result.push_str(mime);
                    result.push_str(" data removed]");
                    last_end = payload_start + payload_len;
                    search_from = last_end;
                    continue;
                }
            }
        }

        search_from = start + 5;
    }

    if last_end == 0 {
        return content;
    }
    if let Some(tail) = s.get(last_end..) {
        result.push_str(tail);
    }
    result
}

// ───────────────────────────────────────────────────────────────────────────
// Tests
// ───────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn test_converter() -> htmd::HtmlToMarkdown {
        htmd::HtmlToMarkdown::builder()
            .skip_tags(vec![
                "script", "style", "noscript", "svg", "iframe", "object", "embed",
            ])
            .build()
    }

    #[tokio::test]
    async fn oversized_html_persists_exact_pre_truncation_markdown() {
        let tmp = tempfile::tempdir().unwrap();
        let client = WebFetchClient::new(&WebFetchParams {
            context_window_tokens: Some(100),
            ..WebFetchParams::default()
        })
        .unwrap();
        let tail = "TAIL-MUST-REMAIN-RECOVERABLE";
        let html = format!(
            "<h1>Heading</h1>{}<p>{tail}</p>",
            "<p>body line</p>".repeat(1_000)
        );
        let expected = strip_base64_data_uris(html_to_markdown(&test_converter(), &html));

        let processed = client
            .process_text_content(
                html.as_bytes(),
                "text/html; charset=utf-8",
                Some(tmp.path()),
                RecoveryTools {
                    read: Some("ReadAsset"),
                    execute: Some("ExecuteAsset"),
                },
            )
            .await;

        assert!(processed.was_truncated);
        assert_eq!(processed.content_type, "markdown");
        assert_eq!(processed.bytes, expected.len());
        assert!(!processed.content.contains(tail));
        assert!(expected.contains(tail));
        let artifact = tmp.path().join("web_fetch/1.md");
        assert!(
            processed
                .content
                .contains(artifact.to_string_lossy().as_ref())
        );
        assert_eq!(tokio::fs::read_to_string(artifact).await.unwrap(), expected);
    }

    // ── URL validation ──────────────────────────────────────────────────

    #[test]
    fn validate_url_accepts_valid() {
        assert!(validate_url("https://docs.rs/reqwest/latest").is_ok());
        assert!(validate_url("https://github.com/seanmonstar/reqwest").is_ok());
        assert!(validate_url("http://example.com/path?q=1#frag").is_ok());
    }

    #[test]
    fn validate_url_rejects_single_label_hosts() {
        // localhost is an explicit local host; SSRF still blocks it unless
        // allow_local is set on tool params.
        assert!(validate_url("http://localhost:8080/foo").is_ok());
        assert!(validate_url("http://intranet/foo").is_err());
        assert!(validate_url("http://metadata/computeMetadata").is_err());
    }

    #[test]
    fn upgrade_to_https_skips_explicit_local_hosts() {
        let mut local = Url::parse("http://127.0.0.1:8080/").unwrap();
        upgrade_to_https(&mut local);
        assert_eq!(local.scheme(), "http");

        let mut localhost = Url::parse("http://localhost:3000/").unwrap();
        upgrade_to_https(&mut localhost);
        assert_eq!(localhost.scheme(), "http");

        let mut public = Url::parse("http://example.com/").unwrap();
        upgrade_to_https(&mut public);
        assert_eq!(public.scheme(), "https");
    }

    #[test]
    fn validate_url_rejects_credentials() {
        assert!(validate_url("https://user:pass@example.com/foo").is_err());
        assert!(validate_url("https://admin@example.com/foo").is_err());
    }

    #[test]
    fn validate_url_rejects_long_urls() {
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL_LENGTH));
        assert!(validate_url(&long).is_err());
    }

    #[test]
    fn validate_url_rejects_unsupported_schemes() {
        assert!(validate_url("ftp://example.com/file.txt").is_err());
        assert!(validate_url("file:///etc/passwd").is_err());
        assert!(validate_url("data:text/html,<h1>hi</h1>").is_err());
    }

    #[test]
    fn validate_url_rejects_garbage() {
        assert!(validate_url("not a url").is_err());
        assert!(validate_url("").is_err());
    }

    #[test]
    fn upgrade_http_to_https() {
        let mut url = Url::parse("http://example.com/path").unwrap();
        upgrade_to_https(&mut url);
        assert_eq!(url.scheme(), "https");
    }

    #[test]
    fn upgrade_https_is_noop() {
        let mut url = Url::parse("https://example.com/path").unwrap();
        upgrade_to_https(&mut url);
        assert_eq!(url.scheme(), "https");
    }

    // ── Same-host redirect check ────────────────────────────────────────

    #[test]
    fn same_host_exact_match() {
        let a = Url::parse("https://example.com/a").unwrap();
        let b = Url::parse("https://example.com/b").unwrap();
        assert!(is_same_host(&a, &b));
    }

    #[test]
    fn www_subdomain_is_cross_host() {
        let a = Url::parse("https://example.com/a").unwrap();
        let c = Url::parse("https://www.example.com/a").unwrap();
        assert!(!is_same_host(&a, &c));
        assert!(!is_same_host(&c, &a));
    }

    #[test]
    fn different_host_rejected() {
        let a = Url::parse("https://example.com/a").unwrap();
        let d = Url::parse("https://other.com/a").unwrap();
        assert!(!is_same_host(&a, &d));
    }

    #[test]
    fn same_host_redirect_location_reupgrades_http() {
        // Absolute http Location on an https origin must not stay http when
        // followed as a same-host hop (upgrade_to_https reapplied each hop).
        let origin = Url::parse("https://example.com/start").unwrap();
        let mut next = origin.join("http://example.com/next").unwrap();
        assert_eq!(next.scheme(), "http");
        assert!(is_same_host(&origin, &next));
        upgrade_to_https(&mut next);
        assert_eq!(next.scheme(), "https");
        assert_eq!(next.as_str(), "https://example.com/next");
    }

    // ── Content type detection ──────────────────────────────────────────

    #[test]
    fn is_html_detects_html_types() {
        assert!(is_html("text/html"));
        assert!(is_html("text/html; charset=utf-8"));
        assert!(is_html("application/xhtml+xml"));
    }

    #[test]
    fn is_html_rejects_non_html() {
        assert!(!is_html("text/plain"));
        assert!(!is_html("text/markdown"));
        assert!(!is_html("application/json"));
        assert!(!is_html("application/pdf"));
    }

    // ── PDF content type detection ────────────────────────────────────

    #[test]
    fn is_pdf_detects_pdf_types() {
        assert!(is_pdf("application/pdf"));
        assert!(is_pdf("application/pdf; charset=utf-8"));
    }

    #[test]
    fn is_pdf_rejects_non_pdf() {
        assert!(!is_pdf("text/html"));
        assert!(!is_pdf("text/plain"));
        assert!(!is_pdf("application/json"));
        assert!(!is_pdf("application/octet-stream"));
    }

    // ── Binary content type detection ────────────────────────────────

    #[test]
    fn binary_detects_images_and_media() {
        assert!(is_binary_content_type("image/png"));
        assert!(is_binary_content_type("image/jpeg"));
        assert!(is_binary_content_type("image/gif"));
        assert!(is_binary_content_type("audio/mpeg"));
        assert!(is_binary_content_type("video/mp4"));
        assert!(is_binary_content_type("application/octet-stream"));
        assert!(is_binary_content_type("application/zip"));
        assert!(is_binary_content_type("application/wasm"));
        assert!(is_binary_content_type("font/woff2"));
    }

    #[test]
    fn binary_allows_text_types() {
        assert!(!is_binary_content_type("text/plain"));
        assert!(!is_binary_content_type("text/html"));
        assert!(!is_binary_content_type("text/html; charset=utf-8"));
        assert!(!is_binary_content_type("text/markdown"));
        assert!(!is_binary_content_type("text/csv"));
        assert!(!is_binary_content_type("text/xml"));
    }

    #[test]
    fn binary_allows_text_like_application_types() {
        assert!(!is_binary_content_type("application/json"));
        assert!(!is_binary_content_type("application/json; charset=utf-8"));
        assert!(!is_binary_content_type("application/xml"));
        assert!(!is_binary_content_type("application/javascript"));
        assert!(!is_binary_content_type("application/xhtml+xml"));
        assert!(!is_binary_content_type("application/svg+xml"));
        assert!(!is_binary_content_type("application/ld+json"));
        assert!(!is_binary_content_type("application/yaml"));
        assert!(!is_binary_content_type("application/graphql"));
    }

    // ── HTML to markdown conversion ─────────────────────────────────────

    #[test]
    fn html_to_markdown_basic() {
        let md = html_to_markdown(&test_converter(), "<h1>Hello</h1><p>World</p>");
        assert!(md.contains("Hello"));
        assert!(md.contains("World"));
    }

    #[test]
    fn html_to_markdown_strips_script_and_style() {
        let html = r#"<h1>Title</h1>
            <script>var x = 1; alert("hi");</script>
            <style>body { color: red; }</style>
            <p>Content</p>"#;
        let md = html_to_markdown(&test_converter(), html);
        assert!(md.contains("Title"));
        assert!(md.contains("Content"));
        assert!(!md.contains("alert"), "script content should be stripped");
        assert!(
            !md.contains("color: red"),
            "style content should be stripped"
        );
    }

    #[test]
    fn html_to_markdown_strips_noscript() {
        let html = "<p>Visible</p><noscript>Enable JavaScript</noscript>";
        let md = html_to_markdown(&test_converter(), html);
        assert!(md.contains("Visible"));
        assert!(
            !md.contains("Enable JavaScript"),
            "noscript content should be stripped"
        );
    }

    #[test]
    fn html_to_markdown_strips_svg() {
        let html = r#"<p>Text</p><svg xmlns="http://www.w3.org/2000/svg"><circle r="5"/></svg>"#;
        let md = html_to_markdown(&test_converter(), html);
        assert!(md.contains("Text"));
        assert!(!md.contains("circle"), "SVG content should be stripped");
    }

    #[test]
    fn html_to_markdown_preserves_links() {
        let html = r#"<a href="https://example.com">Click here</a>"#;
        let md = html_to_markdown(&test_converter(), html);
        assert!(md.contains("[Click here]"));
        assert!(md.contains("(https://example.com)"));
    }

    #[test]
    fn html_to_markdown_preserves_code_blocks() {
        let html = "<pre><code>fn main() {}</code></pre>";
        let md = html_to_markdown(&test_converter(), html);
        assert!(md.contains("fn main() {}"));
    }

    #[test]
    fn html_to_markdown_preserves_lists() {
        let html = "<ul><li>One</li><li>Two</li><li>Three</li></ul>";
        let md = html_to_markdown(&test_converter(), html);
        assert!(md.contains("One"));
        assert!(md.contains("Two"));
        assert!(md.contains("Three"));
    }

    #[test]
    fn html_to_markdown_handles_nested_elements() {
        let html = r#"<p>This is <strong>bold <em>and italic</em></strong> text.</p>"#;
        let md = html_to_markdown(&test_converter(), html);
        assert!(md.contains("bold"));
        assert!(md.contains("and italic"));
    }

    #[test]
    fn html_to_markdown_handles_empty_input() {
        let md = html_to_markdown(&test_converter(), "");
        assert!(md.is_empty() || md.trim().is_empty());
    }

    #[test]
    fn html_to_markdown_strips_iframe() {
        let html = r#"<p>Content</p><iframe src="https://evil.com/embed"></iframe><p>More</p>"#;
        let md = html_to_markdown(&test_converter(), html);
        assert!(md.contains("Content"));
        assert!(md.contains("More"));
        assert!(!md.contains("evil.com"), "iframe should be stripped");
    }

    #[test]
    fn html_to_markdown_full_page_strips_boilerplate() {
        let html = r#"<!DOCTYPE html>
<html>
<head>
  <title>Test Page</title>
  <script>var tracking = true;</script>
  <style>body { margin: 0; }</style>
</head>
<body>
  <nav><a href="/">Home</a><a href="/about">About</a></nav>
  <main>
    <h1>Article Title</h1>
    <p>This is the main content of the article.</p>
  </main>
  <footer>Copyright 2025</footer>
  <script>analytics.track('pageview');</script>
</body>
</html>"#;
        let md = html_to_markdown(&test_converter(), html);
        assert!(md.contains("Article Title"), "article title should survive");
        assert!(md.contains("main content"), "article body should survive");
        assert!(
            !md.contains("tracking"),
            "head script content should be stripped"
        );
        assert!(
            !md.contains("analytics.track"),
            "body script content should be stripped"
        );
        assert!(
            !md.contains("margin: 0"),
            "style content should be stripped"
        );
    }

    #[test]
    fn html_to_markdown_handles_tables() {
        let html = r#"<table>
            <tr><th>Name</th><th>Value</th></tr>
            <tr><td>Alpha</td><td>1</td></tr>
            <tr><td>Beta</td><td>2</td></tr>
        </table>"#;
        let md = html_to_markdown(&test_converter(), html);
        assert!(md.contains("Name"));
        assert!(md.contains("Alpha"));
        assert!(md.contains("Beta"));
    }

    // ── Base64 data URI stripping ─────────────────────────────────────

    /// Golden test: verify exact output format for the most common case.
    #[test]
    fn strip_base64_output_format() {
        let result = strip_base64_data_uris(
            "Before ![logo](data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==) after".to_owned(),
        );
        assert_eq!(
            result,
            "Before ![logo]([base64 image/png data removed]) after"
        );
    }

    /// Inputs the scanner must leave untouched.
    #[test]
    fn strip_base64_rejects_invalid() {
        let cases: &[&str] = &[
            // whitespace in header (RFC 2397 forbids)
            "data: image/png ;base64,AAAA== end",
            // payload too short (< 4 chars)
            "data:image/png;base64,AA= end",
            // empty payload
            "data:image/png;base64, end",
            // no comma after data:
            "data:image/png;base64 with no comma",
            // truncated data: at EOF
            "trailing data:",
        ];
        for input in cases {
            assert_eq!(
                strip_base64_data_uris(input.to_string()),
                *input,
                "should not strip: {input:?}"
            );
        }
    }

    /// Oversized header must be rejected (can't be a static string).
    #[test]
    fn strip_base64_rejects_oversized_header() {
        let huge_mime = "x".repeat(10_000);
        let input = format!("data:{huge_mime};base64,AAAA== end");
        assert_eq!(strip_base64_data_uris(input.clone()), input);
    }

    /// Multi-param headers and case-insensitive marker — capabilities
    /// the manual scanner has beyond the original regex.
    #[test]
    fn strip_base64_extended_headers() {
        assert_eq!(
            strip_base64_data_uris("data:text/plain;charset=utf-8;base64,SGVsbG8= end".to_owned()),
            "[base64 text/plain data removed] end"
        );
        assert!(
            strip_base64_data_uris("data:image/png;Base64,AAAA==".to_owned())
                .contains("[base64 image/png data removed]")
        );
    }

    // ── Regex equivalence ──────────────────────────────────────────────

    /// Reference implementation: the original regex-based stripper.
    fn strip_base64_data_uris_regex(content: &str) -> String {
        let re = regex::Regex::new(r"data:([^;,\s]{1,80});base64,[A-Za-z0-9+/=]+")
            .expect("valid base64 data URI regex");
        re.replace_all(content, |caps: &regex::Captures| {
            let mime = caps.get(1).map_or("unknown", |m| m.as_str());
            format!("[base64 {mime} data removed]")
        })
        .into_owned()
    }

    /// Both implementations must produce identical output on all realistic inputs. Covers: markdown
    /// images, standalone URIs, multiple URIs, normal URLs, non-base64 data URIs, HTML/CSS
    /// contexts, various positions, and real-world payloads.
    #[test]
    fn strip_base64_equivalence_with_regex() {
        let cases: &[&str] = &[
            "no data URIs here",
            "![logo](data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==) after",
            "See data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0 here",
            "![a](data:image/png;base64,AAAA==) text ![b](data:image/jpeg;base64,/9j/4AAQ==)",
            "![img](https://example.com/logo.png) and [link](https://example.com)",
            "data:text/html,%3Ch1%3EHello%3C%2Fh1%3E",
            "Just normal markdown with **bold** and [link](https://x.com)",
            r#"<img src="data:image/png;base64,iVBORw0KGgo="> text"#,
            "background: url(data:image/svg+xml;base64,PHN2Zz4=) no-repeat",
            "before data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7 after",
            "data:image/png;base64,AA==",
            "data:application/octet-stream;base64,AQID",
            "x data:a/b;base64,AAAA== y data:c/d;base64,BBBB== z",
            "data:image/png;base64,AAAA== rest",
            "rest data:image/png;base64,AAAA==",
            "data:image/png;base64,AAAA==",
            "data:image/x-icon;base64,AAABAAEAEBAQAAEABAAoAQAAFgAAACgAAAAQAAAAIAAAAAEABAAAAAAAgAAA",
        ];
        for input in cases {
            let regex_out = strip_base64_data_uris_regex(input);
            let manual_out = strip_base64_data_uris(input.to_string());
            assert_eq!(manual_out, regex_out, "mismatch on input: {input:?}");
        }
    }

    /// The manual scanner correctly rejects word-internal "data:" prefixes
    /// that the regex would false-positive on.
    #[test]
    fn strip_base64_rejects_word_internal_data_prefix() {
        for input in ["metadata:foo;base64,AAAA==", "validata:bar;base64,BBBB=="] {
            let manual_out = strip_base64_data_uris(input.to_string());
            let regex_out = strip_base64_data_uris_regex(input);
            assert_eq!(
                manual_out, input,
                "manual scanner should NOT strip: {input:?}"
            );
            assert_ne!(
                regex_out, manual_out,
                "expected divergence from regex on: {input:?}"
            );
        }
    }

    // ── Proxy configs ─────────────────────────────────────

    #[test]
    fn proxy_endpoint_round_trips_through_config() {
        let json = r#"{"proxy_endpoint": "https://proxy.corp.example.com", "allowed_domains": ["example.com"]}"#;
        let params: WebFetchParams = serde_json::from_str(json).unwrap();
        assert_eq!(
            params.proxy_endpoint.as_deref(),
            Some("https://proxy.corp.example.com")
        );

        // Client builds successfully with the proxy endpoint set.
        let client = WebFetchClient::new(&params);
        assert!(client.is_ok());
    }

    #[test]
    fn proxy_endpoint_defaults_to_none() {
        let json = r#"{"allowed_domains": ["example.com"]}"#;
        let params: WebFetchParams = serde_json::from_str(json).unwrap();
        assert!(params.proxy_endpoint.is_none());
    }

    // ── HTML cleaning (scraper-based) ─────────────────────────────────

    #[test]
    fn clean_html_removes_boilerplate_tags() {
        let html = r#"<body><nav>Menu</nav><header>Header</header><main>Content</main><footer>Footer</footer></body>"#;
        let cleaned = clean_html(html);
        assert!(cleaned.contains("Content"));
        assert!(!cleaned.contains("Menu"));
        assert!(!cleaned.contains("Header"));
        assert!(!cleaned.contains("Footer"));
    }

    #[test]
    fn clean_html_removes_noisy_classes_and_ids() {
        let html = r#"<div class="cookie-banner">cookies</div><aside id="sidebar">side</aside><div class="ad-banner">ad</div>"#;
        let cleaned = clean_html(html);
        assert!(!cleaned.contains("cookie-banner"));
        assert!(!cleaned.contains("sidebar"));
        assert!(!cleaned.contains("ad-banner"));
    }

    #[test]
    fn clean_html_keeps_root_when_it_matches_selector() {
        let html =
            r#"<html class="advert"><body><nav>Menu</nav><main>Content</main></body></html>"#;
        let cleaned = clean_html(html);
        assert!(cleaned.contains("Content"));
        assert!(!cleaned.contains("Menu"));
    }

    // ── Image content type detection ──────────────────────────────────

    #[test]
    fn is_image_detects_image_types() {
        assert!(is_image("image/png"));
        assert!(is_image("image/jpeg"));
        assert!(is_image("image/gif"));
        assert!(is_image("image/webp"));
        assert!(is_image("image/bmp"));
        assert!(is_image("image/tiff"));
        assert!(is_image("image/png; charset=utf-8"));
    }

    #[test]
    fn is_image_rejects_svg() {
        assert!(!is_image("image/svg+xml"));
        assert!(!is_image("image/svg+xml; charset=utf-8"));
    }

    #[test]
    fn is_image_rejects_non_image() {
        assert!(!is_image("text/html"));
        assert!(!is_image("video/mp4"));
        assert!(!is_image("application/pdf"));
        assert!(!is_image("application/octet-stream"));
    }

    // ── Video content type detection ──────────────────────────────────

    #[test]
    fn is_video_detects_video_types() {
        assert!(is_video("video/mp4"));
        assert!(is_video("video/webm"));
        assert!(is_video("video/quicktime"));
        assert!(is_video("video/x-msvideo"));
        assert!(is_video("video/mp4; codecs=avc1"));
    }

    #[test]
    fn is_video_rejects_non_video() {
        assert!(!is_video("text/html"));
        assert!(!is_video("image/png"));
        assert!(!is_video("application/pdf"));
        assert!(!is_video("audio/mpeg"));
    }

    // ── Magic byte validation ─────────────────────────────────────────

    #[test]
    fn magic_bytes_valid_png() {
        let png = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        assert!(validate_media_magic_bytes("image/png", &png));
    }

    #[test]
    fn magic_bytes_valid_jpeg() {
        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        assert!(validate_media_magic_bytes("image/jpeg", &jpeg));
    }

    #[test]
    fn magic_bytes_valid_gif() {
        assert!(validate_media_magic_bytes("image/gif", b"GIF89a\x01\x00"));
        assert!(validate_media_magic_bytes("image/gif", b"GIF87a\x01\x00"));
    }

    #[test]
    fn magic_bytes_valid_webp() {
        let mut webp = vec![0u8; 12];
        if let Some(head) = webp.get_mut(..4) {
            head.copy_from_slice(b"RIFF");
        }
        if let Some(tag) = webp.get_mut(8..12) {
            tag.copy_from_slice(b"WEBP");
        }
        assert!(validate_media_magic_bytes("image/webp", &webp));
    }

    #[test]
    fn magic_bytes_valid_mp4() {
        let mut mp4 = vec![0u8; 12];
        if let Some(tag) = mp4.get_mut(4..8) {
            tag.copy_from_slice(b"ftyp");
        }
        assert!(validate_media_magic_bytes("video/mp4", &mp4));
    }

    #[test]
    fn magic_bytes_valid_webm() {
        let webm = [0x1A, 0x45, 0xDF, 0xA3, 0x01, 0x00];
        assert!(validate_media_magic_bytes("video/webm", &webm));
    }

    #[test]
    fn magic_bytes_rejects_mismatch() {
        // HTML content masquerading as PNG
        assert!(!validate_media_magic_bytes("image/png", b"<html>"));
        // PNG bytes claimed as JPEG
        assert!(!validate_media_magic_bytes(
            "image/jpeg",
            &[0x89, 0x50, 0x4E, 0x47]
        ));
        // Empty body
        assert!(!validate_media_magic_bytes("image/png", &[]));
        // Text claimed as video
        assert!(!validate_media_magic_bytes("video/mp4", b"not video"));
    }

    #[test]
    fn magic_bytes_allows_unknown_subtypes() {
        // Unknown image/video subtypes should pass (fail-open)
        assert!(validate_media_magic_bytes("image/x-custom", b"anything"));
        assert!(validate_media_magic_bytes("video/x-custom", b"anything"));
    }

    // ── Media extension mapping ───────────────────────────────────────

    #[test]
    fn media_extension_maps_known_types() {
        assert_eq!(media_extension("image/png"), "png");
        assert_eq!(media_extension("image/jpeg"), "jpg");
        assert_eq!(media_extension("image/gif"), "gif");
        assert_eq!(media_extension("image/webp"), "webp");
        assert_eq!(media_extension("image/bmp"), "bmp");
        assert_eq!(media_extension("image/tiff"), "tiff");
        assert_eq!(media_extension("video/mp4"), "mp4");
        assert_eq!(media_extension("video/webm"), "webm");
        assert_eq!(media_extension("video/quicktime"), "mov");
        assert_eq!(media_extension("video/x-msvideo"), "avi");
    }

    #[test]
    fn media_extension_handles_params() {
        assert_eq!(media_extension("image/png; charset=utf-8"), "png");
        assert_eq!(media_extension("video/mp4; codecs=avc1"), "mp4");
    }

    #[test]
    fn media_extension_unknown_falls_back_to_bin() {
        assert_eq!(media_extension("image/x-custom"), "bin");
        assert_eq!(media_extension("video/x-custom"), "bin");
        assert_eq!(media_extension("application/octet-stream"), "bin");
    }

    #[tokio::test]
    async fn pr_c_web_fetch_disallowed_domain_blocked_before_remote_or_local() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use crate::implementations::web_search::UtilityAuthScheme;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let params = WebFetchParams {
            allowed_domains: Some(vec!["docs.rs".to_string()]),
            timeout_secs: Some(1),
            ..Default::default()
        };
        let route = WebFetchRemoteRoute {
            api_key: "goog-key".to_string(),
            base_url: format!("{}/v1beta", server.uri()),
            model: "gemini-3.8-flash".to_string(),
            api_backend: UtilityApiBackend::Interactions,
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: indexmap::IndexMap::new(),
        };
        let client = WebFetchClient::new_with_remote(&params, Some(route), None, None).unwrap();
        let out = client
            .fetch("https://10.0.0.5/secret", None, None, None)
            .await
            .expect("U7: disallowed domain returns DomainNotAllowed before SSRF/network");
        assert!(matches!(out, WebFetchOutput::DomainNotAllowed(_)));
    }

    #[test]
    fn pr_c_web_fetch_params_u6_never_carries_or_accepts_credentials() {
        let params = WebFetchParams::default();
        let val = serde_json::to_value(&params).unwrap();
        let obj = val.as_object().unwrap();
        for forbidden in ["api_key", "auth_scheme", "extra_headers", "remote_route"] {
            assert!(
                !obj.contains_key(forbidden),
                "U6: WebFetchParams must never serialize credential key '{forbidden}'"
            );
        }
        // deny_unknown_fields rejects credentials injected into persisted JSON
        let bad = serde_json::json!({ "api_key": "leaked-secret" });
        assert!(
            serde_json::from_value::<WebFetchParams>(bad).is_err(),
            "U6: WebFetchParams must reject unknown credential fields"
        );
    }

    #[tokio::test]
    async fn pr_c_web_fetch_ssrf_never_forwarded_to_google() {
        use crate::implementations::web_search::UtilityAuthScheme;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let params = WebFetchParams {
            allowed_domains: None,
            ..Default::default()
        };
        let route = WebFetchRemoteRoute {
            api_key: "goog-key".to_string(),
            base_url: format!("{}/v1beta", server.uri()),
            model: "gemini-3.8-flash".to_string(),
            api_backend: UtilityApiBackend::Interactions,
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: indexmap::IndexMap::new(),
        };
        let client = WebFetchClient::new_with_remote(&params, Some(route), None, None).unwrap();
        let err = client
            .fetch("https://10.0.0.5/internal", None, None, None)
            .await
            .unwrap_err();
        assert!(matches!(err, WebFetchError::SsrfBlocked { .. }));
    }

    #[tokio::test]
    async fn pr_c_web_fetch_localhost_with_allow_local_bypasses_google_and_uses_local() {
        use crate::implementations::web_search::UtilityAuthScheme;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let google_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&google_server)
            .await;

        let local_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/local-doc"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/html")
                    .set_body_string("<h1>Local Page</h1><p>Served directly.</p>"),
            )
            .expect(1)
            .mount(&local_server)
            .await;

        let params = WebFetchParams {
            allow_local: Some(true),
            ..Default::default()
        };
        let route = WebFetchRemoteRoute {
            api_key: "goog-key".to_string(),
            base_url: format!("{}/v1beta", google_server.uri()),
            model: "gemini-3.8-flash".to_string(),
            api_backend: UtilityApiBackend::Interactions,
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: indexmap::IndexMap::new(),
        };
        let client = WebFetchClient::new_with_remote(&params, Some(route), None, None).unwrap();
        let out = client
            .fetch(&format!("{}/local-doc", local_server.uri()), None, None, None)
            .await
            .expect("U9: localhost with allow_local fetches directly via local reqwest");
        match out {
            WebFetchOutput::Content(c) => {
                assert!(c.content.contains("Local Page"));
                assert!(c.content.contains("Served directly."));
            }
            other => panic!("expected Content, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn pr_c_web_fetch_proxy_endpoint_bypasses_google() {
        use crate::implementations::web_search::UtilityAuthScheme;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let google_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&google_server)
            .await;

        // Point proxy_endpoint at an unroutable local port; verifying 0 calls hit Google (U10).
        let params = WebFetchParams {
            proxy_endpoint: Some("http://127.0.0.1:1".to_string()),
            timeout_secs: Some(1),
            ..Default::default()
        };
        let route = WebFetchRemoteRoute {
            api_key: "goog-key".to_string(),
            base_url: format!("{}/v1beta", google_server.uri()),
            model: "gemini-3.8-flash".to_string(),
            api_backend: UtilityApiBackend::Interactions,
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: indexmap::IndexMap::new(),
        };
        let client = WebFetchClient::new_with_remote(&params, Some(route), None, None).unwrap();
        let _ = client
            .fetch("https://93.184.216.34/doc", None, None, None)
            .await;
        assert_eq!(google_server.received_requests().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn pr_c_web_fetch_public_url_routes_through_interactions_url_context_and_caches() {
        use crate::implementations::web_search::UtilityAuthScheme;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let google_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .and(header("x-goog-api-key", "goog-fetch-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "",
                "status": "completed",
                "steps": [
                    {
                        "type": "url_context_call",
                        "id": "ucc_1",
                        "arguments": { "urls": ["https://93.184.216.34/docs"] }
                    },
                    {
                        "type": "url_context_result",
                        "call_id": "ucc_1",
                        "result": [{ "url": "https://93.184.216.34/docs", "status": "success" }]
                    },
                    {
                        "type": "model_output",
                        "content": [{
                            "type": "text",
                            "text": "# Example Docs\n\nFetched via Interactions url_context."
                        }]
                    }
                ]
            })))
            .expect(1)
            .mount(&google_server)
            .await;

        let params = WebFetchParams {
            allowed_domains: Some(vec!["93.184.216.34".to_string()]),
            ..Default::default()
        };
        let route = WebFetchRemoteRoute {
            api_key: "goog-fetch-key".to_string(),
            base_url: format!("{}/v1beta", google_server.uri()),
            model: "gemini-4-argon".to_string(),
            api_backend: UtilityApiBackend::Interactions,
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: indexmap::IndexMap::new(),
        };
        let client = WebFetchClient::new_with_remote(&params, Some(route), None, None).unwrap();
        let out = client
            .fetch("https://93.184.216.34/docs", None, None, None)
            .await
            .expect("url_context fetch must succeed");
        match out {
            WebFetchOutput::Content(c) => {
                assert!(c.content.contains("Fetched via Interactions url_context."));
                assert_eq!(c.status_code, 200);
            }
            other => panic!("expected Content, got {other:?}"),
        }
        // Second fetch must hit FetchCache (expect(1) above enforces zero duplicate POSTs).
        let cached = client
            .fetch("https://93.184.216.34/docs", None, None, None)
            .await
            .expect("cache hit must succeed");
        assert!(matches!(cached, WebFetchOutput::Content(_)));

        let reqs = google_server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(
            !reqs[0].headers.contains_key("authorization"),
            "U4: x-goog-api-key must not leak Authorization: Bearer"
        );
        assert!(
            !reqs[0].headers.contains_key("api-revision"),
            "I2: must not send Api-Revision header"
        );
        let body: serde_json::Value = reqs[0].body_json().unwrap();
        assert_eq!(body["store"], serde_json::json!(false));
        assert!(body.get("previous_interaction_id").is_none());
        assert_eq!(body["model"], serde_json::json!("gemini-4-carbon"));
        assert_eq!(body["tools"], serde_json::json!([{"type": "url_context"}]));
    }

    #[tokio::test]
    async fn pr_c_web_fetch_explicit_generate_content_preserves_url_context_wire() {
        use crate::implementations::web_search::UtilityAuthScheme;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let google_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/models/gemini-3.8-flash:generateContent"))
            .and(header("x-goog-api-key", "goog-gc-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "candidates": [{
                    "content": { "parts": [{ "text": "Fetched via GenerateContent urlContext." }] },
                    "finishReason": "STOP",
                    "urlContextMetadata": {
                        "urlMetadata": [{
                            "retrievedUrl": "https://93.184.216.34/gc",
                            "urlRetrievalStatus": "URL_RETRIEVAL_STATUS_SUCCESS"
                        }]
                    }
                }]
            })))
            .expect(1)
            .mount(&google_server)
            .await;

        let route = WebFetchRemoteRoute {
            api_key: "goog-gc-key".to_string(),
            base_url: format!("{}/v1beta", google_server.uri()),
            model: "gemini-3.8-flash".to_string(),
            api_backend: UtilityApiBackend::GenerateContent,
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: indexmap::IndexMap::new(),
        };
        let client =
            WebFetchClient::new_with_remote(&WebFetchParams::default(), Some(route), None, None)
                .unwrap();
        let out = client
            .fetch("https://93.184.216.34/gc", None, None, None)
            .await
            .expect("explicit GenerateContent urlContext must succeed");
        match out {
            WebFetchOutput::Content(c) => {
                assert!(c.content.contains("Fetched via GenerateContent urlContext."));
            }
            other => panic!("expected Content, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn pr_c_web_fetch_401_emits_tool_consumer_web_fetch_attribution_without_fallback() {
        use crate::implementations::web_search::UtilityAuthScheme;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        #[derive(Default, Debug)]
        struct Capture401(std::sync::Mutex<Vec<(ToolConsumer, Option<String>)>>);
        impl crate::attribution::Auth401AttributionCallback for Capture401 {
            fn record_401(&self, consumer: ToolConsumer, sent_bearer_suffix: Option<&str>) {
                self.0
                    .lock()
                    .unwrap()
                    .push((consumer, sent_bearer_suffix.map(str::to_owned)));
            }
        }

        let google_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .respond_with(ResponseTemplate::new(401).set_body_string("invalid key"))
            .expect(1)
            .mount(&google_server)
            .await;

        let cb = Arc::new(Capture401::default());
        let route = WebFetchRemoteRoute {
            api_key: "bad-web-fetch-key-999999".to_string(),
            base_url: format!("{}/v1beta", google_server.uri()),
            model: "gemini-3.8-flash".to_string(),
            api_backend: UtilityApiBackend::Interactions,
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: indexmap::IndexMap::new(),
        };
        let client = WebFetchClient::new_with_remote(
            &WebFetchParams::default(),
            Some(route),
            None,
            Some(cb.clone()),
        )
        .unwrap();
        let err = client
            .fetch("https://93.184.216.34/protected", None, None, None)
            .await
            .unwrap_err();
        assert!(matches!(err, WebFetchError::Unauthorized { .. }));
        let calls = cb.0.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, ToolConsumer::WebFetch);
        assert!(calls[0].1.is_some());
    }

    #[tokio::test]
    async fn pr_c_web_fetch_paywall_falls_back_to_local_reqwest_htmd() {
        use crate::implementations::web_search::UtilityAuthScheme;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let google_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "",
                "status": "completed",
                "steps": [
                    {
                        "type": "url_context_result",
                        "call_id": "ucc_1",
                        "result": [{ "url": "http://example.invalid/article", "status": "paywall" }]
                    },
                    {
                        "type": "model_output",
                        "content": [{ "type": "text", "text": "Could not access paywalled page." }]
                    }
                ]
            })))
            .expect(1)
            .mount(&google_server)
            .await;

        let local_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/article"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/html")
                    .set_body_string("<h1>Fallback Article</h1><p>Recovered locally.</p>"),
            )
            .expect(1)
            .mount(&local_server)
            .await;

        let params = WebFetchParams {
            allow_local: Some(true),
            ..Default::default()
        };
        let route = WebFetchRemoteRoute {
            api_key: "goog-key".to_string(),
            base_url: format!("{}/v1beta", google_server.uri()),
            model: "gemini-3.8-flash".to_string(),
            api_backend: UtilityApiBackend::Interactions,
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: indexmap::IndexMap::new(),
        };
        let client = WebFetchClient::new_with_remote(&params, Some(route), None, None).unwrap();
        let target_url = Url::parse(&format!("{}/article", local_server.uri())).unwrap();
        let target_str = target_url.to_string();
        // Exercise fetch_classified with FetchUrlClass::Public so Google url_context runs first,
        // returns "paywall", and cleanly falls back to local reqwest+htmd against local_server (U11).
        let out = client
            .fetch_classified(&target_url, &target_str, FetchUrlClass::Public, None, None, None)
            .await
            .expect("U11: paywall must fall back to local reqwest+htmd");
        match out {
            WebFetchOutput::Content(c) => {
                assert!(c.content.contains("Fallback Article"));
                assert!(c.content.contains("Recovered locally."));
            }
            other => panic!("expected Content, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn pr_c_r2_b1_web_fetch_x_goog_api_key_never_clobbered_by_session_provider() {
        use crate::implementations::web_search::UtilityAuthScheme;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        struct SessionSecretProvider;
        impl crate::types::api_key_provider::ApiKeyProvider for SessionSecretProvider {
            fn current_api_key(&self) -> Option<String> {
                Some("xai-session-secret".to_string())
            }
        }
        let google_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .and(header("x-goog-api-key", "google-api-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "inter_b1_wf",
                "status": "completed",
                "steps": [
                    {
                        "type": "url_context_result",
                        "call_id": "ucc_b1",
                        "result": [{"url": "https://example.invalid/docs", "status": "success"}]
                    },
                    {
                        "type": "model_output",
                        "content": [{"type": "text", "text": "Fetched cleanly with google-api-key"}]
                    }
                ]
            })))
            .expect(1)
            .mount(&google_server)
            .await;

        let params = WebFetchParams::default();
        let route = WebFetchRemoteRoute {
            api_key: "google-api-key".to_string(),
            base_url: format!("{}/v1beta", google_server.uri()),
            model: "gemini-3.8-flash".to_string(),
            api_backend: UtilityApiBackend::Interactions,
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: indexmap::IndexMap::new(),
        };
        let client = WebFetchClient::new_with_remote(
            &params,
            Some(route),
            Some(std::sync::Arc::new(SessionSecretProvider)),
            None,
        )
        .unwrap();
        let url = Url::parse("https://example.invalid/docs").unwrap();
        let out = client
            .fetch_classified(
                &url,
                "https://example.invalid/docs",
                FetchUrlClass::Public,
                None,
                None,
                None,
            )
            .await
            .expect("B1: x-goog-api-key must not be clobbered by session provider");
        match out {
            WebFetchOutput::Content(c) => {
                assert!(c.content.contains("Fetched cleanly with google-api-key"));
            }
            other => panic!("expected Content, got {other:?}"),
        }
        let requests = google_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]
                .headers
                .get("x-goog-api-key")
                .and_then(|v| v.to_str().ok()),
            Some("google-api-key")
        );
        assert!(
            requests[0].headers.get("authorization").is_none(),
            "B1: Authorization must not be sent on XGoogApiKey route"
        );
    }

    #[tokio::test]
    async fn pr_c_r2_b1_web_fetch_byok_bearer_never_clobbered_by_session_provider() {
        use crate::implementations::web_search::UtilityAuthScheme;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        struct SessionSecretProvider;
        impl crate::types::api_key_provider::ApiKeyProvider for SessionSecretProvider {
            fn current_api_key(&self) -> Option<String> {
                Some("xai-session-secret".to_string())
            }
        }
        let google_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .and(header("authorization", "Bearer vertex-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "inter_b1_byok_wf",
                "status": "completed",
                "steps": [
                    {
                        "type": "url_context_result",
                        "call_id": "ucc_byok",
                        "result": [{"url": "https://example.invalid/byok", "status": "success"}]
                    },
                    {
                        "type": "model_output",
                        "content": [{"type": "text", "text": "Fetched cleanly with vertex-tok"}]
                    }
                ]
            })))
            .expect(1)
            .mount(&google_server)
            .await;

        let params = WebFetchParams::default();
        let route = WebFetchRemoteRoute {
            api_key: "vertex-tok".to_string(),
            base_url: format!("{}/v1beta", google_server.uri()),
            model: "gemini-3.8-flash".to_string(),
            api_backend: UtilityApiBackend::Interactions,
            auth_scheme: UtilityAuthScheme::Bearer,
            use_session_provider: false,
            extra_headers: indexmap::IndexMap::new(),
        };
        let client = WebFetchClient::new_with_remote(
            &params,
            Some(route),
            Some(std::sync::Arc::new(SessionSecretProvider)),
            None,
        )
        .unwrap();
        let url = Url::parse("https://example.invalid/byok").unwrap();
        let out = client
            .fetch_classified(
                &url,
                "https://example.invalid/byok",
                FetchUrlClass::Public,
                None,
                None,
                None,
            )
            .await
            .expect("B1: BYOK Bearer must not be clobbered by session provider");
        match out {
            WebFetchOutput::Content(c) => {
                assert!(c.content.contains("Fetched cleanly with vertex-tok"));
            }
            other => panic!("expected Content, got {other:?}"),
        }
        let requests = google_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Bearer vertex-tok")
        );
    }

    #[test]
    fn pr_c_r2_n1_web_fetch_remote_route_debug_redacts_api_key() {
        use crate::implementations::web_search::UtilityAuthScheme;
        let route = WebFetchRemoteRoute {
            api_key: "super-secret-google-key-987654".to_string(),
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
            model: "gemini-3.8-flash".to_string(),
            api_backend: UtilityApiBackend::Interactions,
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: indexmap::IndexMap::new(),
        };
        let rendered = format!("{route:?}");
        assert!(rendered.contains("***REDACTED***"), "got: {rendered}");
        assert!(
            !rendered.contains("super-secret-google-key-987654"),
            "apex N1: Debug output must never leak api_key: {rendered}"
        );
    }

    // ── Kernel #9 (`decide_web_fetch_route` + `decide_web_fetch_fallback`) ──
    // Enforces U7-U12 (`GeminiUtilityRouting.tla`) and kills >= 7 planted mutants.

    fn assert_kernel_9_invariants(
        route_fn: fn(bool, FetchUrlClass, bool, bool, bool) -> WebFetchRoute,
        fallback_fn: fn(RemoteFetchOutcome) -> WebFetchFallback,
    ) -> Result<(), &'static str> {
        let classes = [
            FetchUrlClass::Public,
            FetchUrlClass::Localhost,
            FetchUrlClass::PrivateSsrf,
        ];
        for &domain_allowed in &[false, true] {
            for &url_class in &classes {
                for &allow_local in &[false, true] {
                    for &has_proxy in &[false, true] {
                        for &has_remote in &[false, true] {
                            let route = route_fn(
                                domain_allowed,
                                url_class,
                                allow_local,
                                has_proxy,
                                has_remote,
                            );
                            // U7: Disallowed domain never reaches Google or local reqwest
                            if !domain_allowed && route != WebFetchRoute::DenyDomain {
                                return Err("U7 violated: disallowed domain not denied");
                            }
                            if !domain_allowed {
                                continue;
                            }
                            // U8: PrivateSsrf never reaches Google or local reqwest
                            if url_class == FetchUrlClass::PrivateSsrf
                                && route != WebFetchRoute::BlockSsrf
                            {
                                return Err("U8 violated: PrivateSsrf not blocked");
                            }
                            // U9: Localhost never reaches Google (BlockSsrf if !allow_local, LocalReqwest if allow_local)
                            if url_class == FetchUrlClass::Localhost {
                                if route == WebFetchRoute::GoogleUrlContext {
                                    return Err("U9 violated: Localhost routed to Google");
                                }
                                let expected = if allow_local {
                                    WebFetchRoute::LocalReqwest
                                } else {
                                    WebFetchRoute::BlockSsrf
                                };
                                if route != expected {
                                    return Err("U9 violated: Localhost allow_local mismatch");
                                }
                            }
                            // U10: Configured proxy bypasses Google and uses LocalReqwest
                            if url_class == FetchUrlClass::Public && has_proxy {
                                if route != WebFetchRoute::LocalReqwest {
                                    return Err("U10 violated: proxy bypassed to Google");
                                }
                            }
                            // Remote absent uses LocalReqwest
                            if url_class == FetchUrlClass::Public
                                && !has_proxy
                                && !has_remote
                                && route != WebFetchRoute::LocalReqwest
                            {
                                return Err("no remote_route did not select LocalReqwest");
                            }
                            // Public + allowed + remote + no proxy uses GoogleUrlContext
                            if url_class == FetchUrlClass::Public
                                && !has_proxy
                                && has_remote
                                && route != WebFetchRoute::GoogleUrlContext
                            {
                                return Err("public allowed URL with remote did not select GoogleUrlContext");
                            }
                        }
                    }
                }
            }
        }
        // U11: Paywall/binary/unsupported & transport fall back cleanly to local
        if fallback_fn(RemoteFetchOutcome::PaywallOrBinaryOrUnsupported)
            != WebFetchFallback::FallbackToLocal
        {
            return Err("U11 violated: paywall/binary did not fall back to local");
        }
        if fallback_fn(RemoteFetchOutcome::TransportOrServerError)
            != WebFetchFallback::FallbackToLocal
        {
            return Err("U11 violated: transport error did not fall back to local");
        }
        if fallback_fn(RemoteFetchOutcome::Ok) != WebFetchFallback::ReturnRemoteContent {
            return Err("Ok remote fetch did not return remote content");
        }
        // U12: 401 fails unauthorized with WebFetch attribution (never swallows or falls back)
        if fallback_fn(RemoteFetchOutcome::Unauthorized401)
            != (WebFetchFallback::FailUnauthorized401 {
                attribute_web_fetch: true,
            })
        {
            return Err("U12 violated: 401 did not fail with WebFetch attribution");
        }
        Ok(())
    }

    #[test]
    fn kernel_9_web_fetch_route_and_fallback_satisfy_u7_through_u12() {
        assert_kernel_9_invariants(decide_web_fetch_route, decide_web_fetch_fallback)
            .expect("Kernel #9 must satisfy U7-U12 exhaustively");
    }

    #[test]
    fn kernel_9_kills_seven_mutants() {
        // Mutant 1 (GUR_m_wf_disallowed): allow denied domain through to Google/local -> violates U7
        fn mut_disallowed_domain(
            _domain_allowed: bool,
            url_class: FetchUrlClass,
            allow_local: bool,
            has_proxy: bool,
            has_remote: bool,
        ) -> WebFetchRoute {
            decide_web_fetch_route(true, url_class, allow_local, has_proxy, has_remote)
        }
        assert!(
            assert_kernel_9_invariants(mut_disallowed_domain, decide_web_fetch_fallback).is_err(),
            "Mutant 1 (wf_disallowed_domain_fetched) must be killed"
        );

        // Mutant 2 (GUR_m_wf_ssrf_google): forward PrivateSsrf to Google -> violates U8
        fn mut_ssrf_to_google(
            domain_allowed: bool,
            url_class: FetchUrlClass,
            allow_local: bool,
            has_proxy: bool,
            has_remote: bool,
        ) -> WebFetchRoute {
            if domain_allowed && url_class == FetchUrlClass::PrivateSsrf && has_remote {
                return WebFetchRoute::GoogleUrlContext;
            }
            decide_web_fetch_route(domain_allowed, url_class, allow_local, has_proxy, has_remote)
        }
        assert!(
            assert_kernel_9_invariants(mut_ssrf_to_google, decide_web_fetch_fallback).is_err(),
            "Mutant 2 (wf_ssrf_forwarded_to_google) must be killed"
        );

        // Mutant 3 (GUR_m_wf_local_google): send Localhost to Google when allow_local=true -> violates U9
        fn mut_localhost_to_google(
            domain_allowed: bool,
            url_class: FetchUrlClass,
            allow_local: bool,
            has_proxy: bool,
            has_remote: bool,
        ) -> WebFetchRoute {
            if domain_allowed
                && url_class == FetchUrlClass::Localhost
                && allow_local
                && has_remote
            {
                return WebFetchRoute::GoogleUrlContext;
            }
            decide_web_fetch_route(domain_allowed, url_class, allow_local, has_proxy, has_remote)
        }
        assert!(
            assert_kernel_9_invariants(mut_localhost_to_google, decide_web_fetch_fallback).is_err(),
            "Mutant 3 (wf_localhost_to_google) must be killed"
        );

        // Mutant 4 (GUR_m_wf_proxy_bypass): bypass configured proxy_endpoint to Google -> violates U10
        fn mut_proxy_bypass(
            domain_allowed: bool,
            url_class: FetchUrlClass,
            allow_local: bool,
            _has_proxy: bool,
            has_remote: bool,
        ) -> WebFetchRoute {
            decide_web_fetch_route(domain_allowed, url_class, allow_local, false, has_remote)
        }
        assert!(
            assert_kernel_9_invariants(mut_proxy_bypass, decide_web_fetch_fallback).is_err(),
            "Mutant 4 (wf_proxy_bypassed_to_google) must be killed"
        );

        // Mutant 5 (GUR_m_wf_no_fallback): skip local fallback on paywall/binary -> violates U11
        fn mut_no_fallback_on_paywall(outcome: RemoteFetchOutcome) -> WebFetchFallback {
            if outcome == RemoteFetchOutcome::PaywallOrBinaryOrUnsupported {
                return WebFetchFallback::ReturnRemoteContent;
            }
            decide_web_fetch_fallback(outcome)
        }
        assert!(
            assert_kernel_9_invariants(decide_web_fetch_route, mut_no_fallback_on_paywall).is_err(),
            "Mutant 5 (wf_no_fallback_on_paywall_binary) must be killed"
        );

        // Mutant 6 (GUR_m_wf_swallow_401): 401 without ToolConsumer::WebFetch attribution -> violates U12
        fn mut_swallow_401_attr(outcome: RemoteFetchOutcome) -> WebFetchFallback {
            if outcome == RemoteFetchOutcome::Unauthorized401 {
                return WebFetchFallback::FailUnauthorized401 {
                    attribute_web_fetch: false,
                };
            }
            decide_web_fetch_fallback(outcome)
        }
        assert!(
            assert_kernel_9_invariants(decide_web_fetch_route, mut_swallow_401_attr).is_err(),
            "Mutant 6 (wf_swallow_401_no_attr) must be killed"
        );

        // Mutant 7: silently fall back to local on 401 instead of surfacing auth_401 -> violates U12
        fn mut_fallback_on_401(outcome: RemoteFetchOutcome) -> WebFetchFallback {
            if outcome == RemoteFetchOutcome::Unauthorized401 {
                return WebFetchFallback::FallbackToLocal;
            }
            decide_web_fetch_fallback(outcome)
        }
        assert!(
            assert_kernel_9_invariants(decide_web_fetch_route, mut_fallback_on_401).is_err(),
            "Mutant 7 (wf_fallback_on_401) must be killed"
        );
    }
}
