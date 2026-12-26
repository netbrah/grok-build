//! [`SamplerConfig`] is the per-request configuration handed to the sampler.
//! It deliberately does **not** alias `xai_grok_sampling_types::SamplingConfig`.
//! Aliasing would pull transitive dependencies on shell-specific types (`xai-grok-tools`, etc.) into the sampler crate.

use std::num::NonZeroU64;
use std::path::PathBuf;

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use xai_grok_sampling_types::{
    ApiBackend, CompactionAtTokens, CompactionsRemaining, ConversationGroupId,
    DoomLoopRecoveryPolicy, ReasoningEffort, ReasoningSummary,
};

use crate::attribution::SharedAttributionCallback;
use crate::retry::{DEFAULT_MAX_RETRIES, RATE_LIMIT_RETRY_THRESHOLD};

pub use crate::beta::SessionBetas;
pub use xai_grok_sampling_types::AuthScheme;

pub use xai_grok_shell_base::provider::RequestCompression;

/// Created by the shell from a real child session, never from header overrides.
#[derive(Debug, Clone)]
pub struct CodexChild {
    pub parent_thread_id: String,
    pub window_id: String,
}

/// Rollout-configurable timings and opt-in flags for OpenAI Responses WebSocket v2 transport.
/// Ephemeral transport policy; never persisted in SessionJournal v2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ResponsesWsConfig {
    /// Opt-in flag enabling Responses WebSocket v2 transport on eligible routes (default `false`).
    pub enabled: bool,
    /// Opt-in flag enabling `generate=false` WebSocket prewarm before Turn 1 (default `false`).
    pub prewarm_enabled: bool,
    /// WebSocket handshake + connect timeout in milliseconds (default `15_000`).
    pub connect_timeout_ms: u64,
    /// Maximum wait on Turn 1 connect before falling back cleanly to HTTP SSE (default `1_500`).
    pub turn_connect_wait_ms: u64,
    /// Idle close timeout when no turn or tool execution is active (default `180_000`).
    pub idle_close_ms: u64,
    /// Idle close timeout while awaiting local tool execution outputs (default `600_000`).
    pub tool_wait_idle_close_ms: u64,
    /// WebSocket ping keepalive interval sent only during active turns or tool wait (default `30_000`).
    pub ping_interval_ms: u64,
    /// Pre-output transport failure ceiling before disabling WS for the remainder of the session (default `2`).
    pub max_transport_failures: u32,
    /// Maximum WebSocket `response.create` frames per turn including warmup and pre-output reconnects (default `2`).
    pub max_ws_creates_per_turn: u32,
}

impl Default for ResponsesWsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            prewarm_enabled: false,
            connect_timeout_ms: 15_000,
            turn_connect_wait_ms: 1_500,
            idle_close_ms: 180_000,
            tool_wait_idle_close_ms: 600_000,
            ping_interval_ms: 30_000,
            max_transport_failures: 2,
            max_ws_creates_per_turn: 2,
        }
    }
}

