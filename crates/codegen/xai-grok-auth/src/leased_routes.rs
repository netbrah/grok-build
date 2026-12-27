//! Opt-in leased OAuth routes (`ChatGptPlan` and `CopilotPlan`).
//!
//! Security contract:
//! - Strictly opt-in: never selected implicitly from environment variables or fallback chains.
//! - Fixed HTTPS origin pinning re-checked on every HTTP send via `AuthCredentialProvider::permits_destination`.
//! - Zero silent fallback: origin mismatch, lease failure, or 401/403/refusal returns `LeasedRouteError`
//!   directly and never downgrades to BYOK API keys, xAI session tokens, or `OpenAiProxy`.

use std::sync::{Arc, RwLock};

use reqwest::RequestBuilder;
use url::Url;

use crate::{AuthCredentialProvider, CredentialSnapshot, HttpAuth};

pub const CHATGPT_PLAN_ORIGIN: &str = "https://api.openai.com/v1";
pub const COPILOT_PLAN_ORIGIN: &str = "https://api.githubcopilot.com";

pub const COPILOT_INTEGRATION_ID_HEADER: &str = "Copilot-Integration-Id";
pub const COPILOT_INTEGRATION_ID_VALUE: &str = "copilot-developer-cli";

/// Exact 16 preview-unsupported OpenAI Responses top-level keys stripped on `ChatGptPlan`
/// before `outbound_lint_gate`.
pub const CHATGPT_PLAN_STRIPPED_RESPONSES_KEYS: [&str; 16] = [
    "background",
    "conversation",
    "max_output_tokens",
    "max_tool_calls",
    "metadata",
    "moderation",
    "multi_agent",
    "previous_response_id",
    "prompt",
    "prompt_cache_retention",
    "safety_identifier",
    "temperature",
    "top_logprobs",
    "top_p",
    "truncation",
    "user",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeasedRouteKind {
    ChatGptPlan,
    CopilotPlan,
}

impl LeasedRouteKind {
    pub const fn expected_origin(self) -> &'static str {
        match self {
            Self::ChatGptPlan => CHATGPT_PLAN_ORIGIN,
            Self::CopilotPlan => COPILOT_PLAN_ORIGIN,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatGptPlan => "chat_gpt_plan",
            Self::CopilotPlan => "copilot_plan",
        }
    }
}

/// The 6 non-retryable terminal `subscription_sharing_*` refusal codes on `ChatGptPlan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubscriptionSharingRefusal {
    UsageLimitExceeded,
    UserNotEligible,
    UsageUnavailable,
    UnsupportedCapability,
    RouteNotSupported,
    InvalidUser,
}

impl SubscriptionSharingRefusal {
    pub fn parse(code: &str) -> Option<Self> {
        match code.trim() {
            "subscription_sharing_usage_limit_exceeded" => Some(Self::UsageLimitExceeded),
            "subscription_sharing_user_not_eligible" => Some(Self::UserNotEligible),
            "subscription_sharing_usage_unavailable" => Some(Self::UsageUnavailable),
            "subscription_sharing_unsupported_capability" => Some(Self::UnsupportedCapability),
            "subscription_sharing_route_not_supported" => Some(Self::RouteNotSupported),
            "subscription_sharing_invalid_user" => Some(Self::InvalidUser),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UsageLimitExceeded => "subscription_sharing_usage_limit_exceeded",
            Self::UserNotEligible => "subscription_sharing_user_not_eligible",
            Self::UsageUnavailable => "subscription_sharing_usage_unavailable",
            Self::UnsupportedCapability => "subscription_sharing_unsupported_capability",
            Self::RouteNotSupported => "subscription_sharing_route_not_supported",
            Self::InvalidUser => "subscription_sharing_invalid_user",
        }
    }

    /// `subscription_sharing_invalid_user` invalidates the cached lease token immediately.
    pub const fn invalidates_cached_lease(self) -> bool {
        matches!(self, Self::InvalidUser)
    }

