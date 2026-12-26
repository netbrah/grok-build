use std::time::Duration;

use super::gemini::{
    self, GROUNDING_RETRY_INSTRUCTION, GeminiToolKind, GeminiUtilityRequest, GeminiUtilityResult,
    GroundingChunk,
};
use super::types::{UtilityApiBackend, UtilityAuthScheme, WebSearchConfig};
use crate::attribution::{SharedAttributionCallback, ToolConsumer};
use crate::implementations::grok_build::web_fetch::domain::normalize_domain;
use crate::types::SharedApiKeyProvider;
use async_openai::types::responses as rs;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};

/// Wire protocol selected for a `web_search` call (Kernel #8, `GeminiUtilityRouting.tla`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSearchWire {
    /// Non-Gemini model pin: legacy `/responses` wire byte-identical (`U1`).
    LegacyResponses,
    /// Gemini model pin on `/v1beta/interactions` `{"type":"google_search"}` (`U2`).
    GeminiInteractions,
    /// Gemini model pin explicitly configured for `:generateContent` (`U3`).
    GeminiGenerateContent,
}

/// Pure routing decision output for Kernel #8 (`U1`–`U4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebSearchRoute {
    pub wire: WebSearchWire,
    pub auth_scheme: UtilityAuthScheme,
}

/// Grounding outcome decision for Kernel #8 (`U5` `NoUngroundedFalseGreen`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSearchGroundingOutcome {
    ReturnResults,
    NoResults,
}

/// Pure Kernel #8 (`U1`, `U2`, `U3`, `U4` in `GeminiUtilityRouting.tla`):
/// Decide the wire protocol and authentication header scheme for a `web_search` call.
///
/// - Non-Gemini models ALWAYS stay on `LegacyResponses` (`U1`).
/// - Gemini models explicitly configured with `ApiBackend::GenerateContent` stay on
///   `GeminiGenerateContent` (`U3`).
/// - All other Gemini configurations (explicit `Interactions`, `None` default, or legacy
///   fallback) route to `GeminiInteractions` (`U2`).
/// - `auth_scheme` is preserved strictly without forcing `Bearer` on `XGoogApiKey` (`U4`).
pub fn resolve_web_search_route(
    is_gemini: bool,
    cfg_backend: Option<UtilityApiBackend>,
    auth_scheme: UtilityAuthScheme,
) -> WebSearchRoute {
    let wire = if !is_gemini {
        WebSearchWire::LegacyResponses
    } else if cfg_backend == Some(UtilityApiBackend::GenerateContent) {
        WebSearchWire::GeminiGenerateContent
    } else {
        WebSearchWire::GeminiInteractions
    };
    WebSearchRoute { wire, auth_scheme }
}

/// Pure Kernel #8b (`U5` `NoUngroundedFalseGreen` in `GeminiUtilityRouting.tla`):
/// Decide whether a Gemini `web_search` turn may return search results or must fail
/// closed to `"No search results found."` when neither attempt produced grounded results.
pub fn decide_web_search_grounding_outcome(
    first_grounded: bool,
    first_max_tokens: bool,
    retry_grounded: bool,
    retry_has_text: bool,
) -> WebSearchGroundingOutcome {
    if (first_grounded && !first_max_tokens) || (retry_grounded && retry_has_text) {
        WebSearchGroundingOutcome::ReturnResults
    } else {
        WebSearchGroundingOutcome::NoResults
    }
}

/// Insert the scheme-appropriate authentication header into `headers` (`U4`).
pub(crate) fn insert_utility_auth_header(
    headers: &mut HeaderMap,
    auth_scheme: UtilityAuthScheme,
    api_key: &str,
) -> Result<(), reqwest::header::InvalidHeaderValue> {
    match auth_scheme.key_header_name() {
        Some(name) => {
            headers.insert(HeaderName::from_static(name), HeaderValue::from_str(api_key)?);
        }
        None => {
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {api_key}"))?,
            );
        }
    }
    Ok(())
}

/// Apply the scheme-appropriate per-request authentication header onto a `RequestBuilder` (`U4`).
pub(crate) fn apply_utility_auth_header(
    req: reqwest::RequestBuilder,
    auth_scheme: UtilityAuthScheme,
    api_key: &str,
) -> reqwest::RequestBuilder {
    match auth_scheme.key_header_name() {
        Some(name) => req.header(HeaderName::from_static(name), api_key),
        None => req.header(AUTHORIZATION, format!("Bearer {api_key}")),
    }
}