/// All knobs that control a single sampling request.
/// Auth is selected separately via `auth_scheme`, while `api_backend` controls only the request/response protocol shape.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SamplerConfig {
    #[serde(skip)]
    pub session_betas: SessionBetas,
    #[serde(skip)]
    pub codex_child: Option<CodexChild>,
    #[serde(skip)]
    pub route: Option<std::sync::Arc<xai_grok_shell_base::provider::ModelBinding>>,
    pub api_key: Option<String>,
    pub base_url: String,
    /// Resolved local directory for this model's mTLS client identity.
    #[serde(default)]
    pub mtls_cert_dir: Option<PathBuf>,
    pub model: String,
    pub max_completion_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub api_backend: ApiBackend,
    #[serde(default)]
    pub auth_scheme: AuthScheme,
    #[serde(default)]
    pub request_compression: RequestCompression,
    /// Extra request headers applied verbatim. The sampler never inspects the URL to derive headers.
    /// Callers (the session) inject proxy auth and other access headers here before constructing the config.
    pub extra_headers: IndexMap<String, String>,
    /// Additional Responses API `include` values not represented by the typed client.
    #[serde(default)]
    pub extra_response_includes: Vec<String>,
    /// Query parameters folded into every request URL (percent-encoded).
    #[serde(default)]
    pub query_params: IndexMap<String, String>,
    /// Header name to environment variable, resolved into request headers at client build and never persisted.
    #[serde(default)]
    pub env_http_headers: IndexMap<String, String>,
    /// Total context window size in tokens.
    /// The sampler does not enforce it; the session uses it for compaction decisions.
    pub context_window: u64,
    /// Provider request-body cap, already defaulted from `api_backend` by model resolution; `None` budgets to 50 MiB.
    #[serde(default)]
    pub max_request_bytes: Option<NonZeroU64>,
    pub force_http1: bool,
    pub max_retries: Option<u32>,
    /// Total-attempt ceiling for rate-limited requests.
    /// `None` keeps the actor's [`RetryPolicy::rate_limit_retry_threshold`].
    #[serde(default)]
    pub rate_limit_retry_threshold: Option<u32>,
    pub stream_tool_calls: bool,
    pub idle_timeout_secs: Option<u64>,

    // Reasoning effort
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Overrides the Responses API `reasoning.summary` the request builder sets; `None` leaves it as built.
    #[serde(default)]
    pub reasoning_summary: Option<ReasoningSummary>,

    /// Provider family for this model (e.g. "xai", "codex"). Gates provider-specific
    /// request patches (Codex instruction roles, max/ultra wire mapping, multi-agent v2).
    /// `None` means xAI-default behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_family: Option<xai_grok_sampling_types::ModelFamily>,

    /// True when the target backend enforces the strict OpenAI/Azure
    /// Responses input schema: replayed `reasoning` items whose `content`
    /// array is non-empty 400 with `array_above_max_length` (REPLAY-1).
    /// Gates the provider-seam input projection; `false` (default) keeps the
    /// replay byte-identical for lenient (vLLM-dialect) backends.
    #[serde(default)]
    pub strict_responses_input: bool,
    /// True when the row must rewrite `input_text`/`output_text` content
    /// parts to `"text"` for a Responses shim that rejects the native part
    /// types (apex-ayl.77 E2 ruling R-B, binding flag spec). Opt-in only: no
    /// model family implies it, and a row without it keeps the spec parts.
    #[serde(default)]
    pub normalize_content_types: bool,
    /// Menu-derived wire value for a locally-carried `ultra` (PROACTIVE-ULTRA-1 /
    /// apex-ayl.86, ruling R-MENU-DERIVED): the highest advertised menu tier below
    /// `ultra` (canonical effort order); `None` when the model advertises no menu
    /// (or no non-ultra tier) — the egress then falls back to wire "max".
    /// Resolved by the shell at the .59 seed gate; consumed by
    /// `provider::patch_responses_request` (AXIS 1). Not a flag: it is derived
    /// MENU DATA.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ultra_wire_effort: Option<ReasoningEffort>,

    // Client identity
    pub origin_client: Option<OriginClientInfo>,
    pub client_identifier: Option<String>,
    pub deployment_id: Option<String>,
    pub user_id: Option<String>,
    /// Stable root conversation identifier emitted as `x-grok-conv-group-id`.
    #[serde(default)]
    pub conversation_group_id: Option<ConversationGroupId>,
    pub client_version: Option<String>,

    /// Hook invoked on every 401 response with the bearer that was actually sent on the wire.
    /// Implementations typically compare it against a live credential source to tell a stale token from a server-rejected live one.
    /// `None` (default) is a no-op; the 401 arm still returns `SamplingError::Auth`.
    #[serde(skip)]
    pub attribution_callback: Option<SharedAttributionCallback>,

    /// Resolves a fresh bearer for each request. `None` uses the construction-time `api_key`.
    #[serde(skip)]
    pub bearer_resolver: Option<SharedBearerResolver>,

    #[serde(default)]
    pub supports_backend_search: bool,

    /// Per-model config for the `x-compactions-remaining` header; `None` disables it.
    #[serde(default)]
    pub compactions_remaining: Option<CompactionsRemaining>,

    /// Per-model config for the `x-compaction-at` header; `None` disables it.
    #[serde(default)]
    pub compaction_at_tokens: Option<CompactionAtTokens>,

    /// Messages-wire stable-head cache retention tier ("5m" or "1h");
    /// `None` = the wire default 5m. Validated at the config layer
    /// (unknown values are refused and mapped to None there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<String>,

    /// Messages-wire older-assistant thinking replay policy
    /// (apex-ayl.108.1); `None` (default) = all-older cap-aware verbatim
    /// replay, `"off"` = the legacy one-request strip (xli S-031 parity).
    /// Validated at the config layer (the closed value set {None, "off"} —
    /// unknown values are refused and mapped to None there).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_replay: Option<String>,

    /// Server-side doom-loop check policy; `None` disables it.
    /// It also absorbs the reported trigger events (unlike environment headers in [`Self::extra_headers`], this gates the client's decode behavior).
    #[serde(default)]
    pub doom_loop_recovery: Option<DoomLoopRecoveryPolicy>,

    /// Per-request header injector (e.g. OTel traceparent). Called in `post()`.
    #[serde(skip)]
    pub header_injector: Option<SharedHeaderInjector>,

    /// Top-k sampling (docs GA L3060); row key `top_k` (u32 scalar),
    /// resolved by the shell (MGW F2, apex-ayl.113). `None` = absent on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    /// Custom stop strings (docs GA L1246); row key `stop_sequences` is a
    /// comma-separated string, split + trimmed at config resolution
    /// (empty/whitespace → `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,
    /// Row opt-in: disable parallel tool use (F5, apex-ayl.114); row key
    /// `disable_parallel_tool_use` (bool). Nested into `tool_choice` on the
    /// messages wire by the producer. `None` = toggle absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_parallel_tool_use: Option<bool>,
    /// Row opt-in: per-tool cache breakpoint (F5, apex-ayl.114); the PLURAL
    /// row key `tools_cache_breakpoint` (`off` | `last`) resolves to
    /// `Option<ToolCacheBreakpoint>` at config resolution
    /// (`off`/absent ⇒ `None`). SINGULAR field — do not unify.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_cache_breakpoint: Option<xai_grok_sampling_types::conversation::ToolCacheBreakpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_search_variants: Option<xai_grok_sampling_types::ToolSearchVariants>,
    /// Config-selected server-tool union members (canonical dated type
    /// strings; the shell row key is the comma-separated STRING
    /// `server_tools`, resolved at config resolution) (MSGW F1, apex-ayl.115).
    /// `None` = no members (absent on the wire).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_tools: Option<Vec<String>>,
    /// Remote MCP server declarations (BETA shape, pre-wire form; the ST
    /// `McpServerDecl` type rides the carrier — no mirror type).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<xai_grok_sampling_types::messages::McpServerDecl>>,
    /// Names an `mcp_servers` entry; pairs with the "mcp_toolset" member
    /// (the config layer hard-refuses a pairing violation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_toolset_server: Option<String>,
    /// True only when this sampler's credential came from the active xAI IdP
    /// session (`AuthType::SessionToken`) rather than a model-owned key/provider
    /// or ambient API key. Skipped by serde/JsonSchema so config schema is unchanged.
    #[serde(skip)]
    pub uses_session_token: bool,
    /// Rollout-configurable OpenAI Responses WebSocket v2 transport settings (ephemeral, never persisted in journals).
    #[serde(default)]
    pub ws_config: ResponsesWsConfig,
}