    /// Extract a `subscription_sharing_*` error code from a JSON error envelope.
    pub fn parse_from_body(bytes: &[u8]) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        for pointer in [
            "/error/code",
            "/error/type",
            "/code",
            "/response/error/code",
            "/response/error/type",
        ] {
            if let Some(code) = value.pointer(pointer).and_then(serde_json::Value::as_str)
                && let Some(parsed) = Self::parse(code)
            {
                return Some(parsed);
            }
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LeasedRouteError {
    #[error(
        "leased route `{kind:?}` rejected destination `{destination}`: expected pinned origin `{expected}`"
    )]
    OriginMismatch {
        kind: LeasedRouteKind,
        destination: String,
        expected: &'static str,
    },
    #[error("leased route `{kind:?}` token lease failed: {reason}")]
    LeaseFailed {
        kind: LeasedRouteKind,
        reason: String,
    },
    #[error("leased route `{kind:?}` authorization rejected (HTTP {status}): {message}")]
    Unauthorized {
        kind: LeasedRouteKind,
        status: u16,
        message: String,
    },
    #[error("leased route `{kind:?}` terminal refusal `{code}`: {message}")]
    Refusal {
        kind: LeasedRouteKind,
        code: String,
        message: String,
    },
}

/// Strictly validate that `url` matches the exact fixed HTTPS origin for `kind`
/// with default port 443 and zero embedded userinfo, query string, or fragment.
pub fn validate_leased_destination(kind: LeasedRouteKind, url: &str) -> Result<(), LeasedRouteError> {
    let parsed = Url::parse(url);
    let mismatch = || LeasedRouteError::OriginMismatch {
        kind,
        destination: parsed.as_ref().map_or_else(
            |_| "<invalid url>".to_owned(),
            |url| url.origin().ascii_serialization(),
        ),
        expected: kind.expected_origin(),
    };
    let parsed = parsed.as_ref().map_err(|_| mismatch())?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(mismatch());
    }
    match kind {
        LeasedRouteKind::ChatGptPlan => {
            if parsed.host_str() != Some("api.openai.com") {
                return Err(mismatch());
            }
            let path = parsed.path();
            if path != "/v1" && !path.starts_with("/v1/") {
                return Err(mismatch());
            }
        }
        LeasedRouteKind::CopilotPlan => {
            if parsed.host_str() != Some("api.githubcopilot.com") {
                return Err(mismatch());
            }
        }
    }
    Ok(())
}

/// Strip all 16 preview-unsupported OpenAI Responses top-level keys for `ChatGptPlan`
/// before `outbound_lint_gate`.
pub fn strip_chatgpt_plan_responses_keys(body: &mut serde_json::Value) {
    if let Some(obj) = body.as_object_mut() {
        for key in CHATGPT_PLAN_STRIPPED_RESPONSES_KEYS {
            obj.remove(key);
        }
    }
}

/// Explicit wire backend split for `CopilotPlan`:
/// - OpenAI + Grok models -> Responses (omitting `reasoning.summary` on Grok)
/// - Anthropic + Gemini + third-party models -> Chat Completions (preserving Gemini `thought_signature`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopilotWireBackend {
    Responses { omit_reasoning_summary: bool },
    ChatCompletions { preserve_thought_signature: bool },
}

pub fn copilot_backend_for_model(model: &str) -> CopilotWireBackend {
    let lower = model.trim().to_ascii_lowercase();
    let slug = lower.rsplit('/').next().unwrap_or(lower.as_str());
    if slug.starts_with("grok") || lower.starts_with("xai/") {
        return CopilotWireBackend::Responses {
            omit_reasoning_summary: true,
        };
    }
    if slug.starts_with("gpt-")
        || slug.starts_with("codex")
        || slug.starts_with("o1")
        || slug.starts_with("o3")
        || slug.starts_with("o4")
        || lower.starts_with("openai/")
    {
        return CopilotWireBackend::Responses {
            omit_reasoning_summary: false,
        };
    }
    let is_gemini = slug.starts_with("gemini") || lower.starts_with("google/");
    CopilotWireBackend::ChatCompletions {
        preserve_thought_signature: is_gemini,
    }
}

/// Opt-in leased OAuth credential provider that re-checks fixed-origin pinning on every HTTP send
/// and invalidates its cached lease token on `subscription_sharing_invalid_user`.
pub struct LeasedCredentialProvider {
    kind: LeasedRouteKind,
    cached_token: Arc<RwLock<Option<String>>>,
}

impl std::fmt::Debug for LeasedCredentialProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeasedCredentialProvider")
            .field("kind", &self.kind)
            .field("has_token", &self.has_usable_credential())
            .finish()
    }
}

impl LeasedCredentialProvider {
    pub fn new(kind: LeasedRouteKind, initial_token: Option<String>) -> Self {
        Self {
            kind,
            cached_token: Arc::new(RwLock::new(initial_token.filter(|t| !t.trim().is_empty()))),
        }
    }

    pub const fn kind(&self) -> LeasedRouteKind {
        self.kind
    }