/// A minimal, purpose-built HTTP client for calling the Responses API
/// with web search capability.
#[derive(Clone)]
pub struct WebSearchClient {
    http: reqwest::Client,
    api_key: String,
    base_url: String,
    model: String,
    api_backend: Option<UtilityApiBackend>,
    auth_scheme: UtilityAuthScheme,
    use_session_provider: bool,
    /// Authoritative domain allowlist from `[toolset.web_search] allowed_domains`. When set it
    /// governs the search and the model's per-call `allowed_domains` is ignored (see
    /// [`Self::resolve_filters`]). Mutually exclusive with `default_excluded_domains`.
    default_allowed_domains: Option<Vec<String>>,
    /// Authoritative domain blocklist from `[toolset.web_search] excluded_domains`.
    /// The model cannot un-set it by naming a blocked domain in its own
    /// `allowed_domains`. Mutually exclusive with `default_allowed_domains`.
    default_excluded_domains: Option<Vec<String>>,
    api_key_provider: Option<SharedApiKeyProvider>,
    /// Optional 401-attribution hook. Callers can wire this so a 401
    /// from the Responses API emits an `auth_401_attribution` event
    /// with `consumer == "WebSearch"`.
    attribution_callback: Option<SharedAttributionCallback>,
    /// Per-attempt total timeout for the native generateContent wire
    /// (SDD §4.1, cf M6); production default is
    /// `gemini::ATTEMPT_TIMEOUT_SECS` (60 s). Tests shorten it.
    gemini_attempt_timeout: Duration,
    /// Dedicated client for the native generateContent wire, mirroring the
    /// web_fetch pattern: the same corp-CA builder and default headers as the
    /// shared client plus a 10 s connect timeout. reqwest has no
    /// per-request `connect_timeout`, so it rides on this client; the total
    /// per-attempt timeout is applied per request on top of it. The shared
    /// `http` client stays unbounded for legacy-wire parity.
    gemini_http: reqwest::Client,
}
impl WebSearchClient {
    /// Create a new web search client from `WebSearchConfig::Enabled`.
    ///
    /// Returns `Err` if the config is `Disabled` or if header values are invalid.
    pub fn new(
        config: &WebSearchConfig,
        api_key_provider: Option<SharedApiKeyProvider>,
    ) -> Result<Self, xai_tool_runtime::ToolError> {
        let WebSearchConfig::Enabled {
            api_key,
            base_url,
            model,
            api_backend,
            auth_scheme,
            use_session_provider,
            extra_headers,
            alpha_test_key,
            allowed_domains,
            excluded_domains,
        } = config
        else {
            return Err(xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                "Cannot create WebSearchClient from disabled config".to_string(),
            ));
        };
        let provider =
            xai_grok_shell_base::provider::ProviderConfig::utility(base_url, *use_session_provider);
        if *use_session_provider
            && (!provider.allows_session(base_url) || *auth_scheme != UtilityAuthScheme::Bearer)
        {
            return Err(xai_tool_runtime::ToolError::invalid_arguments(
                "untrusted web search session destination",
            ));
        }
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        insert_utility_auth_header(&mut headers, *auth_scheme, api_key).map_err(|e| {
            xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                format!("Invalid API key for header: {e}"),
            )
        })?;
        for (key, value) in extra_headers
            .iter()
            .filter(|(key, _)| provider.permits_header(key, base_url))
        {
            let header_name = HeaderName::from_bytes(key.as_bytes()).map_err(|e| {
                xai_tool_runtime::ToolError::execution(
                    xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                    format!("Invalid header name '{key}': {e}"),
                )
            })?;
            let header_value = HeaderValue::from_str(value).map_err(|e| {
                xai_tool_runtime::ToolError::execution(
                    xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                    format!("Invalid header value for '{key}': {e}"),
                )
            })?;
            headers.insert(header_name, header_value);
        }
        let _ = alpha_test_key;
        let key = crate::util::shared_http::cache_key("web_search", &headers);
        let http = crate::util::shared_http::cached_client(key, || {
            xai_grok_extra_ca::build_reqwest_client(|builder| {
                builder
                    .redirect(reqwest::redirect::Policy::none())
                    .default_headers(headers.clone())
            })
        })
        .map_err(|e| {
            xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                format!("Failed to build HTTP client: {e}"),
            )
        })?;
        let gemini_http = xai_grok_extra_ca::build_reqwest_client(|builder| {
            builder
                .redirect(reqwest::redirect::Policy::none())
                .default_headers(headers.clone())
                .connect_timeout(Duration::from_secs(gemini::CONNECT_TIMEOUT_SECS))
        })
        .map_err(|e| {
            xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                format!("Failed to build Gemini HTTP client: {e}"),
            )
        })?;
        Ok(Self {
            http,
            gemini_http,
            api_key: api_key.clone(),
            base_url: base_url.clone(),
            model: model.clone(),
            api_backend: *api_backend,
            auth_scheme: *auth_scheme,
            use_session_provider: *use_session_provider,
            default_allowed_domains: allowed_domains.clone(),
            default_excluded_domains: excluded_domains.clone(),
            api_key_provider,
            attribution_callback: None,
            gemini_attempt_timeout: Duration::from_secs(gemini::ATTEMPT_TIMEOUT_SECS),
        })
    }
    /// Resolve the effective domain filters for a request. This is required for `excluded_domains` to be a real block. Otherwise the model could
    /// bypass the user's blocklist simply by naming the blocked domain in its own `allowed_domains`. Only when no config policy is set does the
    /// model's per-call allowlist apply. The two lists are mutually exclusive, so at most one of the returned options is `Some`.
    fn resolve_filters(
        &self,
        model_allowed: Option<Vec<String>>,
    ) -> (Option<Vec<String>>, Option<Vec<String>>) {
        if let Some(allowed) = self
            .default_allowed_domains
            .clone()
            .filter(|d| !d.is_empty())
        {
            return (Some(allowed), None);
        }
        if let Some(excluded) = self
            .default_excluded_domains
            .clone()
            .filter(|d| !d.is_empty())
        {
            return (None, Some(excluded));
        }
        (model_allowed.filter(|d| !d.is_empty()), None)
    }
    /// Build the serialized `/responses` request body for a single web search. The request always
    /// carries exactly one tool (`web_search`) at index 0.
    fn build_request_json(
        &self,
        query: &str,
        allowed_domains: Option<Vec<String>>,
        excluded_domains: Option<Vec<String>>,
    ) -> Result<serde_json::Value, xai_tool_runtime::ToolError> {
        let err = |msg: String| {
            xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                msg,
            )
        };
        let web_search = rs::WebSearchToolArgs::default()
            .filters(rs::WebSearchToolFilters { allowed_domains })
            .build()
            .map_err(|e| err(format!("Failed to build web search tool: {e}")))?;
        let request = rs::CreateResponseArgs::default()
            .model(self.model.clone())
            .input(query.to_string())
            .tools(vec![rs::Tool::WebSearch(web_search)])
            .store(false)
            .temperature(0.1)
            .top_p(0.95)
            .max_output_tokens(8192u32)
            .build()
            .map_err(|e| err(format!("Failed to build request: {e}")))?;
        let mut body = serde_json::to_value(&request)
            .map_err(|e| err(format!("Failed to serialize request: {e}")))?;
        if let Some(excluded) = excluded_domains.filter(|d| !d.is_empty()) {
            let tool = body
                .get_mut("tools")
                .and_then(|t| t.as_array_mut())
                .and_then(|arr| arr.first_mut())
                .and_then(|t| t.as_object_mut());
            if let Some(tool) = tool {
                let filters = tool
                    .entry("filters")
                    .or_insert_with(|| serde_json::json!({}));
                if let Some(obj) = filters.as_object_mut() {
                    obj.insert("excluded_domains".to_owned(), serde_json::json!(excluded));
                }
            }
        }
        Ok(body)
    }
    /// Wire a 401-attribution callback into this client. Idempotent;
    /// safe to call before or after the first request.
    pub fn with_attribution_callback(
        mut self,
        callback: Option<SharedAttributionCallback>,
    ) -> Self {
        self.attribution_callback = callback;
        self
    }
    async fn current_bearer(&self) -> Option<String> {
        if self.auth_scheme != UtilityAuthScheme::Bearer || !self.use_session_provider {
            return None;
        }
        crate::types::api_key_provider::resolve_bearer(self.api_key_provider.as_ref()).await
    }
    fn effective_key_for_401<'a>(&'a self, sent_key: Option<&'a str>) -> Option<&'a str> {
        sent_key.or_else(|| (!self.api_key.is_empty()).then_some(self.api_key.as_str()))
    }
    fn record_401_attribution(&self, sent_bearer: Option<&str>) {
        crate::attribution::emit_401(
            self.attribution_callback.as_ref(),
            ToolConsumer::WebSearch,
            sent_bearer,
        );
    }
    /// D4: derived wire selection — gemini-prefixed model pins take the native
    /// generateContent wire; everything else stays on the legacy `/responses`
    /// wire byte-identical (G3). Lowercase FIRST: the proxy lowercases the model
    /// before its `startswith('gemini')` test (llm-proxy tool.py:39-42), so a
    /// case-sensitive check would disagree with the proxy on mixed-case pins.
    fn is_gemini_wire(&self) -> bool {
        self.model.to_ascii_lowercase().starts_with("gemini")
    }
    /// D1/D2/D3 + PR-C (`U2`-`U5`): the Gemini-native side-call wire (`/v1beta/interactions`
    /// default or explicit `:generateContent`), applying the single §4.3 no-grounding retry
    /// and post-filtering grounding chunks per D7.
    async fn search_gemini(
        &self,
        query: &str,
        model_allowed: Option<Vec<String>>,
        route: WebSearchRoute,
    ) -> Result<(String, Vec<GroundingChunk>), xai_tool_runtime::ToolError> {
        let first = self.gemini_attempt(query, None, route).await?;
        let first_max_tokens = first.finish_reason == "MAX_TOKENS";
        let result = match decide_web_search_grounding_outcome(
            first.grounded(),
            first_max_tokens,
            false,
            false,
        ) {
            WebSearchGroundingOutcome::ReturnResults => first,
            WebSearchGroundingOutcome::NoResults => {
                // §4.3: exactly ONE retry, forcing the search tool (R3 mitigation).
                let retried = self
                    .gemini_attempt(query, Some(GROUNDING_RETRY_INSTRUCTION), route)
                    .await?;
                match decide_web_search_grounding_outcome(
                    false,
                    first_max_tokens,
                    retried.grounded(),
                    !retried.text.is_empty(),
                ) {
                    WebSearchGroundingOutcome::ReturnResults => retried,
                    WebSearchGroundingOutcome::NoResults => {
                        // Never return success on an ungrounded search (U5 / R2 / P4 trap).
                        return Ok(("No search results found.".to_string(), Vec::new()));
                    }
                }
            }
        };
        let (allowed, excluded) = self.resolve_filters(model_allowed);
        Ok((
            result.text,
            filter_grounding_chunks(result.chunks, (allowed, excluded)),
        ))
    }
    /// One Gemini utility attempt (`/v1beta/interactions` or explicit `:generateContent`):
    /// builds the request, POSTs it with per-attempt timeouts (cf M6) and the resolved
    /// [`UtilityAuthScheme`] (`U4`), and parses the response.
    /// Transport errors, 5xx, 401 (-> attribution), and unparseable 200 bodies
    /// are `Err`; callers retry only per §4.3, never on these.
    async fn gemini_attempt(
        &self,
        query: &str,
        system_instruction: Option<&str>,
        route: WebSearchRoute,
    ) -> Result<GeminiUtilityResult, xai_tool_runtime::ToolError> {
        let err = |msg: String| {
            xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                msg,
            )
        };
        let request =
            GeminiUtilityRequest::new(self.model.as_str(), query, GeminiToolKind::GoogleSearch);
        let request = match system_instruction {
            Some(instruction) => request.system_instruction(instruction),
            None => request,
        };
        let (wire_label, url, body) = match route.wire {
            WebSearchWire::GeminiInteractions => (
                "interactions",
                gemini::interactions_url(&self.base_url),
                request.interactions_body(),
            ),
            WebSearchWire::GeminiGenerateContent | WebSearchWire::LegacyResponses => (
                "generateContent",
                format!("{}{}", gemini::url_root(&self.base_url), request.path()),
                request.body(),
            ),
        };
        let sent_key = self.current_bearer().await;
        let mut req = self
            .gemini_http
            .post(&url)
            .json(&body)
            .timeout(self.gemini_attempt_timeout);
        if let Some(ref key) = sent_key {
            req = apply_utility_auth_header(req, route.auth_scheme, key);
        }
        let response = req
            .send()
            .await
            .map_err(|e| err(format!("{wire_label} request failed: {e}")))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            self.record_401_attribution(self.effective_key_for_401(sent_key.as_deref()));
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Failed to read error body".to_string());
            return Err(xai_tool_runtime::ToolError::unauthorized(format!(
                "{wire_label} returned 401 Unauthorized: {body}"
            ))
            .with_details(serde_json::json!({
                "tool_id": "web_search",
                "status": 401,
            })));
        }
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Failed to read error body".to_string());
            return Err(err(format!("{wire_label} returned {status}: {body}")));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| err(format!("Failed to read {wire_label} body: {e}")))?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|e| err(format!("Failed to parse {wire_label} body: {e}")))?;
        let parsed = match route.wire {
            WebSearchWire::GeminiInteractions => GeminiUtilityResult::parse_interactions(&value),
            WebSearchWire::GeminiGenerateContent | WebSearchWire::LegacyResponses => {
                GeminiUtilityResult::parse(&value)
            }
        };
        parsed.ok_or_else(|| {
            let head = String::from_utf8_lossy(bytes.get(..512).unwrap_or(bytes.as_ref()));
            err(format!(
                "{wire_label} returned 200 but the body is not a successful search (head: {head})"
            ))
        })
    }
    /// Perform a web search query using the resolved utility route. Returns `(content, citations)`
    /// where content is the assistant's text and citations are unique URLs found in the response
    /// annotations.
    pub async fn search(
        &self,
        query: &str,
        allowed_domains: Option<Vec<String>>,
    ) -> Result<(String, Vec<String>), xai_tool_runtime::ToolError> {
        let route =
            resolve_web_search_route(self.is_gemini_wire(), self.api_backend, self.auth_scheme);
        if matches!(
            route.wire,
            WebSearchWire::GeminiInteractions | WebSearchWire::GeminiGenerateContent
        ) {
            let (content, chunks) = self.search_gemini(query, allowed_domains, route).await?;
            return Ok((content, chunks.into_iter().map(|chunk| chunk.uri).collect()));
        }
        let (allowed, excluded) = self.resolve_filters(allowed_domains);
        let request = self.build_request_json(query, allowed, excluded)?;
        let url = format!("{}/responses", self.base_url.trim_end_matches('/'));
        let sent_bearer = self.current_bearer().await;
        let mut req = self.http.post(&url).json(&request);
        if let Some(ref key) = sent_bearer {
            req = apply_utility_auth_header(req, route.auth_scheme, key);
        }
        let response = req.send().await.map_err(|e| {
            xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                format!("HTTP request failed: {e}"),
            )
        })?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            self.record_401_attribution(self.effective_key_for_401(sent_bearer.as_deref()));
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Failed to read error body".to_string());
            return Err(xai_tool_runtime::ToolError::unauthorized(format!(
                "Responses API returned 401 Unauthorized: {body}"
            ))
            .with_details(serde_json::json!({
                "tool_id": "web_search",
                "status": 401,
            })));
        }
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Failed to read error body".to_string());
            return Err(xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                format!("Responses API returned {status}: {body}"),
            ));
        }
        let bytes = response.bytes().await.map_err(|e| {
            xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                format!("Failed to read response body: {e}"),
            )
        })?;
        let response_obj: rs::Response = serde_json::from_slice(&bytes).map_err(|e| {
            xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                format!("Failed to parse response: {e}"),
            )
        })?;
        let content = response_obj
            .output_text()
            .unwrap_or_else(|| "No search results found.".to_string());
        let citations = extract_citations(&response_obj);
        Ok((content, citations))
    }
    /// Same as [`Self::search`] but also extracts per-citation titles when the Responses API surfaces them. Returns `(content,
    /// citations_with_titles)` where each citation is `(title, url)`. Empty `title` strings indicate the upstream didn't supply one for that URL.
    /// Used by the cursor-compat `WebSearch` adapter to render a `Links:\n1. [title](url)` list instead of the LLM synthesis text.
    pub async fn search_with_titles(
        &self,
        query: &str,
        allowed_domains: Option<Vec<String>>,
    ) -> Result<(String, Vec<(String, String)>), xai_tool_runtime::ToolError> {
        let route =
            resolve_web_search_route(self.is_gemini_wire(), self.api_backend, self.auth_scheme);
        if matches!(
            route.wire,
            WebSearchWire::GeminiInteractions | WebSearchWire::GeminiGenerateContent
        ) {
            let (content, chunks) = self.search_gemini(query, allowed_domains, route).await?;
            return Ok((
                content,
                chunks
                    .into_iter()
                    .map(|chunk| (chunk.title, chunk.uri))
                    .collect(),
            ));
        }
        let (allowed, excluded) = self.resolve_filters(allowed_domains);
        let request = self.build_request_json(query, allowed, excluded)?;
        let url = format!("{}/responses", self.base_url.trim_end_matches('/'));
        let sent_bearer = self.current_bearer().await;
        let mut req = self.http.post(&url).json(&request);
        if let Some(ref key) = sent_bearer {
            req = apply_utility_auth_header(req, route.auth_scheme, key);
        }
        let response = req.send().await.map_err(|e| {
            xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                format!("HTTP request failed: {e}"),
            )
        })?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            self.record_401_attribution(self.effective_key_for_401(sent_bearer.as_deref()));
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Failed to read error body".to_string());
            return Err(xai_tool_runtime::ToolError::unauthorized(format!(
                "Responses API returned 401 Unauthorized: {body}"
            ))
            .with_details(serde_json::json!({
                "tool_id": "web_search",
                "status": 401,
            })));
        }
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Failed to read error body".to_string());
            return Err(xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                format!("Responses API returned {status}: {body}"),
            ));
        }
        let bytes = response.bytes().await.map_err(|e| {
            xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                format!("Failed to read response body: {e}"),
            )
        })?;
        let response_obj: rs::Response = serde_json::from_slice(&bytes).map_err(|e| {
            xai_tool_runtime::ToolError::execution(
                xai_tool_protocol::ToolId::new("web_search").expect("valid"),
                format!("Failed to parse response: {e}"),
            )
        })?;
        let content = response_obj
            .output_text()
            .unwrap_or_else(|| "No search results found.".to_string());
        let pairs = extract_citation_pairs(&response_obj);
        Ok((content, pairs))
    }
}
/// Extract citation URLs from the Response output items.
/// The async-openai crate doesn't provide a helper for this, and the `url` field
/// in `UrlCitationBody` is private, so we serialize to JSON to extract it.
fn extract_citations(response: &rs::Response) -> Vec<String> {
    let mut citations = Vec::new();
    for output_item in &response.output {
        if let rs::OutputItem::Message(output_message) = output_item {
            for message_content in &output_message.content {
                if let rs::OutputMessageContent::OutputText(text_content) = message_content {
                    for annotation in &text_content.annotations {
                        if let rs::Annotation::UrlCitation(url_citation) = annotation
                            && let Ok(json) = serde_json::to_value(url_citation)
                            && let Some(url) = json.get("url").and_then(|v| v.as_str())
                        {
                            citations.push(url.to_string());
                        }
                    }
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    citations.retain(|url| seen.insert(url.clone()));
    citations
}
/// Extract `(title, url)` pairs from the Responses API annotations. `title` may be an empty string
/// when upstream doesn't supply one. URLs are deduplicated while preserving the first-seen order so
/// the rendered `Links:` list is stable and free of duplicates.
fn extract_citation_pairs(response: &rs::Response) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for output_item in &response.output {
        if let rs::OutputItem::Message(output_message) = output_item {
            for message_content in &output_message.content {
                if let rs::OutputMessageContent::OutputText(text_content) = message_content {
                    for annotation in &text_content.annotations {
                        if let rs::Annotation::UrlCitation(url_citation) = annotation
                            && let Ok(json) = serde_json::to_value(url_citation)
                        {
                            let url = json.get("url").and_then(|v| v.as_str()).unwrap_or("");
                            if url.is_empty() {
                                continue;
                            }
                            let title = json
                                .get("title")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            pairs.push((title, url.to_string()));
                        }
                    }
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    pairs.retain(|(_t, url)| seen.insert(url.clone()));
    pairs
}
/// D7 match rule: the chunk's effective domain for policy matching.
/// The normalized `web.domain` when present and non-empty; otherwise the host
/// parsed from `web.uri` (urlContext chunks carry the target URL and no
/// domain, P5). On googleSearch chunks `web.uri` is the opaque
/// `vertexaisearch.cloud.google.com/grounding-api-redirect/…` URL, so the
/// domain — not the uri host — is what the policy must match (M1).
fn chunk_domain(chunk: &GroundingChunk) -> Option<String> {
    if let Some(domain) = chunk.domain.as_deref()
        && !domain.is_empty()
    {
        return Some(normalize_domain(domain));
    }
    url::Url::parse(&chunk.uri)
        .ok()
        .and_then(|parsed| parsed.host_str().map(normalize_domain))
}
/// §D7 post-filter: keep allowed / drop excluded on the grounding chunks,
/// preserving `resolve_filters`' mutually-exclusive semantics, then dedup by
/// uri in first-seen order (§4.2). A chunk with no matchable domain is
/// dropped under an allowlist, kept under a blocklist. The model's text is
/// never filtered (R4).
fn filter_grounding_chunks(
    chunks: Vec<GroundingChunk>,
    filters: (Option<Vec<String>>, Option<Vec<String>>),
) -> Vec<GroundingChunk> {
    let normalize_list = |list: &[String]| {
        list.iter()
            .map(|d| normalize_domain(d))
            .filter(|d| !d.is_empty())
            .collect::<std::collections::HashSet<_>>()
    };
    let allowed = filters.0.as_deref().map(normalize_list);
    let excluded = filters.1.as_deref().map(normalize_list);
    let mut kept: Vec<GroundingChunk> = chunks
        .into_iter()
        .filter(|chunk| match (&allowed, &excluded) {
            (Some(allowed), _) => chunk_domain(chunk)
                .as_deref()
                .is_some_and(|domain| allowed.contains(domain)),
            (None, Some(excluded)) => chunk_domain(chunk)
                .as_deref()
                .map(|domain| !excluded.contains(domain))
                .unwrap_or(true),
            (None, None) => true,
        })
        .collect();
    let mut seen = std::collections::HashSet::new();
    kept.retain(|chunk| seen.insert(chunk.uri.clone()));
    kept
}
#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;
    /// Helper to create a Response from JSON for testing.
    fn response_from_json(json: serde_json::Value) -> rs::Response {
        serde_json::from_value(json).expect("Failed to parse test Response JSON")
    }
    /// Build a client with the given configured domain defaults.
    fn client_with_defaults(
        allowed: Option<Vec<String>>,
        excluded: Option<Vec<String>>,
    ) -> WebSearchClient {
        let config = WebSearchConfig::Enabled {
            api_key: "test-key".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            model: "test-model".to_string(),
            api_backend: None,
            auth_scheme: UtilityAuthScheme::Bearer,
            use_session_provider: false,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: allowed,
            excluded_domains: excluded,
        };
        WebSearchClient::new(&config, None).expect("client should build")
    }
    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn resolve_filters_config_allowlist_wins_over_model() {
        let client = client_with_defaults(Some(v(&["config.com"])), None);
        let (allowed, excluded) = client.resolve_filters(Some(v(&["model.com"])));
        assert_eq!(allowed, Some(v(&["config.com"])));
        assert!(excluded.is_none());
    }
    #[test]
    fn resolve_filters_uses_config_allowlist_when_model_silent() {
        let client = client_with_defaults(Some(v(&["config.com"])), None);
        let (allowed, excluded) = client.resolve_filters(None);
        assert_eq!(allowed, Some(v(&["config.com"])));
        assert!(excluded.is_none());
    }
    #[test]
    fn resolve_filters_config_blocklist_applies_when_no_allowlist() {
        let client = client_with_defaults(None, Some(v(&["reddit.com"])));
        let (allowed, excluded) = client.resolve_filters(None);
        assert!(allowed.is_none());
        assert_eq!(excluded, Some(v(&["reddit.com"])));
    }
    #[test]
    fn resolve_filters_config_blocklist_cannot_be_bypassed_by_model() {
        let client = client_with_defaults(None, Some(v(&["github.com"])));
        let (allowed, excluded) = client.resolve_filters(Some(v(&["github.com"])));
        assert!(
            allowed.is_none(),
            "model allowlist must not override the block"
        );
        assert_eq!(excluded, Some(v(&["github.com"])));
    }
    #[test]
    fn resolve_filters_no_config_honors_model_allowlist() {
        let client = client_with_defaults(None, None);
        let (allowed, excluded) = client.resolve_filters(Some(v(&["model.com"])));
        assert_eq!(allowed, Some(v(&["model.com"])));
        assert!(excluded.is_none());
    }
    #[test]
    fn build_request_json_injects_excluded_domains() {
        let client = client_with_defaults(None, None);
        let body = client
            .build_request_json("q", None, Some(v(&["reddit.com"])))
            .expect("request json builds");
        let Some(filters) = body.pointer("/tools/0/filters") else {
            panic!("missing tools[0].filters: {body}");
        };
        assert_eq!(
            filters.get("excluded_domains"),
            Some(&serde_json::json!(["reddit.com"]))
        );
        assert!(filters.get("allowed_domains").is_none());
    }
    #[test]
    fn build_request_json_allowlist_only_has_no_excluded_key() {
        let client = client_with_defaults(None, None);
        let body = client
            .build_request_json("q", Some(v(&["docs.x.ai"])), None)
            .expect("request json builds");
        let Some(filters) = body.pointer("/tools/0/filters") else {
            panic!("missing tools[0].filters: {body}");
        };
        assert_eq!(
            filters.get("allowed_domains"),
            Some(&serde_json::json!(["docs.x.ai"]))
        );
        assert!(filters.get("excluded_domains").is_none());
    }
    #[test]
    fn test_new_client_uses_configured_model() {
        let config = WebSearchConfig::Enabled {
            api_key: "test-key".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            model: "custom-enterprise-model".to_string(),
            api_backend: None,
            auth_scheme: UtilityAuthScheme::Bearer,
            use_session_provider: false,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let client = WebSearchClient::new(&config, None).expect("client should build");
        assert_eq!(client.model, "custom-enterprise-model");
    }
    /// Counts attribution callback invocations for the test below.
    #[derive(Default, Debug)]
    struct CountingCallback {
        invocations: std::sync::Mutex<Vec<(ToolConsumer, Option<String>)>>,
    }
    impl crate::attribution::Auth401AttributionCallback for CountingCallback {
        fn record_401(&self, consumer: ToolConsumer, sent_bearer_suffix: Option<&str>) {
            self.invocations
                .lock()
                .unwrap()
                .push((consumer, sent_bearer_suffix.map(|s| s.to_string())));
        }
    }
    /// `record_401_attribution` invokes the wired callback with
    /// `ToolConsumer::WebSearch` and the truncated bearer prefix.
    /// The full bearer never crosses the trait boundary.
    #[test]
    fn record_401_attribution_passes_truncated_prefix_to_callback() {
        let cb = std::sync::Arc::new(CountingCallback::default());
        let cb_dyn: crate::attribution::SharedAttributionCallback = cb.clone();
        let config = WebSearchConfig::Enabled {
            api_key: "ignored".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            model: "test-model".to_string(),
            api_backend: None,
            auth_scheme: UtilityAuthScheme::Bearer,
            use_session_provider: false,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let client = WebSearchClient::new(&config, None)
            .expect("client should build")
            .with_attribution_callback(Some(cb_dyn));
        client.record_401_attribution(Some("bearer-with-long-tail-aaaadistinct"));
        let calls = cb.invocations.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let Some(call) = calls.first() else {
            panic!("expected one attribution call");
        };
        assert_eq!(call.0, ToolConsumer::WebSearch);
        assert_eq!(call.1.as_deref(), Some("aaaadistinct"));
        assert_eq!(
            call.1.as_deref().map(str::len),
            Some(crate::attribution::BEARER_SUFFIX_LEN),
        );
    }
    /// `record_401_attribution` is a no-op when no callback is wired
    /// -- the BYOK / standalone case must not panic or allocate.
    #[test]
    fn record_401_attribution_is_noop_without_callback() {
        let config = WebSearchConfig::Enabled {
            api_key: "test-key".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            model: "test-model".to_string(),
            api_backend: None,
            auth_scheme: UtilityAuthScheme::Bearer,
            use_session_provider: false,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let client = WebSearchClient::new(&config, None).expect("client should build");
        client.record_401_attribution(Some("any-bearer"));
        client.record_401_attribution(None);
    }
    #[test]
    fn test_extract_citations_empty_response() {
        let response = response_from_json(serde_json::json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "status": "completed",
            "output": [],
            "model": "test-model"
        }));
        let citations = extract_citations(&response);
        assert!(citations.is_empty());
    }
    #[test]
    fn test_extract_citations_with_url_citations() {
        let response = response_from_json(serde_json::json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "status": "completed",
            "model": "test-model",
            "output": [
                {
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Here is some info about Rust.",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "url": "https://www.rust-lang.org/",
                                    "title": "Rust Programming Language",
                                    "start_index": 0,
                                    "end_index": 10
                                },
                                {
                                    "type": "url_citation",
                                    "url": "https://docs.rs/",
                                    "title": "Docs.rs",
                                    "start_index": 11,
                                    "end_index": 20
                                }
                            ]
                        }
                    ]
                }
            ]
        }));
        let citations = extract_citations(&response);
        assert_eq!(citations.len(), 2);
        let [first, second] = citations.as_slice() else {
            panic!("expected 2 citations: {citations:?}");
        };
        assert_eq!(first, "https://www.rust-lang.org/");
        assert_eq!(second, "https://docs.rs/");
    }
    #[test]
    fn test_extract_citations_deduplicates() {
        let response = response_from_json(serde_json::json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "status": "completed",
            "model": "test-model",
            "output": [
                {
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Info with duplicate citations.",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "url": "https://example.com/page1",
                                    "title": "Page 1",
                                    "start_index": 0,
                                    "end_index": 5
                                },
                                {
                                    "type": "url_citation",
                                    "url": "https://example.com/page2",
                                    "title": "Page 2",
                                    "start_index": 6,
                                    "end_index": 10
                                },
                                {
                                    "type": "url_citation",
                                    "url": "https://example.com/page1",
                                    "title": "Page 1 Again",
                                    "start_index": 11,
                                    "end_index": 15
                                }
                            ]
                        }
                    ]
                }
            ]
        }));
        let citations = extract_citations(&response);
        assert_eq!(citations.len(), 2);
        let [first, second] = citations.as_slice() else {
            panic!("expected 2 citations: {citations:?}");
        };
        assert_eq!(first, "https://example.com/page1");
        assert_eq!(second, "https://example.com/page2");
    }
    #[test]
    fn test_extract_citations_multiple_messages() {
        let response = response_from_json(serde_json::json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "status": "completed",
            "model": "test-model",
            "output": [
                {
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "First message",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "url": "https://first.com/",
                                    "title": "First",
                                    "start_index": 0,
                                    "end_index": 5
                                }
                            ]
                        }
                    ]
                },
                {
                    "type": "message",
                    "id": "msg_2",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Second message",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "url": "https://second.com/",
                                    "title": "Second",
                                    "start_index": 0,
                                    "end_index": 6
                                }
                            ]
                        }
                    ]
                }
            ]
        }));
        let citations = extract_citations(&response);
        assert_eq!(citations.len(), 2);
        let [first, second] = citations.as_slice() else {
            panic!("expected 2 citations: {citations:?}");
        };
        assert_eq!(first, "https://first.com/");
        assert_eq!(second, "https://second.com/");
    }
    #[test]
    fn test_extract_citations_ignores_non_url_annotations() {
        let response = response_from_json(serde_json::json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "status": "completed",
            "model": "test-model",
            "output": [
                {
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Some text",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "url": "https://valid.com/",
                                    "title": "Valid",
                                    "start_index": 0,
                                    "end_index": 4
                                }
                            ]
                        }
                    ]
                }
            ]
        }));
        let citations = extract_citations(&response);
        assert_eq!(citations.len(), 1);
        assert_eq!(
            citations.first().map(String::as_str),
            Some("https://valid.com/")
        );
    }
    /// A provider that always returns `None`, simulating an API-key user
    /// whose token has aged past the client-side TTL.
    struct NoneProvider;
    impl crate::types::ApiKeyProvider for NoneProvider {
        fn current_api_key(&self) -> Option<String> {
            None
        }
    }
    fn mock_session_client(
        mut config: WebSearchConfig,
        provider: SharedApiKeyProvider,
    ) -> WebSearchClient {
        // The production constructor must reject session credentials on loopback.
        assert!(WebSearchClient::new(&config, Some(provider.clone())).is_err());
        let WebSearchConfig::Enabled { base_url, .. } = &mut config else {
            panic!("expected enabled mock configuration")
        };
        let mock = std::mem::replace(
            base_url,
            xai_grok_config::CLI_CHAT_PROXY_BASE_URL_DEFAULT.to_owned(),
        );
        let mut client = WebSearchClient::new(&config, Some(provider)).expect("trusted route");
        // Only the synthetic provider and the mock receive requests in this test.
        client.base_url = mock;
        client
    }
    /// When the dynamic provider returns `None`, the static `api_key` from config must still be
    /// sent as the Authorization header. This is a regression scenario: API-key users past the
    /// 30-day client TTL saw 401 because no auth was sent.
    #[tokio::test]
    async fn static_api_key_is_fallback_when_provider_returns_none() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(header("Authorization", concat!("Bearer ", "static-key-from-config")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "resp_test",
                "object": "response",
                "created_at": 1234567890,
                "status": "completed",
                "model": "test-model",
                "output": [{
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{
                        "type": "output_text",
                        "text": "search result",
                        "annotations": []
                    }]
                }]
            })))
            .mount(&server)
            .await;
        let config = WebSearchConfig::Enabled {
            api_key: "static-key-from-config".to_string(),
            base_url: server.uri(),
            model: "test-model".to_string(),
            api_backend: None,
            auth_scheme: UtilityAuthScheme::Bearer,
            use_session_provider: true,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let provider: SharedApiKeyProvider = std::sync::Arc::new(NoneProvider);
        let client = mock_session_client(config, provider);
        let (content, _citations) = client
            .search("test query", None)
            .await
            .expect("search must succeed with static key fallback");
        assert_eq!(content, "search result");
    }
    /// When the provider returns a fresh key, it overrides the static one.
    #[tokio::test]
    async fn provider_key_overrides_static_key() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        struct FreshProvider;
        impl crate::types::ApiKeyProvider for FreshProvider {
            fn current_api_key(&self) -> Option<String> {
                Some("fresh-key-from-provider".to_string())
            }
        }
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(header("Authorization", concat!("Bearer ", "fresh-key-from-provider")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "resp_test",
                "object": "response",
                "created_at": 1234567890,
                "status": "completed",
                "model": "test-model",
                "output": [{
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{
                        "type": "output_text",
                        "text": "fresh result",
                        "annotations": []
                    }]
                }]
            })))
            .mount(&server)
            .await;
        let config = WebSearchConfig::Enabled {
            api_key: "stale-static-key".to_string(),
            base_url: server.uri(),
            model: "test-model".to_string(),
            api_backend: None,
            auth_scheme: UtilityAuthScheme::Bearer,
            use_session_provider: true,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let provider: SharedApiKeyProvider = std::sync::Arc::new(FreshProvider);
        let client = mock_session_client(config, provider);
        let (content, _citations) = client
            .search("test query", None)
            .await
            .expect("search must succeed with provider key");
        assert_eq!(content, "fresh result");
    }
    #[test]
    fn test_extract_citations_no_annotations() {
        let response = response_from_json(serde_json::json!({
            "id": "resp_test",
            "object": "response",
            "created_at": 1234567890,
            "status": "completed",
            "model": "test-model",
            "output": [
                {
                    "type": "message",
                    "id": "msg_1",
                    "status": "completed",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Plain text with no annotations",
                            "annotations": []
                        }
                    ]
                }
            ]
        }));
        let citations = extract_citations(&response);
        assert!(citations.is_empty());
    }
    // G3 golden: with a NON-gemini model pin, the legacy /responses request body is
    // byte-identical to the pre-cut wire (captured from the uncut tree, 2026-10-02).
    // The golden pins the REQUEST, not the proxy outcome — the live proxy 403s this
    // wire on this deployment (SDD P1/P1c); that is documented reality, not a failure.
    const G3_MODEL: &str = "gpt-5.6-terra";
    const G3_QUERY: &str = "what is the latest linux kernel";
    const G3_LEGACY_BODY_NO_FILTERS: &str = r#"{"input":"what is the latest linux kernel","max_output_tokens":8192,"model":"gpt-5.6-terra","store":false,"temperature":0.10000000149011612,"tools":[{"type":"web_search","filters":{}}],"top_p":0.949999988079071}"#;
    const G3_LEGACY_BODY_FILTERS: &str = r#"{"input":"what is the latest linux kernel","max_output_tokens":8192,"model":"gpt-5.6-terra","store":false,"temperature":0.10000000149011612,"tools":[{"type":"web_search","filters":{"allowed_domains":["docs.x.ai"],"excluded_domains":["reddit.com"]}}],"top_p":0.949999988079071}"#;

    fn g3_client() -> WebSearchClient {
        let config = WebSearchConfig::Enabled {
            api_key: "test-key".to_string(),
            base_url: "https://api.x.ai/v1".to_string(),
            model: G3_MODEL.to_string(),
            api_backend: None,
            auth_scheme: UtilityAuthScheme::Bearer,
            use_session_provider: false,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        WebSearchClient::new(&config, None).expect("client should build")
    }

    #[test]
    fn g3_non_gemini_pin_keeps_legacy_responses_body_byte_identical() {
        let client = g3_client();
        assert!(
            !client.is_gemini_wire(),
            "golden model must take the legacy wire"
        );
        let plain = client
            .build_request_json(G3_QUERY, None, None)
            .expect("request json builds");
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            G3_LEGACY_BODY_NO_FILTERS
        );
        let filtered = client
            .build_request_json(
                G3_QUERY,
                Some(vec!["docs.x.ai".to_string()]),
                Some(vec!["reddit.com".to_string()]),
            )
            .expect("request json builds");
        assert_eq!(
            serde_json::to_string(&filtered).unwrap(),
            G3_LEGACY_BODY_FILTERS
        );
    }
    // ── T3: search_gemini end-to-end against a local wiremock stub ──────────
    // wiremock (an existing dev-dep) serves the canned generateContent bodies:
    // xai-grok-test-support's MockInferenceServer only knows /v1/chat/completions
    // and /v1/responses (implementation decision, noted per SDD §5 T3).

    const T3_MODEL: &str = "gemini-test-model";
    const T3_PATH: &str = "/v1beta/models/gemini-test-model:generateContent";

    /// Read the `body` of a §9 envelope fixture (sanitized RESPONSE capture).
    fn t3_fixture_body(name: &str) -> serde_json::Value {
        let raw = match name {
            "P3a__resp.json" => include_str!("fixtures/P3a__resp.json"),
            "P3b__resp.json" => include_str!("fixtures/P3b__resp.json"),
            "P4__resp.json" => include_str!("fixtures/P4__resp.json"),
            "P5__resp.json" => include_str!("fixtures/P5__resp.json"),
            "P6__resp.json" => include_str!("fixtures/P6__resp.json"),
            other => panic!("unknown fixture {other}"),
        };
        let envelope: serde_json::Value = serde_json::from_str(raw).expect("fixture is valid JSON");
        envelope["body"].clone()
    }

    fn t3_fixture_text(name: &str) -> String {
        t3_fixture_body(name)
            .pointer("/candidates/0/content/parts/0/text")
            .and_then(serde_json::Value::as_str)
            .expect("fixture carries candidate text")
            .to_string()
    }

    fn t3_fixture_chunk_uri(name: &str, index: usize) -> String {
        t3_fixture_body(name)
            .pointer(&format!(
                "/candidates/0/groundingMetadata/groundingChunks/{index}/web/uri"
            ))
            .and_then(serde_json::Value::as_str)
            .expect("fixture carries the grounding chunk uri")
            .to_string()
    }

    fn t3_client(
        server: &wiremock::MockServer,
        allowed: Option<Vec<String>>,
        excluded: Option<Vec<String>>,
    ) -> WebSearchClient {
        let config = WebSearchConfig::Enabled {
            api_key: "test-key".to_string(),
            base_url: server.uri(),
            model: T3_MODEL.to_string(),
            api_backend: Some(UtilityApiBackend::GenerateContent),
            auth_scheme: UtilityAuthScheme::Bearer,
            use_session_provider: false,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: allowed,
            excluded_domains: excluded,
        };
        WebSearchClient::new(&config, None).expect("client should build")
    }

    /// Sequential canned bodies: call N gets body[N] (the last one repeats), so
    /// the retry tests pin "first attempt X, retry Y" on a single mock.
    struct SequentialBodies(std::sync::atomic::AtomicUsize, Vec<serde_json::Value>);

    impl wiremock::Respond for SequentialBodies {
        fn respond(&self, _request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let body = &self.1[n.min(self.1.len() - 1)];
            wiremock::ResponseTemplate::new(200).set_body_json(body.clone())
        }
    }

    #[tokio::test]
    async fn t3_p3a_grounded_success_returns_text_and_citation_uri() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(T3_PATH))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(t3_fixture_body("P3a__resp.json")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = t3_client(&server, None, None);
        let (content, citations) = client
            .search("what is the latest linux kernel", None)
            .await
            .expect("grounded P3a must succeed");
        assert_eq!(content, t3_fixture_text("P3a__resp.json"));
        assert_eq!(citations, vec![t3_fixture_chunk_uri("P3a__resp.json", 0)]);
        let reqs = server.received_requests().await.expect("requests recorded");
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].url.path(), T3_PATH);
        let body: serde_json::Value = reqs[0].body_json().expect("request body is JSON");
        assert_eq!(
            body["contents"][0]["parts"][0]["text"],
            serde_json::json!("what is the latest linux kernel")
        );
        assert_eq!(
            body["generationConfig"]["maxOutputTokens"],
            serde_json::json!(8192)
        );
        assert_eq!(
            body["generationConfig"]["temperature"],
            serde_json::json!(0.1)
        );
        assert_eq!(body["tools"], serde_json::json!([{"googleSearch": {}}]));
        assert!(
            body.get("systemInstruction").is_none(),
            "base request carries no systemInstruction"
        );
        assert!(body.get("stream").is_none(), "non-streaming only");
    }

    #[tokio::test]
    async fn gemini_versioned_bases_use_one_version_and_proxy_bearer() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for suffix in ["/v1beta", "/v1beta/", "/v1", "/v1/"] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(T3_PATH))
                .and(header("authorization", "Bearer test-key"))
                .respond_with(ResponseTemplate::new(200).set_body_json(t3_fixture_body("P3a__resp.json")))
                .expect(1)
                .mount(&server)
                .await;
            let config = WebSearchConfig::Enabled {
                api_key: "test-key".to_owned(),
                base_url: format!("{}{suffix}", server.uri()),
                model: T3_MODEL.to_owned(),
                api_backend: Some(UtilityApiBackend::GenerateContent),
                auth_scheme: UtilityAuthScheme::Bearer,
                use_session_provider: false,
                extra_headers: IndexMap::new(),
                alpha_test_key: None,
                allowed_domains: None,
                excluded_domains: None,
            };
            let client = WebSearchClient::new(&config, None).unwrap();
            let (_, citations) = client.search("latest Linux kernel", None).await.unwrap();
            assert!(!citations.is_empty());
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].url.path(), T3_PATH);
            assert!(!requests[0].headers.contains_key("x-goog-api-key"));
            assert!(!requests[0].headers.contains_key("x-api-key"));
        }
    }

    #[tokio::test]
    async fn t3_not_grounded_retries_once_with_the_forcing_instruction() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(T3_PATH))
            .respond_with(SequentialBodies(
                std::sync::atomic::AtomicUsize::new(0),
                vec![
                    t3_fixture_body("P3b__resp.json"),
                    t3_fixture_body("P3a__resp.json"),
                ],
            ))
            .expect(2)
            .mount(&server)
            .await;
        let client = t3_client(&server, None, None);
        let (content, citations) = client
            .search("what is the latest linux kernel", None)
            .await
            .expect("retry path must succeed");
        assert_eq!(content, t3_fixture_text("P3a__resp.json"));
        assert_eq!(citations, vec![t3_fixture_chunk_uri("P3a__resp.json", 0)]);
        let reqs = server.received_requests().await.expect("requests recorded");
        assert_eq!(reqs.len(), 2, "exactly one retry");
        let first: serde_json::Value = reqs[0].body_json().expect("first body is JSON");
        let second: serde_json::Value = reqs[1].body_json().expect("second body is JSON");
        assert!(
            first.get("systemInstruction").is_none(),
            "first attempt carries no systemInstruction"
        );
        assert_eq!(
            second["systemInstruction"]["parts"][0]["text"],
            serde_json::json!(GROUNDING_RETRY_INSTRUCTION)
        );
        assert_eq!(
            first["contents"], second["contents"],
            "the retry changes ONLY the systemInstruction"
        );
        assert_eq!(first["generationConfig"], second["generationConfig"]);
        assert_eq!(first["tools"], second["tools"]);
    }

    #[tokio::test]
    async fn t3_retry_still_not_grounded_returns_the_no_results_convention() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(T3_PATH))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(t3_fixture_body("P3b__resp.json")),
            )
            .expect(2)
            .mount(&server)
            .await;
        let client = t3_client(&server, None, None);
        let (content, citations) = client
            .search("what is the latest linux kernel", None)
            .await
            .expect("exhausted retries are Ok, not Err");
        assert_eq!(content, "No search results found.");
        assert!(citations.is_empty());
        let reqs = server.received_requests().await.expect("requests recorded");
        assert_eq!(
            reqs.len(),
            2,
            "exactly one retry, then the no-results convention"
        );
    }

    #[tokio::test]
    async fn t3_p4_responses_wire_body_is_an_error_never_a_success() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(T3_PATH))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(t3_fixture_body("P4__resp.json")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = t3_client(&server, None, None);
        let err = client
            .search("what is the latest linux kernel", None)
            .await
            .expect_err("P4 false-green trap must surface as an error");
        assert_eq!(err.kind, xai_tool_runtime::ToolErrorKind::Execution);
        assert!(
            err.detail.contains("200"),
            "detail carries the status: {}",
            err.detail
        );
        let reqs = server.received_requests().await.expect("requests recorded");
        assert_eq!(reqs.len(), 1, "unparseable 200 bodies are not retried");
    }

    #[tokio::test]
    async fn t3_401_maps_to_unauthorized_with_attribution_and_no_retry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(T3_PATH))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(serde_json::json!({"error": "invalid api key"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let cb = std::sync::Arc::new(CountingCallback::default());
        let cb_dyn: crate::attribution::SharedAttributionCallback = cb.clone();
        let client = t3_client(&server, None, None).with_attribution_callback(Some(cb_dyn));
        let err = client
            .search("what is the latest linux kernel", None)
            .await
            .expect_err("401 must never surface as success");
        assert_eq!(err.kind, xai_tool_runtime::ToolErrorKind::Unauthorized);
        assert!(
            err.detail.contains("401"),
            "detail carries the status: {}",
            err.detail
        );
        let details = err.details.clone().expect("401 details present");
        assert_eq!(details["tool_id"], serde_json::json!("web_search"));
        assert_eq!(details["status"], serde_json::json!(401));
        let calls = cb.invocations.lock().expect("callback lock");
        assert_eq!(calls.len(), 1, "attribution emitted exactly once");
        assert_eq!(calls[0].0, ToolConsumer::WebSearch);
        let reqs = server.received_requests().await.expect("requests recorded");
        assert_eq!(reqs.len(), 1, "401 is not retried");
    }

    #[tokio::test]
    async fn t3_500_maps_to_execution_error_with_no_retry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(T3_PATH))
            .respond_with(
                ResponseTemplate::new(500).set_body_json(serde_json::json!({"error": "boom"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = t3_client(&server, None, None);
        let err = client
            .search("what is the latest linux kernel", None)
            .await
            .expect_err("5xx must surface as an error");
        assert_eq!(err.kind, xai_tool_runtime::ToolErrorKind::Execution);
        assert!(
            err.detail.contains("500"),
            "detail carries the status: {}",
            err.detail
        );
        let reqs = server.received_requests().await.expect("requests recorded");
        assert_eq!(reqs.len(), 1, "5xx is not retried");
    }

    #[tokio::test]
    async fn t3_slow_response_aborts_within_the_attempt_timeout() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(T3_PATH))
            .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(10)))
            .mount(&server)
            .await;
        let mut client = t3_client(&server, None, None);
        // Test knob: the production default is gemini::ATTEMPT_TIMEOUT_SECS (60 s).
        client.gemini_attempt_timeout = std::time::Duration::from_secs(2);
        let started = std::time::Instant::now();
        let err = client
            .search("what is the latest linux kernel", None)
            .await
            .expect_err("a 10 s response must trip the 2 s attempt timeout");
        assert_eq!(err.kind, xai_tool_runtime::ToolErrorKind::Execution);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(8),
            "timed out after {} s: the per-attempt timeout is not applied",
            started.elapsed().as_secs_f64()
        );
        let reqs = server.received_requests().await.expect("requests recorded");
        assert_eq!(reqs.len(), 1, "transport errors are not retried");
    }

    #[tokio::test]
    async fn t3_allowlist_falls_back_to_uri_host_when_domain_is_absent() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        // P5's urlContext chunk carries no web.domain (the uri IS the site),
        // plus a chunk on a domain the operator allowlist does not cover.
        let mut body = t3_fixture_body("P5__resp.json");
        let chunks = body
            .pointer_mut("/candidates/0/groundingMetadata/groundingChunks")
            .and_then(serde_json::Value::as_array_mut)
            .expect("P5 carries grounding chunks");
        chunks.push(serde_json::json!({
            "web": {"uri": "https://evil.example/page", "title": "Evil", "domain": "evil.example"}
        }));
        Mock::given(method("POST"))
            .and(path(T3_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        let client = t3_client(&server, Some(vec!["kernel.org".to_string()]), None);
        let (content, citations) = client
            .search("what is the latest linux kernel", None)
            .await
            .expect("grounded P5 must succeed");
        assert_eq!(
            content,
            t3_fixture_text("P5__resp.json"),
            "model text is never domain-filtered (R4)"
        );
        assert_eq!(
            citations,
            vec!["https://kernel.org".to_string()],
            "allowlist keeps only the kernel.org chunk (uri-host fallback, D7)"
        );
    }

    #[tokio::test]
    async fn t3_blocklist_matches_the_real_domain_not_the_redirect_uri_host() {
        // M1: a googleSearch chunk's uri is the opaque
        // vertexaisearch.cloud.google.com/grounding-api-redirect/… URL. Matching on
        // the uri host would keep this chunk under an excluded kernel.org; the
        // block must match web.domain.
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let mut body = t3_fixture_body("P3a__resp.json");
        let chunks = body
            .pointer_mut("/candidates/0/groundingMetadata/groundingChunks")
            .and_then(serde_json::Value::as_array_mut)
            .expect("P3a carries grounding chunks");
        chunks.push(serde_json::json!({
            "web": {"uri": "https://example.com/a", "title": "Example", "domain": "example.com"}
        }));
        Mock::given(method("POST"))
            .and(path(T3_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        let client = t3_client(&server, None, Some(vec!["kernel.org".to_string()]));
        let (content, citations) = client
            .search("what is the latest linux kernel", None)
            .await
            .expect("grounded P3a must succeed");
        assert!(!content.is_empty());
        assert_eq!(
            citations,
            vec!["https://example.com/a".to_string()],
            "kernel.org chunk dropped by its real domain; example.com kept"
        );
    }

    #[tokio::test]
    async fn t3_blocklist_dropping_every_chunk_keeps_text_with_empty_citations() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(T3_PATH))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(t3_fixture_body("P3a__resp.json")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = t3_client(&server, None, Some(vec!["kernel.org".to_string()]));
        let (content, citations) = client
            .search("what is the latest linux kernel", None)
            .await
            .expect("a fully filtered grounded result is still Ok");
        assert!(
            !content.is_empty(),
            "text is returned even when every chunk is filtered"
        );
        assert!(citations.is_empty());
    }

    #[tokio::test]
    async fn t3_search_with_titles_dedupes_by_uri_first_seen() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let mut body = t3_fixture_body("P3a__resp.json");
        let chunks = body
            .pointer_mut("/candidates/0/groundingMetadata/groundingChunks")
            .and_then(serde_json::Value::as_array_mut)
            .expect("P3a carries grounding chunks");
        chunks.push(chunks[0].clone()); // duplicate uri: first-seen order must win
        chunks.push(serde_json::json!({
            "web": {"uri": "https://example.com/b", "title": "Example B", "domain": "example.com"}
        }));
        Mock::given(method("POST"))
            .and(path(T3_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        let client = t3_client(&server, None, None);
        let (content, pairs) = client
            .search_with_titles("what is the latest linux kernel", None)
            .await
            .expect("grounded P3a must succeed");
        assert_eq!(content, t3_fixture_text("P3a__resp.json"));
        assert_eq!(pairs.len(), 2, "duplicate uri collapses to one pair");
        assert_eq!(pairs[0].0, "kernel.org");
        assert_eq!(pairs[0].1, t3_fixture_chunk_uri("P3a__resp.json", 0));
        assert_eq!(pairs[1].0, "Example B");
        assert_eq!(pairs[1].1, "https://example.com/b");
    }

    #[test]
    fn t2_is_gemini_wire_lowercases_before_the_prefix() {
        fn takes_gemini_wire(model: &str) -> bool {
            let config = WebSearchConfig::Enabled {
                api_key: "test-key".to_string(),
                base_url: "https://api.x.ai/v1".to_string(),
                model: model.to_string(),
                api_backend: None,
                auth_scheme: UtilityAuthScheme::Bearer,
                use_session_provider: false,
                extra_headers: IndexMap::new(),
                alpha_test_key: None,
                allowed_domains: None,
                excluded_domains: None,
            };
            WebSearchClient::new(&config, None)
                .expect("client should build")
                .is_gemini_wire()
        }
        assert!(takes_gemini_wire("gemini-3.8-flash"));
        assert!(takes_gemini_wire("Gemini-3.1-Pro-Preview"));
        assert!(takes_gemini_wire("GEMINI-3.8-FLASH"));
        assert!(takes_gemini_wire("gemini"));
        assert!(!takes_gemini_wire("gpt-5.6-terra"));
        assert!(!takes_gemini_wire("grok-4.5"));
        assert!(!takes_gemini_wire("test-model"));
        assert!(
            !takes_gemini_wire("google/gemini-3.1-pro-preview"),
            "n12 edge: a provider-qualified id falls to the legacy wire"
        );
    }

    #[tokio::test]
    async fn pr_c_gemini_defaults_to_interactions_google_search_with_x_goog_api_key() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .and(header("x-goog-api-key", "goog-secret-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "",
                "status": "completed",
                "steps": [
                    {
                        "type": "google_search_call",
                        "id": "gsc_1",
                        "arguments": { "queries": ["rust latest release"] }
                    },
                    {
                        "type": "google_search_result",
                        "call_id": "gsc_1",
                        "result": [{ "search_suggestions": "<div></div>" }]
                    },
                    {
                        "type": "model_output",
                        "content": [{
                            "type": "text",
                            "text": "Rust 1.95 is the latest release.",
                            "annotations": [{
                                "type": "url_citation",
                                "url": "https://blog.rust-lang.org/2026/release",
                                "title": "Rust Blog",
                                "start_index": 0,
                                "end_index": 32
                            }]
                        }]
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let config = WebSearchConfig::Enabled {
            api_key: "goog-secret-key".to_string(),
            base_url: format!("{}/v1beta", server.uri()),
            model: "gemini-3.8-flash".to_string(),
            api_backend: None,
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let client = WebSearchClient::new(&config, None).expect("client builds");
        let (content, citations) = client
            .search("rust latest release", None)
            .await
            .expect("interactions google_search must succeed");
        assert_eq!(content, "Rust 1.95 is the latest release.");
        assert_eq!(citations, vec!["https://blog.rust-lang.org/2026/release"]);
        let reqs = server.received_requests().await.unwrap();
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
        assert_eq!(body["model"], serde_json::json!("gemini-3.8-flash"));
        assert_eq!(body["tools"], serde_json::json!([{"type": "google_search"}]));
    }

    #[tokio::test]
    async fn pr_c_interactions_aliases_argon_and_retries_ungrounded_to_no_results() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        // Both attempts return ungrounded model_output (no url_citation, no URL results) -> U5 NoResults.
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "",
                "status": "completed",
                "steps": [{
                    "type": "model_output",
                    "content": [{ "type": "text", "text": "Unverified memory answer." }]
                }]
            })))
            .expect(2)
            .mount(&server)
            .await;

        let config = WebSearchConfig::Enabled {
            api_key: "goog-key".to_string(),
            base_url: server.uri(),
            model: "gemini-4-argon".to_string(),
            api_backend: Some(UtilityApiBackend::Interactions),
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let client = WebSearchClient::new(&config, None).unwrap();
        let (content, citations) = client.search("latest news", None).await.unwrap();
        assert_eq!(content, "No search results found.");
        assert!(citations.is_empty());

        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 2);
        let first: serde_json::Value = reqs[0].body_json().unwrap();
        let second: serde_json::Value = reqs[1].body_json().unwrap();
        assert_eq!(
            first["model"],
            serde_json::json!("gemini-4-carbon"),
            "I3: gemini-4-argon must be aliased to gemini-4-carbon on Interactions"
        );
        assert!(first.get("system_instruction").is_none());
        assert_eq!(
            second["system_instruction"],
            serde_json::json!(GROUNDING_RETRY_INSTRUCTION)
        );
    }

    #[tokio::test]
    async fn pr_c_interactions_401_attributes_web_search_without_retry() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .and(header("x-goog-api-key", "bad-goog-key-1234567890"))
            .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
            .expect(1)
            .mount(&server)
            .await;

        struct FixedProvider;
        impl crate::types::ApiKeyProvider for FixedProvider {
            fn current_api_key(&self) -> Option<String> {
                Some("xai-session-should-not-attribute".to_string())
            }
        }
        let cb = std::sync::Arc::new(CountingCallback::default());
        let config = WebSearchConfig::Enabled {
            api_key: "bad-goog-key-1234567890".to_string(),
            base_url: server.uri(),
            model: "gemini-3.8-flash".to_string(),
            api_backend: Some(UtilityApiBackend::Interactions),
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let client = WebSearchClient::new(&config, Some(std::sync::Arc::new(FixedProvider)))
            .unwrap()
            .with_attribution_callback(Some(cb.clone()));
        let err = client.search("query", None).await.unwrap_err();
        assert!(err.to_string().contains("401"));
        let calls = cb.invocations.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, ToolConsumer::WebSearch);
        assert_eq!(
            calls[0].1.as_deref(),
            Some("y-1234567890"),
            "formal N1: 401 attribution on static XGoogApiKey must record route api_key suffix"
        );
    }

    #[tokio::test]
    async fn pr_c_r2_b1_web_search_x_goog_api_key_never_clobbered_by_session_provider() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        struct SessionSecretProvider;
        impl crate::types::api_key_provider::ApiKeyProvider for SessionSecretProvider {
            fn current_api_key(&self) -> Option<String> {
                Some("xai-session-secret".to_string())
            }
        }
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .and(header("x-goog-api-key", "google-api-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "inter_b1_ws",
                "status": "completed",
                "steps": [
                    {
                        "type": "google_search_result",
                        "result": [{"url": "https://example.org/b1", "title": "B1"}]
                    },
                    {
                        "type": "model_output",
                        "content": [{"type": "text", "text": "B1 ok"}]
                    }
                ]
            })))
            .mount(&server)
            .await;
        let config = WebSearchConfig::Enabled {
            api_key: "google-api-key".to_string(),
            base_url: format!("{}/v1beta", server.uri()),
            model: "gemini-3.8-flash".to_string(),
            api_backend: Some(UtilityApiBackend::Interactions),
            auth_scheme: UtilityAuthScheme::XGoogApiKey,
            use_session_provider: false,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let provider: SharedApiKeyProvider = std::sync::Arc::new(SessionSecretProvider);
        let client = WebSearchClient::new(&config, Some(provider)).unwrap();
        let (text, citations) = client
            .search("b1 test", None)
            .await
            .expect("B1: x-goog-api-key must not be clobbered by xAI session provider");
        assert_eq!(text, "B1 ok");
        assert_eq!(citations, vec!["https://example.org/b1".to_string()]);
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()),
            Some("google-api-key")
        );
        assert!(!reqs[0].headers.contains_key("authorization"));
    }

    #[tokio::test]
    async fn pr_c_r2_b1_web_search_byok_bearer_never_clobbered_by_session_provider() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        struct SessionSecretProvider;
        impl crate::types::api_key_provider::ApiKeyProvider for SessionSecretProvider {
            fn current_api_key(&self) -> Option<String> {
                Some("xai-session-secret".to_string())
            }
        }
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1beta/interactions"))
            .and(header("authorization", "Bearer vertex-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "inter_b1_byok_ws",
                "status": "completed",
                "steps": [
                    {
                        "type": "google_search_result",
                        "result": [{"url": "https://example.org/byok", "title": "BYOK"}]
                    },
                    {
                        "type": "model_output",
                        "content": [{"type": "text", "text": "BYOK bearer ok"}]
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let config = WebSearchConfig::Enabled {
            api_key: "vertex-tok".to_string(),
            base_url: format!("{}/v1beta", server.uri()),
            model: "gemini-3.8-flash".to_string(),
            api_backend: Some(UtilityApiBackend::Interactions),
            auth_scheme: UtilityAuthScheme::Bearer,
            use_session_provider: false,
            extra_headers: IndexMap::new(),
            alpha_test_key: None,
            allowed_domains: None,
            excluded_domains: None,
        };
        let provider: SharedApiKeyProvider = std::sync::Arc::new(SessionSecretProvider);
        let client = WebSearchClient::new(&config, Some(provider)).unwrap();
        let (text, citations) = client
            .search("byok bearer test", None)
            .await
            .expect("B1: BYOK Bearer must not be clobbered by xAI session provider");
        assert_eq!(text, "BYOK bearer ok");
        assert_eq!(citations, vec!["https://example.org/byok".to_string()]);
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer vertex-tok")
        );
    }

    // ── Kernel #8 (`resolve_web_search_route` + `decide_web_search_grounding_outcome`) ──
    // Enforces U1-U5 (`GeminiUtilityRouting.tla`) and kills >= 6 planted mutants.

    fn assert_kernel_8_invariants(
        route_fn: fn(bool, Option<UtilityApiBackend>, UtilityAuthScheme) -> WebSearchRoute,
        grounding_fn: fn(bool, bool, bool, bool) -> WebSearchGroundingOutcome,
    ) -> Result<(), &'static str> {
        let backends = [
            None,
            Some(UtilityApiBackend::ChatCompletions),
            Some(UtilityApiBackend::Responses),
            Some(UtilityApiBackend::Messages),
            Some(UtilityApiBackend::GenerateContent),
            Some(UtilityApiBackend::Interactions),
        ];
        let schemes = [
            UtilityAuthScheme::Bearer,
            UtilityAuthScheme::XApiKey,
            UtilityAuthScheme::XGoogApiKey,
        ];
        for &is_gemini in &[false, true] {
            for &cfg_backend in &backends {
                for &scheme in &schemes {
                    let decision = route_fn(is_gemini, cfg_backend, scheme);
                    // U1: Non-Gemini keeps legacy /responses
                    if !is_gemini && decision.wire != WebSearchWire::LegacyResponses {
                        return Err("U1 violated: non-Gemini routed away from LegacyResponses");
                    }
                    // U2: Gemini never falls into LegacyResponses
                    if is_gemini && decision.wire == WebSearchWire::LegacyResponses {
                        return Err("U2 violated: Gemini routed to LegacyResponses");
                    }
                    // U3: Explicit GenerateContent preserved for Gemini
                    if is_gemini
                        && cfg_backend == Some(UtilityApiBackend::GenerateContent)
                        && decision.wire != WebSearchWire::GeminiGenerateContent
                    {
                        return Err("U3 violated: explicit GenerateContent not preserved");
                    }
                    // Gemini default / Interactions / other routes to Interactions
                    if is_gemini
                        && cfg_backend != Some(UtilityApiBackend::GenerateContent)
                        && decision.wire != WebSearchWire::GeminiInteractions
                    {
                        return Err("U2 violated: Gemini default did not route to Interactions");
                    }
                    // U4: AuthScheme strictly honored
                    if decision.auth_scheme != scheme {
                        return Err("U4 violated: auth_scheme mutated");
                    }
                }
            }
        }
        // U5: NoUngroundedFalseGreen
        for &first_max in &[false, true] {
            if grounding_fn(false, first_max, false, true) != WebSearchGroundingOutcome::NoResults {
                return Err("U5 violated: ungrounded returned results");
            }
            if grounding_fn(false, first_max, true, false) != WebSearchGroundingOutcome::NoResults {
                return Err("U5 violated: empty-text retry returned results");
            }
        }
        if grounding_fn(true, false, false, false) != WebSearchGroundingOutcome::ReturnResults {
            return Err("grounded first attempt rejected");
        }
        if grounding_fn(true, true, false, false) != WebSearchGroundingOutcome::NoResults {
            return Err("MAX_TOKENS first attempt without grounded retry returned results");
        }
        if grounding_fn(false, false, true, true) != WebSearchGroundingOutcome::ReturnResults {
            return Err("grounded retry with text rejected");
        }
        if grounding_fn(true, true, true, true) != WebSearchGroundingOutcome::ReturnResults {
            return Err("MAX_TOKENS first attempt with grounded retry rejected");
        }
        Ok(())
    }

    #[test]
    fn kernel_8_web_search_route_and_grounding_satisfy_u1_through_u5() {
        assert_kernel_8_invariants(
            resolve_web_search_route,
            decide_web_search_grounding_outcome,
        )
        .expect("Kernel #8 must satisfy U1-U5 exhaustively");
    }

    #[test]
    fn kernel_8_kills_six_mutants() {
        // Mutant 1 (GUR_m_ws_non_gemini): route non-Gemini to Interactions -> violates U1
        fn mut_non_gemini_to_interactions(
            is_gemini: bool,
            cfg_backend: Option<UtilityApiBackend>,
            auth_scheme: UtilityAuthScheme,
        ) -> WebSearchRoute {
            let mut r = resolve_web_search_route(is_gemini, cfg_backend, auth_scheme);
            if !is_gemini {
                r.wire = WebSearchWire::GeminiInteractions;
            }
            r
        }
        assert!(
            assert_kernel_8_invariants(
                mut_non_gemini_to_interactions,
                decide_web_search_grounding_outcome,
            )
            .is_err(),
            "Mutant 1 (ws_non_gemini_to_interactions) must be killed"
        );

        // Mutant 2 (GUR_m_ws_bearer_xgoog): force Bearer on XGoogApiKey -> violates U4
        fn mut_force_bearer_on_xgoog(
            is_gemini: bool,
            cfg_backend: Option<UtilityApiBackend>,
            auth_scheme: UtilityAuthScheme,
        ) -> WebSearchRoute {
            let mut r = resolve_web_search_route(is_gemini, cfg_backend, auth_scheme);
            if auth_scheme == UtilityAuthScheme::XGoogApiKey {
                r.auth_scheme = UtilityAuthScheme::Bearer;
            }
            r
        }
        assert!(
            assert_kernel_8_invariants(
                mut_force_bearer_on_xgoog,
                decide_web_search_grounding_outcome,
            )
            .is_err(),
            "Mutant 2 (ws_force_bearer_on_xgoog) must be killed"
        );

        // Mutant 3 (GUR_m_ws_hidden_resp): Gemini None/Responses falls to LegacyResponses -> violates U2
        fn mut_hidden_default_responses(
            is_gemini: bool,
            cfg_backend: Option<UtilityApiBackend>,
            auth_scheme: UtilityAuthScheme,
        ) -> WebSearchRoute {
            let mut r = resolve_web_search_route(is_gemini, cfg_backend, auth_scheme);
            if is_gemini && cfg_backend.is_none() {
                r.wire = WebSearchWire::LegacyResponses;
            }
            r
        }
        assert!(
            assert_kernel_8_invariants(
                mut_hidden_default_responses,
                decide_web_search_grounding_outcome,
            )
            .is_err(),
            "Mutant 3 (ws_hidden_default_responses) must be killed"
        );

        // Mutant 4 (GUR_m_ws_gc_forced): force explicit GenerateContent to Interactions -> violates U3
        fn mut_gc_forced_to_interactions(
            is_gemini: bool,
            cfg_backend: Option<UtilityApiBackend>,
            auth_scheme: UtilityAuthScheme,
        ) -> WebSearchRoute {
            let mut r = resolve_web_search_route(is_gemini, cfg_backend, auth_scheme);
            if is_gemini && cfg_backend == Some(UtilityApiBackend::GenerateContent) {
                r.wire = WebSearchWire::GeminiInteractions;
            }
            r
        }
        assert!(
            assert_kernel_8_invariants(
                mut_gc_forced_to_interactions,
                decide_web_search_grounding_outcome,
            )
            .is_err(),
            "Mutant 4 (ws_gc_forced_to_interactions) must be killed"
        );

        // Mutant 5 (GUR_m_ws_false_green): return results when both attempts ungrounded -> violates U5
        fn mut_ungrounded_false_green(
            _first_grounded: bool,
            _first_max_tokens: bool,
            _retry_grounded: bool,
            _retry_has_text: bool,
        ) -> WebSearchGroundingOutcome {
            WebSearchGroundingOutcome::ReturnResults
        }
        assert!(
            assert_kernel_8_invariants(resolve_web_search_route, mut_ungrounded_false_green)
                .is_err(),
            "Mutant 5 (ws_ungrounded_false_green) must be killed"
        );

        // Mutant 6: explicit GenerateContent on non-Gemini leaks off LegacyResponses -> violates U1
        fn mut_non_gemini_forced_gc(
            is_gemini: bool,
            cfg_backend: Option<UtilityApiBackend>,
            auth_scheme: UtilityAuthScheme,
        ) -> WebSearchRoute {
            if cfg_backend == Some(UtilityApiBackend::GenerateContent) {
                return WebSearchRoute {
                    wire: WebSearchWire::GeminiGenerateContent,
                    auth_scheme,
                };
            }
            resolve_web_search_route(is_gemini, cfg_backend, auth_scheme)
        }
        assert!(
            assert_kernel_8_invariants(
                mut_non_gemini_forced_gc,
                decide_web_search_grounding_outcome,
            )
            .is_err(),
            "Mutant 6 (ws_non_gemini_forced_gc) must be killed"
        );
    }
}