impl Default for SamplerConfig {
    /// Empty defaults so callers can use `..Default::default()` and new fields don't ripple through every literal site.
    fn default() -> Self {
        Self {
            api_key: None,
            base_url: String::new(),
            mtls_cert_dir: None,
            model: String::new(),
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            api_backend: ApiBackend::default(),
            auth_scheme: AuthScheme::default(),
            request_compression: RequestCompression::default(),
            extra_headers: IndexMap::new(),
            extra_response_includes: Vec::new(),
            query_params: IndexMap::new(),
            env_http_headers: IndexMap::new(),
            context_window: 0,
            max_request_bytes: None,
            force_http1: false,
            max_retries: None,
            rate_limit_retry_threshold: None,
            stream_tool_calls: false,
            idle_timeout_secs: None,
            reasoning_effort: None,
            reasoning_summary: None,
            origin_client: None,
            client_identifier: None,
            deployment_id: None,
            user_id: None,
            conversation_group_id: None,
            client_version: None,
            attribution_callback: None,
            bearer_resolver: None,
            supports_backend_search: false,
            compactions_remaining: None,
            compaction_at_tokens: None,
            cache_ttl: None,
            thinking_replay: None,
            doom_loop_recovery: None,
            header_injector: None,
            model_family: None,
            strict_responses_input: false,
            normalize_content_types: false,
            ultra_wire_effort: None,
            top_k: None,
            stop_sequences: None,
            disable_parallel_tool_use: None,
            tool_cache_breakpoint: None,
            tool_search_variants: None,
            server_tools: None,
            mcp_servers: None,
            mcp_toolset_server: None,
            session_betas: SessionBetas::default(),
            codex_child: None,
            route: None,
            uses_session_token: false,
            ws_config: ResponsesWsConfig::default(),
        }
    }
}