    pub fn set_lease_token(&self, token: Option<String>) {
        if let Ok(mut slot) = self.cached_token.write() {
            *slot = token.filter(|t| !t.trim().is_empty());
        }
    }

    pub fn invalidate_cached_lease(&self) {
        self.set_lease_token(None);
    }

    /// Acquire a validated bearer token for `destination`, failing closed with `LeasedRouteError`
    /// on origin mismatch or missing lease token (zero fallback).
    pub fn authorize_destination(&self, destination: &str) -> Result<String, LeasedRouteError> {
        validate_leased_destination(self.kind, destination)?;
        self.cached_token
            .read()
            .ok()
            .and_then(|slot| slot.clone())
            .ok_or_else(|| LeasedRouteError::LeaseFailed {
                kind: self.kind,
                reason: "no active leased credential available".to_owned(),
            })
    }

    /// Classify an HTTP error response on a leased route into a non-retryable `LeasedRouteError`
    /// and invalidate the cached lease token on `subscription_sharing_invalid_user`.
    pub fn classify_http_error(&self, status: u16, body: &[u8]) -> Option<LeasedRouteError> {
        if self.kind == LeasedRouteKind::ChatGptPlan
            && let Some(refusal) = SubscriptionSharingRefusal::parse_from_body(body)
        {
            if refusal.invalidates_cached_lease() {
                self.invalidate_cached_lease();
            }
            return Some(LeasedRouteError::Refusal {
                kind: self.kind,
                code: refusal.as_str().to_owned(),
                message: format!(
                    "ChatGptPlan request refused with non-retryable code `{}`",
                    refusal.as_str()
                ),
            });
        }
        if matches!(status, 401 | 403) {
            return Some(LeasedRouteError::Unauthorized {
                kind: self.kind,
                status,
                message: String::from_utf8_lossy(body).trim().to_owned(),
            });
        }
        None
    }
}

impl HttpAuth for LeasedCredentialProvider {
    fn apply(&self, builder: RequestBuilder, base_url: &str) -> RequestBuilder {
        // Fail closed: never stamp leased OAuth bearer tokens onto a non-pinned origin.
        if validate_leased_destination(self.kind, base_url).is_err() {
            return builder;
        }
        let token = self.cached_token.read().ok().and_then(|slot| slot.clone());
        match token {
            Some(bearer) => builder.bearer_auth(bearer),
            None => builder,
        }
    }
}

#[async_trait::async_trait]
impl AuthCredentialProvider for LeasedCredentialProvider {
    fn snapshot(&self) -> CredentialSnapshot {
        CredentialSnapshot {
            token: self.cached_token.read().ok().and_then(|slot| slot.clone()),
            ..Default::default()
        }
    }

    fn permits_destination(&self, url: &str) -> bool {
        validate_leased_destination(self.kind, url).is_ok()
    }

    async fn refresh_after_unauthorized(&self) -> bool {
        // Leased routes fail closed on 401/403 with zero silent fallback.
        false
    }

    fn needs_token_auth_header(&self) -> bool {
        false
    }

    fn has_usable_credential(&self) -> bool {
        self.cached_token
            .read()
            .ok()
            .is_some_and(|slot| slot.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mismatch_does_not_retain_credentials_or_invalid_input() {
        for input in [
            "https://secret:secret@api.openai.com/v1/secret?api_key=secret#secret",
            "not a URL: secret",
        ] {
            let error =
                validate_leased_destination(LeasedRouteKind::ChatGptPlan, input).unwrap_err();
            assert!(!format!("{error} {error:?}").contains("secret"));
        }
    }

    #[test]
    fn validate_leased_destination_enforces_exact_pinned_origins() {
        assert!(
            validate_leased_destination(LeasedRouteKind::ChatGptPlan, "https://api.openai.com/v1")
                .is_ok()
        );
        assert!(
            validate_leased_destination(
                LeasedRouteKind::ChatGptPlan,
                "https://api.openai.com/v1/responses"
            )
            .is_ok()
        );
        assert!(
            validate_leased_destination(
                LeasedRouteKind::CopilotPlan,
                "https://api.githubcopilot.com"
            )
            .is_ok()
        );
        assert!(
            validate_leased_destination(
                LeasedRouteKind::CopilotPlan,
                "https://api.githubcopilot.com/chat/completions"
            )
            .is_ok()
        );

        // Reject HTTP, wrong host, non-default port, userinfo, query, fragment, missing /v1.
        for bad in [
            "http://api.openai.com/v1",
            "https://api.openai.com",
            "https://api.openai.com/v2",
            "https://api.openai.com:8443/v1",
            "https://user@api.openai.com/v1",
            "https://api.openai.com/v1?foo=bar",
            "https://api.openai.com/v1#frag",
            "https://evil.example.com/v1",
        ] {
            assert!(
                matches!(
                    validate_leased_destination(LeasedRouteKind::ChatGptPlan, bad),
                    Err(LeasedRouteError::OriginMismatch { .. })
                ),
                "ChatGptPlan must reject {bad}"
            );
        }

        for bad in [
            "http://api.githubcopilot.com",
            "https://api.githubcopilot.com:8443/responses",
            "https://user:pass@api.githubcopilot.com/responses",
            "https://api.githubcopilot.com/responses?x=1",
            "https://api.githubcopilot.com/responses#frag",
            "https://api.openai.com/v1",
        ] {
            assert!(
                matches!(
                    validate_leased_destination(LeasedRouteKind::CopilotPlan, bad),
                    Err(LeasedRouteError::OriginMismatch { .. })
                ),
                "CopilotPlan must reject {bad}"
            );
        }
    }

    #[test]
    fn strip_chatgpt_plan_removes_all_16_preview_unsupported_keys() {
        let mut body = serde_json::json!({
            "model": "gpt-5",
            "input": [],
            "background": true,
            "conversation": "conv_1",
            "max_output_tokens": 4096,
            "max_tool_calls": 4,
            "metadata": {"k": "v"},
            "moderation": "auto",
            "multi_agent": true,
            "previous_response_id": "resp_1",
            "prompt": {"id": "p"},
            "prompt_cache_retention": "24h",
            "safety_identifier": "safe",
            "temperature": 0.7,
            "top_logprobs": 5,
            "top_p": 0.9,
            "truncation": "auto",
            "user": "u1"
        });
        strip_chatgpt_plan_responses_keys(&mut body);
        let obj = body.as_object().unwrap();
        assert_eq!(obj.len(), 2);
        assert!(obj.contains_key("model"));
        assert!(obj.contains_key("input"));
    }

    #[test]
    fn copilot_model_routing_splits_responses_and_chat_completions() {
        assert_eq!(
            copilot_backend_for_model("gpt-5.4"),
            CopilotWireBackend::Responses {
                omit_reasoning_summary: false
            }
        );
        assert_eq!(
            copilot_backend_for_model("grok-4"),
            CopilotWireBackend::Responses {
                omit_reasoning_summary: true
            }
        );
        assert_eq!(
            copilot_backend_for_model("claude-opus-4-6"),
            CopilotWireBackend::ChatCompletions {
                preserve_thought_signature: false
            }
        );
        assert_eq!(
            copilot_backend_for_model("gemini-2.5-pro"),
            CopilotWireBackend::ChatCompletions {
                preserve_thought_signature: true
            }
        );
    }

    #[test]
    fn subscription_sharing_refusals_classify_all_six_and_invalidate_invalid_user() {
        let provider = LeasedCredentialProvider::new(
            LeasedRouteKind::ChatGptPlan,
            Some("leased-tok-123".into()),
        );
        assert!(provider.permits_destination("https://api.openai.com/v1/responses"));
        assert!(!provider.permits_destination("https://evil.example.com/v1/responses"));
        assert!(provider.has_usable_credential());

        for code in [
            "subscription_sharing_usage_limit_exceeded",
            "subscription_sharing_user_not_eligible",
            "subscription_sharing_usage_unavailable",
            "subscription_sharing_unsupported_capability",
            "subscription_sharing_route_not_supported",
        ] {
            let body = serde_json::json!({"error": {"code": code}}).to_string();
            let err = provider.classify_http_error(403, body.as_bytes()).unwrap();
            assert!(matches!(err, LeasedRouteError::Refusal { code: c, .. } if c == code));
            assert!(
                provider.has_usable_credential(),
                "{code} must not clear lease token"
            );
        }

        let invalid_user =
            serde_json::json!({"error": {"code": "subscription_sharing_invalid_user"}}).to_string();
        let err = provider
            .classify_http_error(403, invalid_user.as_bytes())
            .unwrap();
        assert!(matches!(
            err,
            LeasedRouteError::Refusal { ref code, .. } if code == "subscription_sharing_invalid_user"
        ));
        assert!(
            !provider.has_usable_credential(),
            "subscription_sharing_invalid_user must invalidate cached lease token"
        );
        assert!(matches!(
            provider.authorize_destination("https://api.openai.com/v1/responses"),
            Err(LeasedRouteError::LeaseFailed { .. })
        ));
    }
}