/// Cheap sync read of the current bearer for [`SamplerConfig::bearer_resolver`].
pub trait BearerResolver: Send + Sync + std::fmt::Debug {
    /// A plan must supply its kind-bound cache for both final authorization and revocation.
    fn leased_credential(&self) -> Option<&xai_grok_auth::LeasedCredentialProvider> {
        None
    }

    fn is_leased_credential(&self) -> bool {
        self.leased_credential().is_some()
    }

    /// Live account credentials require an independently verified HTTPS origin.
    fn is_session_token(&self) -> bool {
        false
    }

    /// Stable, nonsecret identity of the authority that owns this bearer.
    /// Unknown identity cannot establish compatibility for opaque history.
    fn replay_account_scope(&self) -> Option<String> {
        None
    }

    fn current_bearer(&self) -> Option<String>;

    /// Awaited by the client right before it stamps a request; [`Self::current_bearer`] is read afterwards.
    /// A resolver that can renew its bearer does so here when the cached one would not survive the send, so the request never leaves with no credential.
    /// Default: no-op.
    fn prepare_for_send(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }

    /// Re-check destination trust on every HTTP send (used by leased routes to enforce fixed-origin pinning).
    fn permits_destination(&self, _url: &str) -> bool {
        true
    }

    /// Invalidate any cached leased token (for example on `subscription_sharing_invalid_user`).
    fn invalidate_cached_lease(&self) {
        if let Some(lease) = self.leased_credential() {
            lease.invalidate_cached_lease();
        }
    }
}

impl BearerResolver for xai_grok_auth::LeasedCredentialProvider {
    fn leased_credential(&self) -> Option<&Self> {
        Some(self)
    }

    fn current_bearer(&self) -> Option<String> {
        self.authorize_destination(self.kind().expected_origin())
            .ok()
    }

    fn permits_destination(&self, url: &str) -> bool {
        xai_grok_auth::validate_leased_destination(self.kind(), url).is_ok()
    }
}

pub type SharedBearerResolver = std::sync::Arc<dyn BearerResolver>;

/// Host trace hooks for the per-attempt HTTP span; the sampler has no OpenTelemetry dependency.
pub trait HeaderInjector: Send + Sync + std::fmt::Debug {
    fn inject(&self, headers: &mut reqwest::header::HeaderMap);

    /// Runs right after each streaming HTTP span is created and before it has children.
    /// Default: no-op.
    fn set_span_parent(&self, _span: &tracing::Span, _traceparent: &str) {}
}

pub type SharedHeaderInjector = std::sync::Arc<dyn HeaderInjector>;

/// Retry knobs for the sampler's internal transport-error retry loop.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryPolicy {
    pub max_retries: u32,
    /// Total-attempt ceiling for rate-limited requests before escalating to the caller.
    /// Lower than `max_retries` because rate-limit waits can be long.
    pub rate_limit_retry_threshold: u32,
    #[serde(default)]
    pub retry_only_before_output: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_MAX_RETRIES,
            rate_limit_retry_threshold: RATE_LIMIT_RETRY_THRESHOLD,
            retry_only_before_output: false,
        }
    }
}

/// Identity of the client that originated the request, used for User-Agent rendering.
/// The shell layer composes this with platform info into a final UA string.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OriginClientInfo {
    pub product: String,
    pub version: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Configs serialized before the field existed must keep deserializing.
    #[test]
    fn config_without_doom_loop_recovery_deserializes_to_none() {
        let mut stripped = serde_json::to_value(SamplerConfig::default()).unwrap();
        let object = stripped.as_object_mut().unwrap();
        object.remove("doom_loop_recovery");
        object.remove("extra_response_includes");
        object.remove("mtls_cert_dir");
        object.remove("rate_limit_retry_threshold");
        let config: SamplerConfig = serde_json::from_value(stripped).unwrap();
        assert!(config.doom_loop_recovery.is_none());
        assert!(config.extra_response_includes.is_empty());
        assert!(config.mtls_cert_dir.is_none());
        assert!(config.rate_limit_retry_threshold.is_none());

        let with_policy = SamplerConfig {
            doom_loop_recovery: Some(DoomLoopRecoveryPolicy {
                max_threshold: 8,
                max_retries: 2,
                ..Default::default()
            }),
            ..Default::default()
        };
        let round_tripped: SamplerConfig =
            serde_json::from_value(serde_json::to_value(&with_policy).unwrap()).unwrap();
        assert_eq!(
            round_tripped.doom_loop_recovery,
            with_policy.doom_loop_recovery
        );
    }
}
