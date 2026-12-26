use crate::agent::auth_method::ModelByok;
use crate::agent::model_providers::{
    ModelProviderConfig, auth_config_issues, model_provider_auth_name, parse_model_providers,
};
use crate::remote::DEFAULT_CONTEXT_WINDOW;
use crate::{config::StorageMode, sampling::ApiBackend, tools::config::ShellToolsetConfig};
use agent_client_protocol as acp;
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::Arc;
use xai_grok_agent::prompt::skills::SkillsConfig;
use xai_grok_config::{Capability, Distribution};
use xai_grok_login::{AuthManager, GrokComConfig};
use xai_grok_sampler::{AuthScheme, SamplerConfig};
use xai_grok_sampling_types::{
    CONTEXT_WINDOWS_META_KEY, CatalogFamily, CompactionAtTokens, CompactionsRemaining,
    MODEL_NOTICE_META_KEY, ModelNotice, REASONING_EFFORT_META_KEY, REASONING_EFFORTS_META_KEY,
    ReasoningEffort, ReasoningEffortOption, ReasoningSummary, SamplingError, ToolSearchMode,
    context_windows_meta_value, conversation::ToolCacheBreakpoint, is_anthropic_model,
    messages::McpServerDecl, reasoning_effort_meta_value, reasoning_efforts_meta_value,
    resolve_api_backend, resolve_family, resolve_reasoning_efforts,
};
use xai_grok_shell_base::provider::{AuthMethod as ProviderAuth, ModelBinding, ProviderConfig};
use xai_grok_tools::types::compat::{CompatConfig, CompatConfigToml};
/// Determines behavior like relay sync enablement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentMode {
    /// TUI interactive mode: full UI with relay sync support
    Tui,
    /// Headless mode: no UI, connected to relay WebSocket
    Headless,
    /// Stdio mode: JSON-RPC over stdin/stdout
    Stdio,
    /// Server mode: WebSocket server for external clients
    Serve,
    /// Leader mode: IPC server for follower clients
    Leader,
    /// Generic/unknown mode
    #[default]
    Generic,
}
/// Default agent type when the server or user config doesn't specify one.
pub const DEFAULT_AGENT_TYPE: &str = "grok-build-plan";
/// Serde default for `ModelInfo.agent_type` and `ModelEntryConfig.agent_type`.
pub(crate) fn default_agent_type() -> String {
    DEFAULT_AGENT_TYPE.to_owned()
}
/// ZC-APEX-FEATURE-1 (apex-ayl.127): the APEX zero-config deploy build
/// repoints the built-in cli-chat-proxy base at the deployment LLM proxy, so
/// the baked catalog rows (and every proxy-defaulted auxiliary endpoint)
/// target the proxy with no config at all. Stock builds keep the public
/// endpoint.
pub const CLI_CHAT_PROXY_BASE_URL_DEFAULT: &str = xai_grok_config::MODEL_PROXY_BASE_URL_DEFAULT;
/// ZC-APEX-FEATURE-1 (apex-ayl.127, checkpoint 5 / DISAGREE-1): the
/// first-party inference base is repointed the same way. Bundled rows
/// (including the PRE_BAKE_SEED_KEYS rows exempt from the row-aware
/// fills) carry `api_base_url = endpoints.xai_api_base_url`, and the
/// no-config credential fall-through (`read_xai_api_key_env` arm 3)
/// rides it — without this gate the APEX key would be sent to `api.x.ai`
/// in the deploy build (S-a `creds.base_url` assertion pins it).
pub const XAI_API_BASE_URL_DEFAULT: &str = xai_grok_config::MODEL_API_BASE_URL_DEFAULT;
const NO_INLINE_CITATIONS_RESPONSE_INCLUDE: &str = "no_inline_citations";
/// One or more environment variable names that may hold a model API key.
/// Serde `untagged`: accepts a string or an array in TOML/JSON.
/// At resolve time the **first set, non-blank** value wins (e.g. SSH `AcceptEnv LC_*` forwarding of the Bottlerocket token).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum EnvKeys {
    One(String),
    Many(Vec<String>),
}
impl EnvKeys {
    pub fn single(name: impl Into<String>) -> Self {
        Self::One(name.into())
    }
    /// Construct from an ordered list (empty names dropped; one name builds `One`, any other count builds `Many`).
    pub fn new(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let names: Vec<String> = names
            .into_iter()
            .map(Into::into)
            .filter(|s| !s.is_empty())
            .collect();
        match names.as_slice() {
            [] => Self::Many(Vec::new()),
            [_] => Self::One(names.into_iter().next().expect("len 1")),
            _ => Self::Many(names),
        }
    }
    pub fn is_empty(&self) -> bool {
        match self {
            Self::One(s) => s.is_empty(),
            Self::Many(v) => v.is_empty(),
        }
    }
    /// Configured names in priority order.
    pub fn names(&self) -> Vec<&str> {
        match self {
            Self::One(s) => vec![s.as_str()],
            Self::Many(v) => v.iter().map(String::as_str).collect(),
        }
    }
    /// First name only (useful for single-key assertions / display).
    pub fn primary(&self) -> Option<&str> {
        match self {
            Self::One(s) if !s.is_empty() => Some(s.as_str()),
            Self::One(_) => None,
            Self::Many(v) => v.iter().map(String::as_str).find(|s| !s.is_empty()),
        }
    }
    /// Resolve the first set, non-blank process env value among configured names.
    pub(crate) fn resolve_value(&self) -> Option<String> {
        self.resolve_value_with(|name| xai_grok_login::auth_method::read_env_var(name).ok())
    }
    /// Testable resolve with an injected getenv.
    pub(crate) fn resolve_value_with(
        &self,
        mut getenv: impl FnMut(&str) -> Option<String>,
    ) -> Option<String> {
        for name in self.names() {
            if let Some(value) = getenv(name)
                && !value.trim().is_empty()
            {
                return Some(value);
            }
        }
        None
    }
}
/// Semantic equality: compares the ordered name lists, so `One("X")` and `Many(["X"])` (the shape serde produces for `["X"]`) compare equal.
impl PartialEq for EnvKeys {
    fn eq(&self, other: &Self) -> bool {
        self.names() == other.names()
    }
}
impl Eq for EnvKeys {}
impl std::fmt::Display for EnvKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.names().join(", "))
    }
}
/// The default is `context_window`, else the first listed window; the choices keep list order and include it.
pub(crate) fn context_window_choices(
    context_window: Option<NonZeroU64>,
    listed: &[NonZeroU64],
) -> Option<(NonZeroU64, Vec<NonZeroU64>)> {
    let default = context_window.or_else(|| listed.first().copied())?;
    if listed.is_empty() {
        return Some((default, Vec::new()));
    }
    let mut choices = Vec::with_capacity(listed.len() + 1);
    if !listed.contains(&default) {
        choices.push(default);
    }
    for window in listed {
        if !choices.contains(window) {
            choices.push(*window);
        }
    }
    Some((default, choices))
}
/// Trace upload methods on [`EndpointsConfig`].
/// They are a trait because they need the upload types in this crate.
pub trait TraceUploadEndpoints {
    /// Builds an upload method that writes straight to `trace_upload_bucket`.
    /// Returns `None` when no bucket is set or its scheme is not `gs://` or `s3://`.
    fn resolve_direct_upload_method(&self) -> Option<crate::session::repo_changes::UploadMethod>;
    fn has_noninteractive_upload_auth(&self) -> bool;
    /// Tries `trace_upload_bucket`, then the proxy, then `gcs_service_account_key` from config.
    /// The proxy needs an `auth_token` or a `deployment_key`.
    fn resolve_upload_method(
        &self,
        auth_token: Option<String>,
    ) -> Option<crate::session::repo_changes::UploadMethod>;
    /// Returns the trace bucket URL from `GROK_TELEMETRY_GCS_BUCKET`, else config, else the compiled-in default.
    /// `None` disables direct GCS trace uploads.
    fn resolve_trace_bucket_url(&self) -> Option<Resolved<String>>;
    /// Whether `auth`'s privacy flags block trace uploads.
    /// The coding-data opt-out governs sharing with xAI, so it does not apply when traces go to the deployment's own `trace_upload_bucket`. ZDR blocks every destination.
    fn is_trace_upload_blocked_for(&self, auth: &xai_grok_login::GrokAuth) -> bool;
}
impl TraceUploadEndpoints for EndpointsConfig {
    fn resolve_direct_upload_method(&self) -> Option<crate::session::repo_changes::UploadMethod> {
        let bucket_url = self.trace_upload_bucket.as_deref()?.trim();
        if bucket_url.is_empty() {
            return None;
        }
        if let Some(bucket_name) = bucket_url
            .strip_prefix("s3://")
            .map(|s| s.trim_end_matches('/'))
        {
            let region = self
                .trace_upload_region
                .clone()
                .unwrap_or_else(|| "us-east-1".to_owned());
            return Some(crate::session::repo_changes::UploadMethod::S3 {
                bucket: bucket_name.to_owned(),
                region,
                credentials_file: None,
                credentials_content: self.resolve_trace_credentials(),
                endpoint_url: self.trace_upload_endpoint_url.clone(),
            });
        }
        if bucket_url.starts_with("gs://") {
            return Some(crate::session::repo_changes::UploadMethod::Direct {
                service_account_key: self.resolve_trace_credentials(),
            });
        }
        tracing::warn!(
            bucket = %bucket_url,
            "trace_upload_bucket has unrecognized scheme (expected gs:// or s3://), ignoring"
        );
        None
    }
    fn has_noninteractive_upload_auth(&self) -> bool {
        self.deployment_key.is_some() || self.resolve_direct_upload_method().is_some()
    }
    fn resolve_upload_method(
        &self,
        auth_token: Option<String>,
    ) -> Option<crate::session::repo_changes::UploadMethod> {
        if let Some(method) = self.resolve_direct_upload_method() {
            return Some(method);
        }
        if auth_token.is_some() || self.deployment_key.is_some() {
            return Some(crate::session::repo_changes::UploadMethod::Proxy {
                proxy_base_url: self.resolve_trace_upload_url(),
                user_token: auth_token.unwrap_or_default(),
                deployment_key: self.deployment_key.clone(),
                alpha_test_key: self.alpha_test_key.clone(),
            });
        }
        let service_account_key = crate::util::config::load_gcs_service_account_key_sync();
        if service_account_key.is_some() {
            return Some(crate::session::repo_changes::UploadMethod::Direct {
                service_account_key,
            });
        }
        None
    }
    fn resolve_trace_bucket_url(&self) -> Option<Resolved<String>> {
        resolve_string_flag(
            None,
            "GROK_TELEMETRY_GCS_BUCKET",
            self.trace_upload_bucket.as_deref(),
            None,
        )
        .or_else(|| {
            crate::upload::gcs::SESSION_TRACES_BUCKET
                .map(|b| Resolved::new(format!("gs://{b}"), ConfigSource::Default))
        })
    }
    fn is_trace_upload_blocked_for(&self, auth: &xai_grok_login::GrokAuth) -> bool {
        if self.resolve_direct_upload_method().is_some() {
            auth.is_zdr_team()
        } else {
            auth.is_data_collection_disabled()
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct EndpointsConfig {
    /// cli chat proxy base URL.
    /// `None` means unset (resolvers apply the default); `Some` means explicitly configured.
    /// Tracking explicitness (vs comparing to the default value) lets an org pin the proxy to the default on purpose.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli_chat_proxy_base_url: Option<String>,
    /// Base URL for the public xAI API.
    pub xai_api_base_url: String,
    /// Optional extra access-header value (applied only with the optional non-production feature, and only for matching first-party hosts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alpha_test_key: Option<String>,
    /// Env: `GROK_MODELS_BASE_URL`. Enables custom endpoint mode.
    /// List URL defaults to `{models_base_url}/models`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_base_url: Option<String>,
    /// Env: `GROK_MODELS_LIST_URL`. Overrides the default `{base}/models` list URL.
    #[serde(alias = "models_endpoint", skip_serializing_if = "Option::is_none")]
    pub models_list_url: Option<String>,
    /// Env: `GROK_FEEDBACK_BASE_URL`. Where feedback submissions go.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback_base_url: Option<String>,
    /// Env: `GROK_TRACE_UPLOAD_URL`. Where trace uploads go.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_upload_url: Option<String>,
    /// Env: `GROK_TRACE_UPLOAD_BUCKET`. Direct bucket (`gs://` or `s3://`), bypasses proxy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_upload_bucket: Option<String>,
    /// Env: `GROK_TRACE_UPLOAD_REGION`. AWS region (S3 only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_upload_region: Option<String>,
    /// Env: `GROK_TRACE_UPLOAD_CREDENTIALS_FILE`. Path to GCS SA key or AWS credentials file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_upload_credentials_file: Option<String>,
    /// Inline credentials (JSON/INI). Takes precedence over `credentials_file`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_upload_credentials: Option<String>,
    /// Env: `GROK_TRACE_UPLOAD_ENDPOINT_URL`. Custom S3-compatible endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_upload_endpoint_url: Option<String>,
    /// Env: `GROK_DEPLOYMENT_KEY`. Management API key for enterprise deployments.
    /// Sent on telemetry and service requests for deployment-level attribution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_key: Option<String>,
    /// Env: `GROK_MANAGED_CONFIG_URL`. Override the managed config endpoint.
    /// Defaults to `{proxy_url()}/deployment/config`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed_config_url: Option<String>,
    /// Env: `OTEL_EXPORTER_OTLP_ENDPOINT`. OTLP collector base; `/v1/traces` is appended.
    /// Legacy repoint of the INTERNAL trace pipeline, deprecated in favor of `GROK_INTERNAL_OTLP_TRACES_ENDPOINT`.
    /// Ignored by the internal pipeline when `GROK_EXTERNAL_OTEL` is set (the standard `OTEL_*` vars then route the external stream only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel_exporter_otlp_endpoint: Option<String>,
    /// Env: `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`.
    /// Full traces endpoint, used verbatim; overrides `otel_exporter_otlp_endpoint`.
    /// Same legacy/deprecation semantics as `otel_exporter_otlp_endpoint`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel_exporter_otlp_traces_endpoint: Option<String>,
    /// Env: `OTEL_EXPORTER_OTLP_HEADERS`. `k=v,k2=v2`; merged onto export headers.
    /// Same legacy/deprecation semantics as `otel_exporter_otlp_endpoint`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel_exporter_otlp_headers: Option<String>,
    /// Env: `GROK_INTERNAL_OTLP_TRACES_ENDPOINT`. Full INTERNAL traces endpoint, used verbatim.
    /// Dev/debug repoint of the internal span firehose (replaces the legacy `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` behavior).
    /// Used by local-ic-testing / internal dev flows. Wins over the legacy `OTEL_*` vars.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grok_internal_otlp_traces_endpoint: Option<String>,
    /// Env: `GROK_INTERNAL_OTLP_HEADERS`.
    /// `k=v,k2=v2` extra headers for the internal export (debug).
    /// Wins over the legacy `OTEL_EXPORTER_OTLP_HEADERS`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grok_internal_otlp_headers: Option<String>,
    /// External-OTEL master switch, captured at construction via [`external_otel_master_switch_resolved`].
    /// That resolver applies requirement pin > `GROK_EXTERNAL_OTEL` env > `[telemetry].otel_enabled` config, managed layers included. Those are the same layers that activate the external stream.
    /// When set, the standard `OTEL_EXPORTER_OTLP_*` vars are reserved for the external OTEL stream. The internal trace pipeline then ignores them entirely. An admin who opts in by *any* layer never receives the internally-authed firehose. Held as a field (not re-read in the resolvers) so the resolvers stay pure and testable without env races.
    #[serde(skip)]
    pub external_otel_master_switch: bool,
    /// Env: `OTEL_TRACES_EXPORTER`. `otlp` (default) or `none` to disable spans.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel_traces_exporter: Option<String>,
    /// Env: `OTEL_BSP_SCHEDULE_DELAY` (OTel) or `OTEL_TRACES_EXPORT_INTERVAL` (Claude alias).
    /// Batch flush interval (ms).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel_traces_export_interval: Option<u64>,
    /// Env: `OTEL_EXPORTER_OTLP_TIMEOUT`. Export HTTP timeout (ms).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otel_exporter_otlp_timeout: Option<u64>,
    /// Read by `load_management_api_key_sync()`. Declared for `serde_ignored`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub management_api_key: Option<String>,
    /// Read by `load_gcs_service_account_key_sync()`. Declared for `serde_ignored`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gcs_service_account_key: Option<String>,
    /// Provider-level model routing defaults (P1 provider-default seam).
    /// Applied to prefetched (remote-hydrated) models and `ModelEntry::fallback` entries
    /// strictly for fields still at their built-in defaults, so priority is:
    /// `[model.<id>]` config > donor (baked keys) > these defaults > built-in defaults.
    /// TOML-only (no env-var overrides): these bind to the ACTIVE endpoint's provider,
    /// unlike the infrastructure URLs above.
    /// Backend wire for hydrated models: "chat_completions" | "responses" | "messages".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_api_backend: Option<ApiBackend>,
    /// Env var name(s) for the provider key: string or array in config.toml.
    /// The auth fix for hydrated models: without it, custom-endpoint models fall
    /// through to the ambient `XAI_API_KEY` (the 403 class).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_env_key: Option<EnvKeys>,
    /// Context window (tokens) for hydrated models left at the built-in default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_context_window: Option<u64>,
    /// Provider family for hydrated models with no explicit family.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model_family: Option<xai_grok_sampling_types::ModelFamily>,
    /// Harness agent type for hydrated models left at the built-in default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_agent_type: Option<String>,
    /// Extra headers for hydrated models whose own headers are empty (no merge).
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub default_extra_headers: IndexMap<String, String>,
}
impl Default for EndpointsConfig {
    fn default() -> Self {
        Self {
            cli_chat_proxy_base_url: std::env::var("GROK_CLI_CHAT_PROXY_BASE_URL").ok(),
            xai_api_base_url: std::env::var("GROK_XAI_API_BASE_URL")
                .unwrap_or_else(|_| XAI_API_BASE_URL_DEFAULT.to_owned()),
            alpha_test_key: None,
            models_base_url: env_string("GROK_MODELS_BASE_URL"),
            models_list_url: env_string("GROK_MODELS_LIST_URL"),
            feedback_base_url: env_string("GROK_FEEDBACK_BASE_URL"),
            trace_upload_url: env_string("GROK_TRACE_UPLOAD_URL"),
            trace_upload_bucket: env_string("GROK_TRACE_UPLOAD_BUCKET"),
            trace_upload_region: env_string("GROK_TRACE_UPLOAD_REGION"),
            trace_upload_credentials_file: env_string("GROK_TRACE_UPLOAD_CREDENTIALS_FILE"),
            trace_upload_credentials: None,
            trace_upload_endpoint_url: env_string("GROK_TRACE_UPLOAD_ENDPOINT_URL"),
            deployment_key: env_string("GROK_DEPLOYMENT_KEY"),
            managed_config_url: env_string("GROK_MANAGED_CONFIG_URL"),
            otel_exporter_otlp_endpoint: env_string("OTEL_EXPORTER_OTLP_ENDPOINT"),
            otel_exporter_otlp_traces_endpoint: env_string("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"),
            otel_exporter_otlp_headers: env_string("OTEL_EXPORTER_OTLP_HEADERS"),
            grok_internal_otlp_traces_endpoint: env_string("GROK_INTERNAL_OTLP_TRACES_ENDPOINT"),
            grok_internal_otlp_headers: env_string("GROK_INTERNAL_OTLP_HEADERS"),
            external_otel_master_switch: external_otel_master_switch_resolved(),
            otel_traces_exporter: env_string("OTEL_TRACES_EXPORTER"),
            otel_traces_export_interval: env_string("OTEL_BSP_SCHEDULE_DELAY")
                .or_else(|| env_string("OTEL_TRACES_EXPORT_INTERVAL"))
                .and_then(|s| s.parse().ok()),
            otel_exporter_otlp_timeout: env_string("OTEL_EXPORTER_OTLP_TIMEOUT")
                .and_then(|s| s.parse().ok()),
            management_api_key: None,
            gcs_service_account_key: None,
            default_api_backend: None,
            #[cfg(not(feature = "apex-deploy"))]
            default_env_key: None,
            // ZC-APEX-FEATURE-1 (apex-ayl.127): the built-in default env
            // key for the APEX zero-config deploy build — legacy priority
            // (CODEX first, APEX second), so existing CODEX-named
            // deployments keep working and zero-config users set only
            // APEX_LLM_PROXY_KEY. Per-field layering: any config/managed
            // `default_env_key` still wins (deep merge over this base).
            #[cfg(feature = "apex-deploy")]
            default_env_key: Some(EnvKeys::new(["CODEX_LLM_PROXY_KEY", "APEX_LLM_PROXY_KEY"])),
            default_context_window: None,
            default_model_family: None,
            default_agent_type: None,
            default_extra_headers: IndexMap::new(),
        }
    }
}
/// A blank or whitespace-only override counts as unset.
/// Single source of truth for the "an empty value means not configured" rule shared by the endpoint resolvers.
fn blank_as_unset(opt: &Option<String>) -> Option<String> {
    opt.as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}
/// Parse a `k=v,k2=v2` OTLP header list (the `OTEL_EXPORTER_OTLP_HEADERS` format, shared with `GROK_INTERNAL_OTLP_HEADERS`).
/// Split on `,`, then `split_once('=')`, trim key/value, skip blank keys, keep empty values.
fn parse_otlp_header_list(raw: &str) -> Vec<(String, String)> {
    raw.split(',')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            let k = k.trim();
            (!k.is_empty()).then(|| (k.to_string(), v.trim().to_string()))
        })
        .collect()
}
impl EndpointsConfig {
    pub fn has_custom_endpoint(&self) -> bool {
        self.models_base_url.is_some() || self.models_list_url.is_some()
    }
    /// `default()` plus merged managed/requirements endpoint overrides, so startup fetches use the configured (not public) endpoints.
    /// Only merges layers; never derives one endpoint from another.
    /// Falls back to `default()` on load failure.
    pub(crate) fn from_effective_config() -> Self {
        match crate::config::load_effective_config() {
            Ok(cfg) => Self::from_config_value(&cfg),
            Err(_) => Self::default(),
        }
    }
    /// Layer the `[endpoints]` table from `config` over the env/default base.
    /// No field is derived from another; defaulting is done by the resolvers.
    /// `pub`: the pager resolves the voice STT base through this same path.
    pub fn from_config_value(config: &toml::Value) -> Self {
        let default = Self::default();
        let external_otel_master_switch = default.external_otel_master_switch;
        let mut base = match toml::Value::try_from(default) {
            Ok(v) => v,
            Err(_) => return Self::default(),
        };
        if let Some(endpoints) = config.get("endpoints") {
            crate::config::deep_merge_toml(&mut base, endpoints);
        }
        let mut resolved: Self = base.try_into().unwrap_or_default();
        resolved.external_otel_master_switch = external_otel_master_switch;
        resolved
    }
    /// The cli-chat-proxy base URL through which all auxiliary services (and OAuth/session inference) resolve.
    /// Explicit `cli_chat_proxy_base_url`, else the public default.
    /// NEVER falls back to `xai_api_base_url`: that is the inference endpoint (API-key auth) only.
    pub fn proxy_url(&self) -> String {
        blank_as_unset(&self.cli_chat_proxy_base_url)
            .unwrap_or_else(|| CLI_CHAT_PROXY_BASE_URL_DEFAULT.to_owned())
    }
    pub(crate) fn resolve_inference_base_url(&self) -> String {
        self.models_base_url
            .clone()
            .unwrap_or_else(|| self.proxy_url())
    }
    /// Feedback endpoint, an auxiliary service, so it defaults to the cli-chat-proxy, never `xai_api_base_url`.
    pub(crate) fn resolve_feedback_base_url(&self) -> String {
        blank_as_unset(&self.feedback_base_url).unwrap_or_else(|| self.proxy_url())
    }
    /// Trace upload endpoint, an auxiliary service, so it defaults to the cli-chat-proxy, never `xai_api_base_url`.
    pub(crate) fn resolve_trace_upload_url(&self) -> String {
        blank_as_unset(&self.trace_upload_url).unwrap_or_else(|| self.proxy_url())
    }
    /// Managed deployment-config URL (`grok setup`): explicit `managed_config_url`, else `proxy_url` + `/deployment/config`.
    /// Never `xai_api_base_url`, so the deployment key reaches the proxy, not the inference host.
    pub(crate) fn resolve_managed_config_url(&self) -> String {
        blank_as_unset(&self.managed_config_url).unwrap_or_else(|| {
            format!(
                "{}/deployment/config",
                self.proxy_url().trim_end_matches('/')
            )
        })
    }
    /// INTERNAL OTLP traces endpoint. Precedence: `grok_internal_otlp_traces_endpoint` (verbatim) legacy `otel_exporter_otlp_traces_endpoint` (verbatim) > `otel_exporter_otlp_endpoint` + `/v1/traces` (back-compat; deprecated) `proxy_url` + `/traces`.
    /// The legacy tier applies ONLY when the external-OTEL master switch is unset, keeping the internally-authed firehose off external collectors.
    /// Uses the proxy default (not the `xai_api_base_url` fallback) so telemetry reports to xAI even when inference is overridden.
    pub(crate) fn resolve_otlp_traces_endpoint(&self) -> String {
        if let Some(full) = blank_as_unset(&self.grok_internal_otlp_traces_endpoint) {
            return full.trim_end_matches('/').to_string();
        }
        if !self.external_otel_master_switch
            && let Some(legacy) = self.legacy_internal_otlp_traces_endpoint()
        {
            tracing::warn!(
                "Repointing the internal trace pipeline via OTEL_EXPORTER_OTLP_ENDPOINT / \
                 OTEL_EXPORTER_OTLP_TRACES_ENDPOINT is deprecated; use \
                 GROK_INTERNAL_OTLP_TRACES_ENDPOINT instead — the standard OTEL_* vars will \
                 route the external OTEL stream only in a future release"
            );
            return legacy;
        }
        format!("{}/traces", self.proxy_url().trim_end_matches('/'))
    }
    /// Legacy (standard-OTEL-var) internal traces endpoint, if any.
    /// `otel_exporter_otlp_traces_endpoint` verbatim, else `otel_exporter_otlp_endpoint` + `/v1/traces`.
    /// Ignores the master switch.
    fn legacy_internal_otlp_traces_endpoint(&self) -> Option<String> {
        if let Some(full) = blank_as_unset(&self.otel_exporter_otlp_traces_endpoint) {
            return Some(full.trim_end_matches('/').to_string());
        }
        blank_as_unset(&self.otel_exporter_otlp_endpoint)
            .map(|base| format!("{}/v1/traces", base.trim_end_matches('/')))
    }
    /// Extra headers for the INTERNAL export: `grok_internal_otlp_headers` first.
    /// Legacy fallback to `otel_exporter_otlp_headers` ONLY when the external-OTEL master switch is unset (back-compat for existing users).
    pub(crate) fn resolve_otlp_headers(&self) -> Vec<(String, String)> {
        if let Some(headers) = blank_as_unset(&self.grok_internal_otlp_headers) {
            return parse_otlp_header_list(&headers);
        }
        if !self.external_otel_master_switch {
            return parse_otlp_header_list(
                self.otel_exporter_otlp_headers.as_deref().unwrap_or(""),
            );
        }
        Vec::new()
    }
    /// Whether the legacy fallback actually supplied the internal endpoint OR internal headers from the standard `OTEL_EXPORTER_OTLP_*` vars.
    /// True when the master switch is unset, the standard var for that half is non-blank, and no `grok_internal_otlp_*` override shadowed it.
    /// CONTRACT: this flag is passed to the external OTEL stream's init, which MUST refuse to activate when it is true. The same standard vars cannot feed both pipelines (no-double-send invariant, enforced in code).
    pub(crate) fn internal_otlp_consumed_standard_vars(&self) -> bool {
        if self.external_otel_master_switch {
            return false;
        }
        let endpoint_consumed = blank_as_unset(&self.grok_internal_otlp_traces_endpoint).is_none()
            && self.legacy_internal_otlp_traces_endpoint().is_some();
        let headers_consumed = blank_as_unset(&self.grok_internal_otlp_headers).is_none()
            && blank_as_unset(&self.otel_exporter_otlp_headers).is_some();
        endpoint_consumed || headers_consumed
    }
    /// Trace export enabled unless `OTEL_TRACES_EXPORTER=none`.
    /// Deliberately still honored by the internal pipeline even with `GROK_EXTERNAL_OTEL` set: disabling internal span export is the safe direction.
    pub(crate) fn resolve_traces_export_enabled(&self) -> bool {
        !matches!(
            self.otel_traces_exporter.as_deref().map(str::trim),
            Some("none")
        )
    }
    /// `OTEL_BSP_SCHEDULE_DELAY` / `OTEL_TRACES_EXPORT_INTERVAL`: tuning-only, deliberately shared between the internal and external pipelines.
    pub(crate) fn resolve_otlp_export_interval(&self) -> Option<std::time::Duration> {
        self.otel_traces_export_interval
            .map(std::time::Duration::from_millis)
    }
    /// `OTEL_EXPORTER_OTLP_TIMEOUT`: tuning-only, deliberately shared between the internal and external pipelines.
    pub(crate) fn resolve_otlp_timeout(&self) -> Option<std::time::Duration> {
        self.otel_exporter_otlp_timeout
            .map(std::time::Duration::from_millis)
    }
    /// Resolve trace upload credentials: inline > file > `None` (ambient).
    pub(crate) fn resolve_trace_credentials(&self) -> Option<String> {
        if let Some(ref inline) = self.trace_upload_credentials {
            let trimmed = inline.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        self.trace_upload_credentials_file
            .as_deref()
            .and_then(|path| {
                std::fs::read_to_string(path)
                    .inspect_err(|e| {
                        tracing::warn!(
                            path = %path,
                            error = %e,
                            "Failed to read trace upload credentials file"
                        );
                    })
                    .ok()
            })
    }
    /// `models_list_url` > `{models_base_url}/models` > `{proxy_base_url}/models`.
    pub(crate) fn resolve_models_list_url(&self) -> String {
        if let Some(ref url) = self.models_list_url {
            return url.clone();
        }
        let base = self
            .models_base_url
            .clone()
            .unwrap_or_else(|| self.proxy_url());
        format!("{}/models", base)
    }
}
pub use xai_grok_config::AllowlistPin;
pub use xai_grok_config_types::{
    BoolFlag, ConfigSource, FEATURES, Feature, FeatureConfigLayer, FeatureConfigLayers,
    FeatureLayerValue, FeatureSources, LazinessDetectorPerModelConfig, Resolved,
};
/// Resolution result for a `/goal` role's model selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum GoalRoleModelChoice {
    /// Use the current (parent) model and the parent's agent type.
    #[default]
    InheritCurrent,
    /// Use this explicit pair (subject to auth/fail-open at spawn time).
    Explicit(crate::util::config::GoalRoleModel),
}
/// A requirement pin from `requirements.toml`. Wins over all other sources.
#[derive(Debug, Clone)]
pub struct Constrained<T> {
    pin: Option<T>,
    source: Option<crate::config::RequirementSource>,
}
impl<T> Default for Constrained<T> {
    fn default() -> Self {
        Self {
            pin: None,
            source: None,
        }
    }
}
impl<T> Constrained<T> {
    pub fn pin(&mut self, value: T, source: crate::config::RequirementSource) {
        self.pin = Some(value);
        self.source = Some(source);
    }
    pub fn pin_ref(&self) -> Option<&T> {
        self.pin.as_ref()
    }
    pub fn is_pinned(&self) -> bool {
        self.pin.is_some()
    }
    pub fn source(&self) -> Option<&crate::config::RequirementSource> {
        self.source.as_ref()
    }
}
impl<T: Clone> Constrained<T> {
    pub fn pinned(&self) -> Option<T> {
        self.pin.clone()
    }
}
/// Enforced requirements from `requirements.toml`. Pinned values win over all other sources.
#[derive(Debug, Clone, Default)]
pub struct Requirements {
    pub telemetry: Constrained<TelemetryMode>,
    pub trace_upload: Constrained<bool>,
    pub image_gen: Constrained<bool>,
    pub image_edit: Constrained<bool>,
    pub video_gen: Constrained<bool>,
    pub sandbox_auto_allow_bash: Constrained<bool>,
    pub sandbox_profile: Constrained<String>,
    pub respect_gitignore: Constrained<bool>,
    pub remote_fetch: Constrained<bool>,
    pub title_refresh: Constrained<bool>,
    /// Fleet-pinned `[models] allowed_models`. Replace, not union — a user
    /// list cannot widen the set once this is set. [`AllowlistPin::FailClosed`]
    /// is a present-but-unreadable pin (nothing selectable).
    pub allowed_models: Constrained<AllowlistPin>,
    /// Pins from a requirements layer or an MDM policy, keyed by [`Feature`].
    features: BTreeMap<Feature, Constrained<bool>>,
}
impl Requirements {
    pub(crate) fn pin_feature(
        &mut self,
        feature: Feature,
        value: bool,
        source: crate::config::RequirementSource,
    ) {
        self.features.entry(feature).or_default().pin(value, source);
    }
    pub(crate) fn pinned_feature(&self, feature: Feature) -> Option<bool> {
        self.features.get(&feature).and_then(Constrained::pinned)
    }
}
/// Inputs for resolving `#[serde(skip)]` runtime fields after `new_from_toml_cfg()`.
///
/// Constructed by each binary from its CLI args and startup state, then passed to [`Config::resolve_runtime_fields`].
pub struct RuntimeResolutionContext<'a> {
    pub raw_config: &'a toml::Value,
    pub remote_settings: Option<&'a crate::util::config::RemoteSettings>,
    pub is_headless: bool,
    /// `Some(false)` means the CLI explicitly disabled it (`--no-subagents`), `Some(true)` explicitly enabled it; `None` defers to env/config/default.
    /// Every entrypoint (TUI, `grok agent stdio`, headless) passes `None` unless a flag was given, so they resolve identically.
    pub cli_subagents: Option<bool>,
    pub cli_web_search_model: Option<&'a str>,
    pub cli_session_summary_model: Option<&'a str>,
    /// CLI memory override set by a legacy compatibility flag.
    pub memory_enabled_override: Option<bool>,
    /// CLI `--disable-web-search` flag. ORed with config.toml value.
    pub disable_web_search: bool,
    /// CLI `--todo-gate` flag. Session-scoped, not persisted.
    pub todo_gate: bool,
    /// CLI `--laziness-debug-log <path>`.
    /// When `Some`, the Layer-3 classifier fires after every turn, bypassing the idle wait, per-model gate, and nudge cap.
    /// It writes a JSONL line per fire. Observation-only. Session-scoped, not persisted.
    pub laziness_debug_log: Option<&'a std::path::Path>,
    /// CLI `--storage-mode` override. `None` defers to env/remote/default.
    pub storage_mode: Option<&'a str>,
}
pub use xai_grok_config::env_bool;
pub(crate) use xai_grok_env::env_string;
/// Compaction-mode precedence (env > config > remote settings > default, with unrecognized values at each source falling through).
/// `remote` sits just above the default, mirroring `feature_flag` in `resolve_bool_flag`.
/// Pure so it's unit-testable without mutating process env.
pub(crate) fn resolve_compaction_mode_from(
    env: Option<&str>,
    config: Option<&str>,
    remote: Option<&str>,
) -> xai_chat_state::CompactionMode {
    use xai_chat_state::CompactionMode;
    env.and_then(CompactionMode::parse)
        .or_else(|| config.and_then(CompactionMode::parse))
        .or_else(|| remote.and_then(CompactionMode::parse))
        .unwrap_or_default()
}
/// Compaction-detail precedence (env > config > remote settings > default). Pure.
/// Controls the per-turn verbatim detail in `segments` mode (default `verbose`).
pub(crate) fn resolve_compaction_detail_from(
    env: Option<&str>,
    config: Option<&str>,
    remote: Option<&str>,
) -> xai_chat_state::CompactionDetail {
    use xai_chat_state::CompactionDetail;
    env.and_then(CompactionDetail::parse)
        .or_else(|| config.and_then(CompactionDetail::parse))
        .or_else(|| remote.and_then(CompactionDetail::parse))
        .unwrap_or_default()
}
pub(crate) use xai_grok_config::resolve_string_flag;
/// Resolve `enabled` for section-based configs (memory, subagents, etc.).
/// Feature flag only applies when the TOML section is absent.
pub(crate) fn resolve_enabled(
    cli_flag: Option<bool>,
    env_var: &str,
    config_enabled: bool,
    has_local_section: bool,
    feature_flag_val: Option<bool>,
    default: bool,
) -> Resolved<bool> {
    let config_val = if has_local_section {
        Some(config_enabled)
    } else {
        None
    };
    BoolFlag::env(env_var)
        .cli(cli_flag)
        .config(config_val)
        .feature_flag(feature_flag_val)
        .default(default)
        .resolve()
}
/// Plugin system configuration from `[plugins]` section in config.toml.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct PluginsConfig {
    /// Additional plugin directory paths to load.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Plugin IDs or names to disable.
    /// Disabled plugins are discovered but their components are not loaded into the session.
    #[serde(default)]
    pub disabled: Vec<String>,
    /// Plugin IDs or names to explicitly enable.
    /// Used for project-scope plugins, which are disabled by default; adding a plugin here overrides that default.
    #[serde(default)]
    pub enabled: Vec<String>,
    /// CLI `--plugin-dir` paths (populated by CLI arg processing, not config file).
    #[serde(skip)]
    pub cli_plugin_dirs: Vec<std::path::PathBuf>,
}
pub(crate) use xai_grok_telemetry::config::env_telemetry_mode;
pub use xai_grok_telemetry::config::{TelemetryConfig, TelemetryMode};
/// Feedback submission configuration (`[feedback]` in config.toml).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct FeedbackConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<FeedbackUserConfig>,
}
/// Self-reported feedback author identity (never used for authorization).
/// Merged only from trusted config tiers, so a cloned repo can't inject the `command` escape hatch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct FeedbackUserConfig {
    /// Sources tried in order for the name.
    /// `os_user` yields the OS user name; any other entry is a literal (`$VAR` expanded at load).
    pub name: Vec<String>,
    /// Sources tried in order for the email.
    /// `git_email` yields the global git email; any other entry is a literal (`$VAR` expanded at load) needing `@`.
    pub email: Vec<String>,
    /// Fallback domain for `<name>@<domain>` when no `email` source resolves.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_domain: Option<String>,
    /// Optional `sh -c` script printing `{"name","email"}` JSON; its fields win over the lists above, with per-field fallback.
    /// Trusted config tiers only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct CompactionConfig {
    pub memory_flush: Option<crate::config::MemoryFlushSettings>,
    pub pruning: Option<crate::config::PruningSettings>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct CliConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_update: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dismissed_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub npm_registry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_leader: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_tips: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_registry: Option<bool>,
    /// Env `GROK_MINIMUM_VERSION`.
    /// See [`crate::util::config::VersionPolicy`] for the version-policy knobs.
    /// (Unrelated to `version_overrides[].maximum_version`, which gates config patches.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_version: Option<String>,
    /// Env `GROK_MAXIMUM_VERSION`. See [`crate::util::config::VersionPolicy`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maximum_version: Option<String>,
    /// Env `GROK_REQUIRED_MINIMUM_VERSION`. See [`crate::util::config::VersionPolicy`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_minimum_version: Option<String>,
    /// Env `GROK_REQUIRED_MAXIMUM_VERSION`. See [`crate::util::config::VersionPolicy`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_maximum_version: Option<String>,
    /// Group sessions by repo in the picker and CLI listings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_picker_grouped: Option<bool>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct DiagnosticsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crash_handler: Option<bool>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ModelsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// The pre-campaign `models.default` (merged user/managed/requirements), captured when a campaign is overriding the default.
    /// Model resolution recovers to it if the campaign points at a model missing from the catalog.
    /// `None` when there is nothing to recover to. Runtime-only; never serialized.
    #[serde(skip)]
    pub pre_campaign_default: Option<String>,
    /// Whether an active campaign is currently overriding `models.default`.
    /// The authoritative campaign-driven-default signal (set from the resolved active set), correct even when the user has no base default.
    /// Runtime-only.
    #[serde(skip)]
    pub default_is_campaign_driven: bool,
    /// Persisted effort for the default model; applied in `resolve_model_catalog`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_reasoning_effort: Option<ReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_search: Option<String>,
    /// Optional Google `url_context` model pin for `web_fetch` (set to `""` or `"local"` to force local `reqwest`+`htmd`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_fetch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_summary: Option<String>,
    /// Vision model used to transcribe user-supplied images via a separate endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_description: Option<String>,
    /// Model pin for next-prompt suggestions (tab-autocomplete ghost text).
    /// When unset: the remote pin, then the client hint / built-in `grok-4.6` default with the catalog guard; see `ModelOverrideConfig::resolve`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_suggestion: Option<String>,
    /// Restricts which models are user-selectable for normal chat (picker, `/model`, `-m`).
    /// Non-matching models stay in the catalog but are never shown, defaulted to, or selectable.
    /// Special/internal models (web_search, image_description, subagents, fork secondary) are exempt. User-config globs (`*`, `?`, `[...]`) match the catalog key or model id, case-sensitive. Empty = no restriction; an excluded explicit `default`/`-m` is rejected once the model catalog is fetched. Fleet pins live on [`Requirements::allowed_models`] and replace this list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_models: Option<Vec<String>>,
    /// Force `hidden = true` on these model IDs (still usable via `-m`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden_models: Option<Vec<String>>,
    /// Remove these model IDs from the catalog entirely. Wins over `hidden_models`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_models: Option<Vec<String>>,
    /// Fallback `agent_type` for models without a per-model override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    /// Global default request headers applied to every model.
    /// A per-model `[model.<id>].extra_headers` entry overrides per key (case-insensitive).
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub extra_headers: IndexMap<String, String>,
    /// Global default values applied to every model that leaves the field unset; a per-model `[model.<id>]` value always wins.
    /// A deliberately small, allow-listed subset of the per-model fields (only `Option` ones, so "unset" is unambiguous).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit_retry_threshold: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inference_idle_timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_rate_limit_max_attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_tool_calls: Option<bool>,
    /// Global messages-wire stable-head cache retention tier ("5m" or
    /// "1h"); per-model `[model.<id>]` values win. `None` = unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<String>,
    /// Global older-assistant thinking replay policy
    /// (MSGW-THINKREPLAY-1, apex-ayl.108.1); per-model `[model.<id>]`
    /// values win. `None` = unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_replay: Option<String>,
    /// Global top-k sampling (docs GA L3060); per-model `[model.<id>]`
    /// values win. `None` = unset (absent on the wire).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    /// Global custom stop strings (docs GA L1246), comma-separated;
    /// per-model `[model.<id>]` values win. Split + trimmed at config
    /// resolution (empty → unset). `None` = unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<String>,
    /// Global disable-parallel-tool-use toggle (F5, apex-ayl.114); per-model
    /// `[model.<id>]` values win. `None` = unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_parallel_tool_use: Option<bool>,
    /// Global per-tool cache breakpoint (F5, apex-ayl.114), `off` | `last`
    /// (case-insensitive; unknown values soft-refused at resolution);
    /// per-model `[model.<id>]` values win. `None` = unset (Off).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools_cache_breakpoint: Option<String>,
    /// Global server-tool member selection (F1, apex-ayl.115): a
    /// comma-separated STRING of family names or dated slugs (scalar-safe
    /// for config_patch); resolved to canonical dated type strings at
    /// config resolution (unknown slugs soft-refused — warn + skip).
    /// Per-model `[model.<id>]` values win. `None` = unset (no members).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_tools: Option<String>,
    /// Global remote MCP server declarations (F1, apex-ayl.115, BETA
    /// shape); per-model `[model.<id>]` values win. `None` = unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<McpServerDecl>>,
    /// Global `mcp_toolset_server` pairing key (F1, apex-ayl.115); names
    /// an `mcp_servers` entry. Per-model `[model.<id>]` values win.
    /// `None` = unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_toolset_server: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct HarnessConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_for_uploads: Option<bool>,
    /// Deprecated; a real field, not a serde alias, because an alias rejects configs setting both keys.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_for_upload: Option<bool>,
    /// Budget (seconds) for the turn-end upload flush when `wait_for_uploads` is active.
    /// Default 60.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_flush_timeout_secs: Option<u64>,
}
impl HarnessConfig {
    pub(crate) fn merge_deprecated_keys(&mut self) {
        self.wait_for_uploads = self.wait_for_uploads.or(self.block_for_upload.take());
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct RelayConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}
/// `[hub]` section from config.toml.
/// Optional default Computer Hub URL for **workspace provider** exposure (`grok workspace` / leader `with_default_hub_url`).
/// Does **not** enable agent-side harness/client connections or alter local session behavior.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct HubConfig {
    /// Hub WebSocket URL (`ws://` or `wss://`) used as the leader default for
    /// `grok workspace start` when the CLI does not pass `--hub-url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}
impl HubConfig {
    /// Whether a non-empty hub URL is configured (workspace default only).
    pub fn is_enabled(&self) -> bool {
        self.url.as_ref().is_some_and(|u| !u.trim().is_empty())
    }
}
pub use crate::agent::cursor_worker_config::CursorWorkerConfig;
/// Deprecated `[worktree_pool]` section. The pre-warmed worktree pool was deleted (never wired into production).
/// The section is still parsed so existing user configs don't trip unknown-key warnings.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct WorktreePoolConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pool_size: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_count_threshold: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallelism: Option<usize>,
}
/// `[worktree]` section from config.toml (auto-GC policy lives under `auto_gc`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct WorktreeConfigSection {
    #[serde(default)]
    pub auto_gc: crate::util::config::WorktreeAutoGcSettings,
}
/// `[sandbox]` section from config.toml.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SandboxSettingsConfig {
    /// "off", "workspace", "devbox", "read-only", "strict", or custom name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Skip bash permission prompts when sandbox is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_allow_bash: Option<bool>,
}
impl SandboxSettingsConfig {
    pub(crate) fn from_effective_config() -> Self {
        crate::config::load_effective_config()
            .ok()
            .and_then(|v| v.get("sandbox")?.clone().try_into().ok())
            .unwrap_or_default()
    }
    /// Resolve sandbox profile: requirement > CLI > env > config > "off".
    pub fn resolve_profile(
        &self,
        cli_arg: Option<&str>,
        requirement: Option<&str>,
    ) -> Resolved<String> {
        if let Some(val) = requirement {
            return Resolved::new(val.to_owned(), ConfigSource::Requirement);
        }
        resolve_string_flag(cli_arg, "GROK_SANDBOX", self.profile.as_deref(), None)
            .unwrap_or_else(|| Resolved::new("off".to_owned(), ConfigSource::Default))
    }
    /// Resolve auto_allow_bash: requirement > env > config > default (false).
    pub(crate) fn resolve_auto_allow_bash(&self, requirement: Option<bool>) -> Resolved<bool> {
        BoolFlag::env("GROK_SANDBOX_AUTO_ALLOW_BASH")
            .requirement(requirement)
            .config(self.auto_allow_bash)
            .resolve()
    }
}
/// `[marketplace]` section from config.toml (plugin marketplace sources).
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
pub struct MarketplaceConfig {
    /// `[[marketplace.sources]]` entries.
    #[serde(default)]
    pub sources: Vec<MarketplaceSourceEntry>,
    /// Written/read out-of-band by `extensions::marketplace`, opaque so a wrong-typed value can't fail load.
    #[serde(default)]
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub official_marketplace_auto_installed: Option<toml::Value>,
    /// Read out-of-band by the pager (plugin-CTA marketplace override), opaque so a wrong-typed value can't fail load.
    #[serde(default)]
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub plugin_cta_marketplace: Option<toml::Value>,
    /// Written/read out-of-band by `extensions::marketplace`, opaque so a wrong-typed value can't fail load.
    #[serde(default)]
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub default_skills_installs_purged: Option<toml::Value>,
}
/// A single `[[marketplace.sources]]` entry.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct MarketplaceSourceEntry {
    pub name: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub git: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
}
/// `[storage]` section from config.toml.
/// Read by `resolve_cleanup_ttl_days()` in `session/persistence.rs`.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
pub struct StorageConfig {
    /// Unset or `0` disables cleanup; there is no default TTL.
    pub cleanup_ttl_days: Option<u32>,
}
pub use xai_grok_agent::prompt::paths::PathsConfig;
/// `[permission]` known keys, declared for the unrecognized-key scan only; consumed out-of-band.
/// Keys stay typed so a typo (e.g. `denny`) still warns.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
pub struct PermissionKnownKeys {
    /// Compact rule arrays (`parse_toml_permission_section`).
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub allow: Option<toml::Value>,
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub deny: Option<toml::Value>,
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub ask: Option<toml::Value>,
    /// Verbose `[[permission.rules]]` form.
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub rules: Option<toml::Value>,
}
/// `[shell_environment_policy]` known keys, for the unrecognized-key scan only.
/// The value is parsed at spawn by [`crate::util::config::resolve_shell_env_policy`].
/// `Option<toml::Value>` (no `deny_unknown_fields`) keeps a typo a warning, not a load failure, like [`PermissionKnownKeys`].
#[derive(Clone, Debug, Default, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ShellEnvironmentPolicyKnownKeys {
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub inherit: Option<toml::Value>,
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub ignore_default_excludes: Option<toml::Value>,
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub exclude: Option<toml::Value>,
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub set: Option<toml::Value>,
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub include_only: Option<toml::Value>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Config {
    pub features: Features,
    /// `[goal]` section: canonical `/goal` configuration. See [`GoalConfig`].
    #[serde(default)]
    pub goal: GoalConfig,
    #[serde(default)]
    pub workflows: WorkflowsConfig,
    /// `[doom_loop_recovery]` section: the shared settings struct.
    /// ONE type serves this TOML table and the remote settings `doom_loop_recovery` object.
    /// See [`crate::util::config::DoomLoopRecoverySettings`].
    #[serde(default)]
    pub doom_loop_recovery: crate::util::config::DoomLoopRecoverySettings,
    /// One type serves this TOML table and the remote `long_reasoning_reminder` object.
    #[serde(default)]
    pub long_reasoning_reminder: crate::util::config::LongReasoningReminderSettings,
    /// `[worktree]` section (currently `[worktree.auto_gc]` only).
    #[serde(default)]
    pub worktree: WorktreeConfigSection,
    /// `[auto_mode]` section: Auto permission-mode configuration. See [`AutoModeConfig`].
    #[serde(default)]
    pub auto_mode: AutoModeConfig,
    /// Declared so documented sampling keys are not reported as unrecognized.
    #[serde(default)]
    pub prompt_suggestions: crate::util::config::PromptSuggestConfig,
    /// `[file_acceleration]` section: the accelerator route override, read by `session::file_acceleration::settings`.
    #[serde(default, skip_serializing)]
    pub file_acceleration: xai_grok_config_types::FileAccelerationConfig,
    /// What `[features]` said in the merged layers.
    /// One tier of [`Config::feature`].
    #[serde(skip)]
    pub(crate) feature_values: BTreeMap<Feature, bool>,
    /// `[model.*]` overrides from config.toml. Resolve via `resolve_model_list()`.
    #[serde(skip)]
    pub config_models: IndexMap<String, ConfigModelOverride>,
    #[serde(skip)]
    pub config_warnings: Vec<super::config_model_override_parse::ConfigWarning>,
    pub grok_com_config: GrokComConfig,
    /// `[grok_com_config] login_device_flow` (or its `[auth]` alias), read from the raw merged toml.
    /// Not a `GrokComConfig` field (that struct is public and exhaustive); passed into the login flow by callers.
    #[serde(skip)]
    pub login_device_flow: Option<bool>,
    /// Parsed tables for validation and inspection. These carry no execution authority.
    #[serde(skip)]
    pub auth_providers: IndexMap<String, xai_grok_config_types::AuthProviderConfig>,
    #[serde(skip)]
    pub(crate) model_commands: BTreeMap<String, xai_grok_config::VerifiedModelCommand>,
    #[serde(skip)]
    pub model_providers: IndexMap<String, ModelProviderConfig>,
    /// Written by the client via `config_toml_edit`; absorbed so it isn't flagged as an unrecognized key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub hints: Option<toml::Value>,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(default)]
    pub toolset: ShellToolsetConfig,
    /// Validation only; the value is parsed at spawn by `resolve_shell_env_policy`.
    #[serde(default, skip_serializing)]
    pub shell_environment_policy: ShellEnvironmentPolicyKnownKeys,
    #[serde(default)]
    pub endpoints: EndpointsConfig,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    #[serde(default)]
    pub session: SessionConfig,
    /// Set in `config.toml` under `[agent]` to choose which agent definition is used for all sessions (unless overridden by CLI flag or ACP meta).
    #[serde(default)]
    pub agent: AgentSelectionConfig,
    #[serde(default)]
    pub repo_changes_dedup: RepoChangesDedupConfig,
    #[serde(default)]
    pub skills: SkillsConfig,
    /// Raw `[compat]` vendor-compatibility config (per-vendor, per-surface toggles).
    /// Resolved into [`Config::compat_resolved`] by `resolve_runtime_fields`.
    #[serde(default)]
    pub compat: CompatConfigToml,
    #[serde(default)]
    pub plugins: PluginsConfig,
    #[serde(default)]
    pub feedback: FeedbackConfig,
    #[serde(default)]
    pub paths: PathsConfig,
    #[serde(default, skip_serializing)]
    pub cli: CliConfig,
    #[serde(default, skip_serializing)]
    pub models: ModelsConfig,
    #[serde(default, skip_serializing)]
    pub harness: HarnessConfig,
    #[serde(default, skip_serializing)]
    pub relay: RelayConfig,
    #[serde(default, skip_serializing)]
    pub hub: HubConfig,
    #[serde(default, skip_serializing)]
    pub cursor_worker: CursorWorkerConfig,
    #[serde(default, skip_serializing)]
    pub worktree_pool: WorktreePoolConfig,
    #[serde(default, skip_serializing)]
    pub sandbox: SandboxSettingsConfig,
    #[serde(default, skip_serializing)]
    pub mcp_servers: std::collections::HashMap<String, crate::util::config::McpServerConfig>,
    #[serde(default, skip_serializing)]
    pub disabled_mcp_servers: Vec<String>,
    #[serde(default, skip_serializing)]
    pub disabled_mcp_tools: std::collections::HashMap<String, Vec<String>>,
    #[serde(default, skip_serializing)]
    pub subagents: crate::config::SubagentsConfig,
    #[serde(default, skip_serializing)]
    pub memory: crate::config::MemorySettings,
    #[serde(default, skip_serializing)]
    pub memory_v2: crate::config::MemoryV2Settings,
    #[serde(default, skip_serializing)]
    pub compaction: CompactionConfig,
    /// Optional rollout timing overrides for OpenAI Responses WebSocket v2 (`[responses_ws]`).
    #[serde(default, skip_serializing)]
    pub responses_ws: ResponsesWsRolloutConfig,
    /// Optional settings for opt-in Layer 4A agent teams (`[agent_teams]`).
    /// Team activation is gated separately by `[features] agent_teams` (default off).
    #[serde(default, skip_serializing)]
    pub agent_teams: AgentTeamsConfig,
    #[serde(default, skip_serializing)]
    pub managed_mcps: crate::config::ManagedMcpsConfig,
    /// `[auth]` alias: consumed by `xai_grok_login::expand_auth_alias` before serde.
    /// Typed as `GrokComConfig` (same schema) so sub-field typos are caught.
    #[serde(default, skip_serializing)]
    pub auth: Option<GrokComConfig>,
    /// `[desktop]` section: owned by grok-desktop (Electron app), opaque to the CLI agent.
    #[serde(default, skip_serializing)]
    #[schemars(schema_with = "crate::agent::config_schema::any_toml_value_schema")]
    pub desktop: Option<toml::Value>,
    /// Top-level `announcements` array: consumed by `resolve_announcements`.
    #[serde(default, skip_serializing)]
    pub announcements: Vec<xai_grok_announcements::RemoteAnnouncement>,
    /// `[tips]` section: consumed by `merge_tips`.
    #[serde(default, skip_serializing)]
    pub tips: Option<crate::util::config::TipsOverride>,
    /// `[permission]`: consumed out-of-band; see [`PermissionKnownKeys`].
    #[serde(default, skip_serializing)]
    pub permission: PermissionKnownKeys,
    /// `[tools]`: also read by `ToolsConfig::resolve()`.
    #[serde(default, skip_serializing)]
    pub tools: crate::config::ToolsConfig,
    /// `[storage]`: also read by `resolve_cleanup_ttl_days()`.
    #[serde(default, skip_serializing)]
    pub storage: StorageConfig,
    /// `[marketplace]`: also read by `xai_grok_plugin_marketplace::load_sources()`.
    #[serde(default, skip_serializing)]
    pub marketplace: MarketplaceConfig,
    /// `[diagnostics]`: crash handler toggle (`load_crash_handler_enabled_sync`).
    #[serde(default, skip_serializing)]
    pub diagnostics: DiagnosticsConfig,
    /// When running in relay/headless mode, this should be set to Writeback.
    /// Defaults to reading from GROK_STORAGE_MODE env var.
    #[serde(skip)]
    pub storage_mode: StorageMode,
    /// CLI override for the default model ID.
    #[serde(skip)]
    pub default_model_override: Option<String>,
    /// CLI override for reasoning effort.
    #[serde(skip)]
    pub reasoning_effort_override: Option<ReasoningEffort>,
    /// CLI override for the web search model ID.
    #[serde(skip)]
    pub web_search_model_override: Option<String>,
    /// CLI override for the session summary model ID.
    #[serde(skip)]
    pub session_summary_model_override: Option<String>,
    /// CLI override for YOLO mode (auto-approve all permissions).
    /// Takes precedence over default settings.
    #[serde(skip)]
    pub default_yolo_mode: bool,
    /// Start sessions in auto permission mode (classifier) when no per-session override.
    pub default_auto_mode: bool,
    /// CLI memory override preserved across config and remote-setting refreshes.
    #[serde(skip)]
    pub memory_enabled_override: Option<bool>,
    /// Original CLI subagents tri-state (`--no-subagents` is `Some(false)`), preserved for re-resolution when remote settings are refreshed on /new.
    #[serde(skip)]
    pub cli_subagents: Option<bool>,
    /// Resolved memory configuration, including the disabled state so mode is
    /// pinned when a session is spawned.
    /// Resolved by [`RuntimeResolutionContext`] in [`Config::resolve_runtime_fields`].
    #[serde(skip)]
    pub memory_config: Option<crate::config::MemoryConfig>,
    /// CLI override: path to an agent profile (.md file with YAML frontmatter).
    #[serde(skip)]
    pub agent_profile_path: Option<PathBuf>,
    /// Client version string (e.g., "0.1.77 (abc1234)").
    /// Set by the TUI/CLI launcher and used as fallback when clients don't provide clientVersion.
    #[serde(skip)]
    pub client_version: Option<String>,
    #[serde(skip)]
    pub mode: AgentMode,
    /// Remote settings fetched from cli-chat-proxy at startup.
    /// Used for upload limits (replaces on-demand /v1/storage/limits fetch).
    #[serde(skip)]
    pub remote_settings: Option<crate::util::config::RemoteSettings>,
    #[serde(skip)]
    pub cli_agents: Vec<xai_grok_agent::config::AgentDefinition>,
    #[serde(skip)]
    pub cli_agent_overrides: CliAgentOverrides,
    /// Whether subagent (task tool) support is enabled.
    /// Enabled by default; disabled only via `GROK_SUBAGENTS=0` or `[subagents] enabled = false`.
    /// Not remotely gated.
    #[serde(skip)]
    pub subagents_enabled: bool,
    /// Resolved max subagent nesting depth (see [`crate::config::SubagentsConfig::resolve_max_depth`]).
    #[serde(skip)]
    pub subagents_max_depth: u32,
    #[serde(skip)]
    pub subagents_max_concurrent: usize,
    /// Resolved concurrent subagent turn-sampling limit feeding the shared semaphore.
    /// See [`crate::config::SubagentsConfig::resolve_sampling_limit`].
    #[serde(skip)]
    pub subagents_sampling_limit: usize,
    #[serde(skip)]
    pub subagents_limit_behavior:
        xai_grok_tools::implementations::grok_build::task::admission::LimitBehavior,
    #[serde(skip)]
    pub workflow_max_concurrent_agents: usize,
    #[serde(skip)]
    pub media_gen_batch_limits: xai_grok_tools::media_gen_limits::MediaGenBatchLimits,
    /// Per-subagent model ID overrides from `[subagents.models]` in config.toml.
    /// Keys are agent names, values are model IDs.
    /// Set alongside `subagents_enabled` from `SubagentsConfig::resolve()`.
    #[serde(skip)]
    pub subagent_model_overrides: std::collections::HashMap<String, String>,
    /// Per-subagent enable/disable toggles from `[subagents.toggle]` in config.toml.
    /// Keys are agent names, values are booleans. Omitted agents default to enabled.
    #[serde(skip)]
    pub subagent_toggle: std::collections::HashMap<String, bool>,
    /// Trust-independent roles from inline, user, and bundled sources.
    #[serde(skip)]
    pub subagent_roles:
        std::collections::HashMap<String, xai_grok_subagent_resolution::config::SubagentRole>,
    /// Trust-independent personas from inline, user, and bundled sources.
    #[serde(skip)]
    pub subagent_personas:
        std::collections::HashMap<String, xai_grok_subagent_resolution::config::SubagentPersona>,
    /// Whether web search is force-disabled via `--disable-web-search` CLI flag.
    /// When true, the web search tool is never added to the agent toolset regardless of available credentials.
    #[serde(default)]
    pub disable_web_search: bool,
    /// Whether the runtime turn-end TodoGate is force-enabled via the `--todo-gate` CLI flag. Session-scoped, not persisted.
    /// When true, flips the runtime policy's `enabled` bit on regardless of remote settings or the built-in default (which is `false`).
    /// The gate does not currently run: it also requires `AgentDefinition::carries_task_completion_discipline`, which returns `false` for every agent, and it is also off while a `/goal` is active.
    #[serde(skip)]
    pub todo_gate: bool,
    /// Path for the Layer-3 LazinessDetector debug log (`--laziness-debug-log`). When `Some`, the classifier fires after every turn, bypassing the idle wait, the per-model enable gate, and the nudge cap.
    /// It appends a JSONL line per fire to this file. Observation-only: no nudges are injected in this mode. Session-scoped, not persisted.
    #[serde(skip)]
    pub laziness_debug_log: Option<std::path::PathBuf>,
    /// Whether tools should respect `.gitignore` patterns. When `true`, all tools including `read_file` block gitignored files. When `false` (default), each tool applies its own default (`read_file` allows, others block).
    /// Resolved by [`crate::config::ToolsConfig::resolve`].
    #[serde(skip)]
    pub respect_gitignore: bool,
    /// When `true` (and no valid `zdr_video_output_s3` bucket is set), `MvpAgent::prepare_video_gen_config` marks the video tools zdr-restricted.
    /// They stay advertised but short-circuit at call time with setup guidance.
    /// Resolved by [`crate::config::ToolsConfig::resolve`].
    #[serde(skip)]
    pub disable_zdr_incompatible_tools: bool,
    /// S3 config for ZDR video output (presigned upload to team bucket).
    /// Only used when `disable_zdr_incompatible_tools` is `true` and the config is valid.
    /// Resolved by [`crate::config::ToolsConfig::resolve`].
    #[serde(skip)]
    pub zdr_video_output_s3:
        Option<xai_grok_tools::implementations::grok_build::video_gen::ZdrVideoOutputS3Config>,
    /// Whether to enrich path-not-found errors with CWD reminders, "dropped repo folder" correction, and similar-name suggestions. Default `false`. Enabled via remote settings.
    /// Serialized to `config.json` on GCS so traces can distinguish which sessions had path-not-found hints active.
    #[serde(default)]
    pub path_not_found_hints: bool,
    /// Whether to fetch managed MCP configs from the managed connectors service at startup.
    /// Resolved by [`crate::config::ManagedMcpsConfig::resolve`].
    /// Precedence: env var > config.toml > remote settings > default (off in headless, on in interactive).
    #[serde(skip)]
    pub managed_mcps_enabled: bool,
    #[serde(skip)]
    pub managed_mcp_gateway_tools_enabled: bool,
    /// Resolved vendor-compat config (env > `[compat]` TOML > feature flag > default ON).
    /// Built from `compat` and `remote_settings` in `resolve_runtime_fields`.
    /// Threaded into skills / rules / AGENTS.md discovery.
    #[serde(skip)]
    pub compat_resolved: CompatConfig,
    /// Enforced requirement pins from `requirements.toml`.
    #[serde(skip)]
    pub requirements: Requirements,
    #[serde(skip)]
    pub web_search_model: String,
    /// Optional Google `url_context` model pin for `web_fetch` (`None` = local `reqwest`+`htmd`).
    #[serde(skip)]
    pub web_fetch_model: Option<String>,
    /// Session title model.
    /// None when unset; build_summary_client falls back to the session model (G2 ruling 2026-09-18); explicit config.toml `models.session_summary` / CLI / env / remote pin still win.
    #[serde(skip)]
    pub session_summary_model: Option<String>,
    /// Image describe model (`grok-4.6` default via `ModelOverrideConfig::resolve`).
    #[serde(skip)]
    pub image_description_model: Option<String>,
    /// Next-prompt suggestion model pin (`env > [models] prompt_suggestion > remote`).
    /// Consumed with a catalog guard by `handle_suggest_prompt`; see `ModelOverrideConfig::resolve`.
    #[serde(skip)]
    pub prompt_suggest_model_pin: crate::config::PromptSuggestModelPin,
}
#[derive(Debug, Clone, Default)]
pub struct CliAgentOverrides {
    pub tools: Option<Vec<String>>,
    pub disallowed_tools: Option<Vec<String>>,
    pub permission_rules: Vec<xai_grok_workspace::permission::types::PermissionRule>,
    pub max_turns: Option<u32>,
    pub permission_mode: Option<xai_grok_agent::config::PermissionMode>,
}
impl CliAgentOverrides {
    /// Apply to the *main-session* agent, which the operator defines directly: the flags are authoritative, so they replace the agent's own fields.
    /// Spawned subagents instead layer these on top of an author's definition; see [`Self::apply_to_subagent_definition`].
    pub(crate) fn apply_to_definition(&self, def: &mut xai_grok_agent::config::AgentDefinition) {
        if let Some(ref tools) = self.tools {
            def.tools = tools.clone();
        }
        if let Some(ref dt) = self.disallowed_tools {
            def.disallowed_tools = dt.clone();
        }
        if let Some(ref pm) = self.permission_mode {
            def.permission_mode = pm.clone();
        }
    }
    /// Subagent variant of [`Self::apply_to_definition`].
    /// Records the flags as session-clamp state instead of overwriting the agent author's own fields.
    /// Intersects child permission capabilities BEFORE layering parent session overrides so parent
    /// overrides can never widen a child past its declared ceiling (e.g. `Plan` or `DontAsk`).
    /// See [`AgentDefinition::session_tools_allowlist`].
    pub(crate) fn apply_to_subagent_definition(
        &self,
        def: &mut xai_grok_agent::config::AgentDefinition,
    ) {
        def.session_tools_allowlist = self.tools.clone();
        def.session_tools_denylist = self.disallowed_tools.clone();
        if let Some(ref parent_mode) = self.permission_mode {
            let mut child_caps = def.child_permission_ceiling();
            if def.plugin_name.is_some() {
                child_caps = child_caps.intersect(PermissionMode::Default.capabilities());
            }
            let intersected = parent_mode.capabilities().intersect(child_caps);
            def.permission_capabilities_ceiling = Some(intersected);
            def.permission_mode = PermissionMode::from_capabilities(intersected);
            def.permission_mode_explicit = true;
        }
    }
    pub(crate) fn has_definition_overrides(&self) -> bool {
        self.tools.is_some() || self.disallowed_tools.is_some() || self.permission_mode.is_some()
    }
}
/// Intersect parent and child permission capabilities explicitly.
/// Neither parent overrides (`BypassPermissions`/`AcceptEdits`/`Auto`) nor child frontmatter may
/// widen authority past the greatest lower bound (`Auto`, `DontAsk`, and `Plan` are incomparable).
fn resolve_subagent_permission_mode(
    own: PermissionMode,
    parent: &PermissionMode,
) -> PermissionMode {
    let intersected = parent.capabilities().intersect(own.capabilities());
    PermissionMode::from_capabilities(intersected)
}
pub use xai_grok_agent::config::AgentDefinition;
pub use xai_grok_agent::config::Effort;
pub use xai_grok_agent::config::PermissionMode;
pub use xai_grok_shared::ui_config::{ContextualHints, UiConfig};
/// Set in `config.toml` under `[agent]`: Priority (highest to lowest): ACP session-level `_meta.agentProfile`
/// CLI `--agent-profile` flag `[agent]` config.toml section (this config) `GROK_AGENT` env var
/// Default `grok-build` agent
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct AgentSelectionConfig {
    /// Name of a built-in or discovered agent definition.
    /// Looked up via `xai_grok_agent::discovery::by_name_in_cwd()`.
    /// Examples: "grok-build", "browser-use", or a custom agent name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Path to an agent definition file (.md with YAML frontmatter).
    /// Supports environment variable expansion (e.g., `$HOME/.grok/agents/my-agent.md`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definition: Option<PathBuf>,
    /// Global system-prompt identity label. Per-model override wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_label: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default)]
pub struct SessionConfig {
    /// Context window usage percentage (0-100) at which auto-compact is triggered. `None` means the user didn't set it.
    /// The resolver in `crate::util::config::resolve_auto_compact_threshold_percent` falls through to remote tiers and then the hardcoded default 85.
    /// Read this field via the resolver, not directly, to honor the full precedence chain (env, per-model, remote, default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_threshold_percent: Option<u8>,
    /// When enabled, the session will parse .envrc in the workspace directory and inject the environment variables into bash commands.
    /// Defaults to `true` when unset.
    /// `Option<bool>` so `None` round-trips as absent on disk (managed config wins over default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_envrc: Option<bool>,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct RepoChangesDedupConfig {
    pub enabled: bool,
    /// Include inline content even when references exist.
    pub include_inline_fallback: bool,
    /// Omit inline content larger than this (0 means no limit).
    pub max_inline_bytes: usize,
    pub dedup_untracked: bool,
    pub dedup_binary: bool,
    /// Skip untracked files larger than this (0 means no limit).
    pub untracked_max_bytes: usize,
    pub untracked_exclude_globs: Vec<String>,
}
impl RepoChangesDedupConfig {}
impl Default for RepoChangesDedupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            include_inline_fallback: false,
            max_inline_bytes: 0,
            dedup_untracked: true,
            dedup_binary: true,
            untracked_max_bytes: 0,
            untracked_exclude_globs: Vec::new(),
        }
    }
}
impl Default for Config {
    fn default() -> Self {
        let endpoints = EndpointsConfig::default();
        let mut cfg = Self {
            features: Features::default(),
            goal: GoalConfig::default(),
            workflows: WorkflowsConfig::default(),
            doom_loop_recovery: crate::util::config::DoomLoopRecoverySettings::default(),
            long_reasoning_reminder: crate::util::config::LongReasoningReminderSettings::default(),
            worktree: WorktreeConfigSection::default(),
            auto_mode: AutoModeConfig::default(),
            prompt_suggestions: crate::util::config::PromptSuggestConfig::default(),
            file_acceleration: xai_grok_config_types::FileAccelerationConfig::default(),
            feature_values: BTreeMap::new(),
            config_models: IndexMap::new(),
            config_warnings: Vec::new(),
            grok_com_config: GrokComConfig::default(),
            login_device_flow: None,
            auth_providers: IndexMap::new(),
            model_commands: BTreeMap::new(),
            model_providers: IndexMap::new(),
            hints: None,
            ui: UiConfig::default(),
            toolset: ShellToolsetConfig::default(),
            shell_environment_policy: ShellEnvironmentPolicyKnownKeys::default(),
            endpoints,
            telemetry: TelemetryConfig::default(),
            session: SessionConfig::default(),
            agent: AgentSelectionConfig::default(),
            repo_changes_dedup: RepoChangesDedupConfig::default(),
            skills: SkillsConfig::default(),
            compat: CompatConfigToml::default(),
            plugins: PluginsConfig::default(),
            feedback: FeedbackConfig::default(),
            paths: PathsConfig::default(),
            cli: CliConfig::default(),
            models: ModelsConfig::default(),
            harness: HarnessConfig::default(),
            relay: RelayConfig::default(),
            hub: HubConfig::default(),
            cursor_worker: CursorWorkerConfig::default(),
            worktree_pool: WorktreePoolConfig::default(),
            sandbox: SandboxSettingsConfig::default(),
            mcp_servers: std::collections::HashMap::new(),
            disabled_mcp_servers: Vec::new(),
            disabled_mcp_tools: std::collections::HashMap::new(),
            subagents: crate::config::SubagentsConfig::default(),
            memory: crate::config::MemorySettings::default(),
            memory_v2: crate::config::MemoryV2Settings::default(),
            compaction: CompactionConfig::default(),
            responses_ws: ResponsesWsRolloutConfig::default(),
            agent_teams: AgentTeamsConfig::default(),
            managed_mcps: crate::config::ManagedMcpsConfig::default(),
            auth: None,
            desktop: None,
            announcements: Vec::new(),
            tips: None,
            permission: PermissionKnownKeys::default(),
            tools: crate::config::ToolsConfig::default(),
            storage: StorageConfig::default(),
            marketplace: MarketplaceConfig::default(),
            diagnostics: DiagnosticsConfig::default(),
            storage_mode: StorageMode::resolve(None, None),
            default_model_override: None,
            reasoning_effort_override: None,
            web_search_model_override: None,
            session_summary_model_override: None,
            default_yolo_mode: false,
            default_auto_mode: false,
            agent_profile_path: None,
            client_version: Some(xai_grok_version::VERSION.to_string()),
            mode: AgentMode::default(),
            remote_settings: None,
            cli_agents: Vec::new(),
            cli_agent_overrides: CliAgentOverrides::default(),
            subagents_enabled: true,
            subagents_max_depth: crate::config::SubagentsConfig::DEFAULT_MAX_DEPTH,
            subagents_max_concurrent:
                xai_grok_tools::implementations::grok_build::task::admission::DEFAULT_MAX_CONCURRENT,
            subagents_sampling_limit:
                xai_grok_tools::implementations::grok_build::task::admission::DEFAULT_MAX_CONCURRENT,
            subagents_limit_behavior: Default::default(),
            workflow_max_concurrent_agents:
                crate::session::workflow::host_service::DEFAULT_WORKFLOW_MAX_CONCURRENT_AGENTS,
            media_gen_batch_limits: xai_grok_tools::media_gen_limits::MediaGenBatchLimits::default(
            ),
            subagent_model_overrides: std::collections::HashMap::new(),
            subagent_toggle: std::collections::HashMap::new(),
            subagent_roles: std::collections::HashMap::new(),
            subagent_personas: std::collections::HashMap::new(),
            disable_web_search: false,
            todo_gate: false,
            laziness_debug_log: None,
            respect_gitignore: false,
            disable_zdr_incompatible_tools: false,
            zdr_video_output_s3: None,
            path_not_found_hints: false,
            memory_enabled_override: None,
            cli_subagents: None,
            memory_config: None,
            managed_mcps_enabled: true,
            managed_mcp_gateway_tools_enabled: false,
            compat_resolved: CompatConfig::default(),
            requirements: Requirements::default(),
            web_search_model: crate::models::default_web_search_model().to_owned(),
            web_fetch_model: crate::models::default_web_fetch_model().map(str::to_owned),
            session_summary_model: None,
            image_description_model: None,
            prompt_suggest_model_pin: crate::config::PromptSuggestModelPin::Unpinned,
        };
        cfg.apply_env_overrides();
        cfg
    }
}
/// `[features]` booleans read straight off the raw TOML, with no [`Features`] field. The catch-all in [`Features`] types every such key, so this list only decides which of them are known enough not to warn.
/// A key missing from it costs a visible false alarm, not a silent hole in the check. `image_edit` is left out on purpose, because only a pin sets it, so a plain entry in a user's config stays an unrecognized key.
pub(crate) const UNMIRRORED_BOOLEAN_FEATURES: &[&str] = &[
    "campaigns",
    "remember_mode",
    "remote_fetch",
    "zdr_access_enabled",
];
/// A value written where a boolean was meant.
/// Only these fail the load, so a key carrying some later release's typed value does not stop an older build from starting on the same config.
fn reads_as_a_boolean(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(text) => {
            matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "true" | "false" | "yes" | "no" | "on" | "off" | "1" | "0"
            )
        }
        toml::Value::Integer(number) => matches!(*number, 0 | 1),
        _ => false,
    }
}
/// No file is named: the load sees one merged document.
fn non_boolean_feature_error(path: &str, value: &toml::Value) -> String {
    let found = match value {
        toml::Value::String(text) => format!("the quoted \"{text}\""),
        toml::Value::Integer(number) => number.to_string(),
        other => other.type_str().to_owned(),
    };
    format!("{path}: expected true or false, found {found}")
}
/// Config paths read by raw-layer resolvers, not [`Config`] serde fields, so `serde_ignored` must not report them as unrecognized keys.
const NON_SERDE_CONFIG_PATHS: &[&str] = &[
    crate::util::config::SLASH_COMMAND_TAGS_CONFIG_PATH,
    "grok_com_config.login_device_flow",
    "cli.grove",
    "cli.grove_worktree",
    "cli.nfs_worktree",
];
/// [`NON_SERDE_CONFIG_PATHS`] plus the multi-path groups, every registered feature, every
/// [`UNMIRRORED_BOOLEAN_FEATURES`] key, and the managed policy pins (no-op in plain config.toml).
fn is_non_serde_config_path(path: &str) -> bool {
    NON_SERDE_CONFIG_PATHS.contains(&path)
        || xai_grok_workspace::permission::resolution::MANAGED_POLICY_CONFIG_KEYS.contains(&path)
        || crate::util::config::WEB_SEARCH_DOMAIN_CONFIG_PATHS.contains(&path)
        || FEATURES.iter().any(|spec| spec.path == path)
        || path
            .strip_prefix("features.")
            .is_some_and(|key| UNMIRRORED_BOOLEAN_FEATURES.contains(&key))
}
/// Parse `[auth_provider.<name>]` tables leniently: a malformed entry warns (surfaced by `grok inspect`) and is skipped.
/// Skipping fails closed for the models referencing the entry instead of failing the whole config.
fn parse_auth_providers(
    raw_config: &toml::Value,
) -> (
    IndexMap<String, xai_grok_config_types::AuthProviderConfig>,
    Vec<super::config_model_override_parse::ConfigWarning>,
) {
    use super::config_model_override_parse::{ConfigWarning, ConfigWarningKind};
    let mut providers = IndexMap::new();
    let mut warnings = Vec::new();
    let Some(section) = raw_config.get("auth_provider") else {
        return (providers, warnings);
    };
    let Some(table) = section.as_table() else {
        warnings.push(ConfigWarning::auth_provider_section(
            ConfigWarningKind::NotATable,
            format!(
                "`auth_provider` must be a table of [auth_provider.<name>] entries, got {}; \
                 all auth providers ignored",
                section.type_str()
            ),
        ));
        return (providers, warnings);
    };
    for (name, value) in table {
        let mut unknown = Vec::new();
        match serde_ignored::deserialize::<_, _, xai_grok_config_types::AuthProviderConfig>(
            value.clone(),
            |path| unknown.push(path.to_string()),
        ) {
            Ok(provider) => {
                for key in unknown {
                    warnings.push(ConfigWarning::auth_provider(
                        name,
                        Some(key.as_str()),
                        ConfigWarningKind::UnknownField,
                        "unrecognized key; field ignored".to_owned(),
                    ));
                }
                for (field, kind, reason) in auth_config_issues(&provider) {
                    warnings.push(ConfigWarning::auth_provider(
                        name,
                        Some(field),
                        kind,
                        reason,
                    ));
                }
                providers.insert(name.clone(), provider);
            }
            Err(_) => {
                warnings.push(ConfigWarning::auth_provider(
                    name,
                    None,
                    ConfigWarningKind::InvalidValue,
                    "failed to parse provider, referencing models resolve with no credential"
                        .to_owned(),
                ));
            }
        }
    }
    (providers, warnings)
}
impl Config {
    /// Reject invalid glob patterns in the model-filter lists at config load, so a typo fails loudly instead of silently changing availability.
    pub(crate) fn validate_model_filters(&self) -> Result<(), String> {
        for (field, list) in [
            ("allowed_models", &self.models.allowed_models),
            ("disabled_models", &self.models.disabled_models),
            ("hidden_models", &self.models.hidden_models),
        ] {
            if let Err(bad) = crate::agent::remote_config::ModelGlobSet::compile(list.as_deref()) {
                return Err(format!(
                    "{field} has an invalid pattern: {}. Patterns use * and ? wildcards.",
                    bad.join(", ")
                ));
            }
        }
        Ok(())
    }
    /// Build an `AuthManager` with the configured proxy URL applied.
    pub fn create_auth_manager(&self) -> AuthManager {
        AuthManager::new_with_proxy_base_url(
            &crate::util::grok_home::grok_home(),
            self.grok_com_config.clone(),
            self.endpoints.proxy_url(),
        )
    }
    /// Deserialize the merged `base` document, also returning the ignored key paths whose top-level key appears in `user_config`.
    /// Paths outside it can only come from the serialized-defaults half of the merge and must not be blamed on the user.
    fn deserialize_collecting_unrecognized(
        base: toml::Value,
        user_config: &toml::Value,
    ) -> Result<(Self, Vec<String>), String> {
        let mut unused_keys = Vec::new();
        let config: Self = serde_ignored::deserialize(base, |path| {
            unused_keys.push(path.to_string());
        })
        .map_err(|e| e.to_string())?;
        let entries = &config.features.entries;
        unused_keys.extend(
            entries
                .flags
                .keys()
                .chain(&entries.ignored)
                .map(|key| format!("features.{key}")),
        );
        let unrecognized_keys = match user_config.as_table() {
            Some(user_table) => unused_keys
                .into_iter()
                .filter(|path| {
                    let top_level = path.split('.').next().unwrap_or(path);
                    user_table.contains_key(top_level)
                })
                .filter(|path| !is_non_serde_config_path(path))
                .collect(),
            None => Vec::new(),
        };
        Ok((config, unrecognized_keys))
    }
    /// Parses arbitrary TOML, including cached documents, without granting execution.
    pub fn new_from_toml_cfg(raw_config: &toml::Value) -> Result<Self, String> {
        Self::parse_config(raw_config, None)
    }

    pub fn from_loaded_config(loaded: &xai_grok_config::LoadedConfig) -> Result<Self, String> {
        Self::parse_config(loaded, Some(loaded)).inspect_err(|_| loaded.revoke())
    }

    #[cfg(test)]
    pub(crate) fn with_test_login(mut self, command: &str) -> Self {
        self.grok_com_config.auth_provider_command =
            Some(xai_grok_login::LoginCommand::for_test(command));
        drop_model_tables_under_external_auth(&mut self);
        self
    }

    fn parse_config(
        raw_config: &toml::Value,
        loaded: Option<&xai_grok_config::LoadedConfig>,
    ) -> Result<Self, String> {
        let raw_config = &xai_grok_login::expand_auth_alias(raw_config);
        super::model_providers::validate_route_inputs(raw_config)?;
        if let Some(models) = raw_config.get("model").and_then(toml::Value::as_table) {
            for (row, model) in models {
                if let Some(value) = model.get("tool_search_variants") {
                    value
                        .clone()
                        .try_into::<xai_grok_sampling_types::ToolSearchVariants>()
                        .map_err(|error| format!("model.{row}.tool_search_variants: {error}"))?;
                }
            }
        }
        let super::config_model_override_parse::ParsedModelOverrides {
            models: config_models,
            warnings: config_warnings,
        } = super::config_model_override_parse::parse_model_overrides(raw_config);
        let (mut auth_providers, auth_provider_warnings) = parse_auth_providers(raw_config);
        let (model_providers, mut model_provider_warnings) = parse_model_providers(raw_config);
        super::model_providers::validate_provider_bindings(&config_models, &model_providers)?;
        validate_baked_tool_search()?;
        for (model_id, model) in &config_models {
            // MGW F1 (apex-ayl.115): server-tool pairing violations are
            // structurally invalid requests — a loud config-load
            // rejection naming the value (FIX-PASS R4; the
            // mtls_cert_dir check below is the precedent).
            if let Err(e) = validate_server_tool_pairing(model_id, model) {
                return Err(e);
            }
            if let Err(e) = validate_tool_search_mode(model_id, model) {
                return Err(e);
            }
            if let Err(e) = validate_tool_search_variants_row(model_id, model) {
                return Err(e);
            }
            let Some(cert_dir) = model.mtls_cert_dir.as_deref() else {
                continue;
            };
            if cert_dir.as_os_str().is_empty() {
                return Err(format!("model.{model_id}.mtls_cert_dir must not be empty"));
            }
            let base_url = model.base_url.as_deref().ok_or_else(|| {
                format!("model.{model_id}.mtls_cert_dir requires base_url in the same model table")
            })?;
            let parsed_url = url::Url::parse(base_url)
                .map_err(|error| format!("model.{model_id}.base_url is invalid: {error}"))?;
            if parsed_url.scheme() != "https" || parsed_url.host_str().is_none() {
                return Err(format!(
                    "model.{model_id}.base_url must be an HTTPS URL with a host when mtls_cert_dir is set"
                ));
            }
            if model.api_base_url.is_some() {
                return Err(format!(
                    "model.{model_id} cannot set both mtls_cert_dir and api_base_url; an mTLS identity must have one destination"
                ));
            }
            if let Some(provider_id) = model.model_provider.as_deref()
                && model_providers
                    .get(provider_id)
                    .is_some_and(|provider| provider.api_base_url.is_some())
            {
                return Err(format!(
                    "model.{model_id} cannot use model_providers.{provider_id}.api_base_url with mtls_cert_dir; an mTLS identity must have one destination"
                ));
            }
        }
        let reserved = auth_providers
            .keys()
            .filter(|name| name.starts_with("model_provider:"))
            .cloned()
            .collect::<Vec<_>>();
        for name in reserved {
            auth_providers.shift_remove(&name);
            model_provider_warnings.push(super::config_model_override_parse::ConfigWarning::model_provider(
                name.trim_start_matches("model_provider:"),
                Some("auth"),
                super::config_model_override_parse::ConfigWarningKind::ConflictingFields,
                "the model_provider: prefix is reserved for inline authentication, conflicting commands ignored".to_owned(),
            ));
        }
        for (id, provider) in &model_providers {
            if let Some(auth) = &provider.auth {
                let synthetic = model_provider_auth_name(id);
                if raw_config
                    .get("auth_provider")
                    .and_then(|table| table.get(&synthetic))
                    .is_none()
                {
                    auth_providers.insert(synthetic, auth.clone());
                }
            }
        }
        let mut base = toml::Value::try_from(Self::default()).map_err(|e| e.to_string())?;
        if let toml::Value::Table(ref mut t) = base {
            t.remove("model");
        }
        let mut raw_without_model_sections = raw_config.clone();
        if let toml::Value::Table(ref mut t) = raw_without_model_sections {
            t.remove("model");
            t.remove("auth_provider");
            t.remove("model_providers");
        }
        let parsed_mcp_servers =
            crate::util::config::parse_mcp_servers_from_toml(&raw_without_model_sections);
        if let toml::Value::Table(ref mut t) = raw_without_model_sections {
            t.remove("mcp_servers");
        }
        crate::config::deep_merge_toml(&mut base, &raw_without_model_sections);
        if let toml::Value::Table(ref mut t) = base {
            t.remove("mcp_servers");
        }
        let (mut config, mut unrecognized_keys) =
            Self::deserialize_collecting_unrecognized(base, &raw_without_model_sections)?;
        config.harness.merge_deprecated_keys();
        config.mcp_servers = parsed_mcp_servers.into_iter().collect();
        config.config_models = config_models;
        config.config_warnings = config_warnings;
        config.auth_providers = auth_providers;
        config.model_providers = model_providers;
        for spec in FEATURES {
            let Some(&value) = config.features.entries.flags.get(spec.key) else {
                continue;
            };
            config.feature_values.insert(spec.id, value);
        }
        config.config_warnings.extend(auth_provider_warnings);
        config.config_warnings.extend(model_provider_warnings);
        unrecognized_keys.sort();
        for key in unrecognized_keys {
            config.config_warnings.push(
                super::config_model_override_parse::ConfigWarning::config_key(
                    key,
                    super::config_model_override_parse::ConfigWarningKind::UnknownField,
                    "unrecognized config key".to_owned(),
                ),
            );
        }
        let declared_provider_names: std::collections::HashSet<&str> = raw_config
            .get("auth_provider")
            .and_then(toml::Value::as_table)
            .map(|t| t.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let declared_model_provider_names: std::collections::HashSet<&str> = raw_config
            .get("model_providers")
            .and_then(toml::Value::as_table)
            .map(|t| t.keys().map(String::as_str).collect())
            .unwrap_or_default();
        for (model_key, model) in &config.config_models {
            if let Some(ref name) = model.auth_provider
                && !config.auth_providers.contains_key(name)
                && !declared_provider_names.contains(name.as_str())
            {
                config.config_warnings.push(
                    super::config_model_override_parse::ConfigWarning::model(
                        model_key,
                        Some("auth_provider"),
                        super::config_model_override_parse::ConfigWarningKind::InvalidValue,
                        format!(
                            "references [auth_provider.{name}], which is not defined; \
                             the model resolves with no provider credential"
                        ),
                    ),
                );
            }
            if let Some(ref id) = model.model_provider
                && !config.model_providers.contains_key(id)
                && !declared_model_provider_names.contains(id.as_str())
            {
                config.config_warnings.push(
                    super::config_model_override_parse::ConfigWarning::model(
                        model_key,
                        Some("model_provider"),
                        super::config_model_override_parse::ConfigWarningKind::InvalidValue,
                        format!(
                            "references [model_providers.{id}], which is not defined; \
                             provider defaults are not applied — the model uses its own \
                             credential if set, otherwise fails closed on a custom endpoint"
                        ),
                    ),
                );
            }
        }
        for (id, provider) in &config.model_providers {
            if let Some(ref name) = provider.auth_provider
                && !config.auth_providers.contains_key(name)
                && !declared_provider_names.contains(name.as_str())
            {
                config.config_warnings.push(
                    super::config_model_override_parse::ConfigWarning::model_provider(
                        id,
                        Some("auth_provider"),
                        super::config_model_override_parse::ConfigWarningKind::InvalidValue,
                        format!(
                            "references [auth_provider.{name}], which is not defined; \
                             inheriting models fail closed with no provider credential"
                        ),
                    ),
                );
            }
        }
        if let Some(problem) = config.ui.status_line.problem() {
            config.config_warnings.push(
                super::config_model_override_parse::ConfigWarning::config_key(
                    "ui.status_line".to_owned(),
                    super::config_model_override_parse::ConfigWarningKind::InvalidValue,
                    problem.to_string(),
                ),
            );
        }
        for key in config.ui.status_line.unknown_keys() {
            config.config_warnings.push(
                super::config_model_override_parse::ConfigWarning::config_key(
                    format!("ui.status_line.{key}"),
                    super::config_model_override_parse::ConfigWarningKind::UnknownField,
                    "unrecognized config key".to_owned(),
                ),
            );
        }
        super::config_model_override_parse::log_config_warnings(&config.config_warnings);
        config.grok_com_config = match loaded {
            Some(loaded) => {
                config.model_commands = loaded.model_commands().clone();
                GrokComConfig::from_loaded_config(loaded)
            }
            None => GrokComConfig::from_effective_config(raw_config),
        }
        .map_err(|error| error.to_string())?;
        if config
            .grok_com_config
            .auth_provider_command
            .as_ref()
            .is_some_and(|command| {
                !command.permits_models(
                    config.endpoints.models_base_url.as_deref(),
                    config.endpoints.models_list_url.as_deref(),
                )
            })
        {
            config.grok_com_config.auth_provider_command = None;
        }
        drop_model_tables_under_external_auth(&mut config);
        config.login_device_flow = match raw_config
            .get("grok_com_config")
            .and_then(toml::Value::as_table)
            .and_then(|t| t.get("login_device_flow"))
        {
            None => None,
            Some(toml::Value::Boolean(value)) => Some(*value),
            Some(other) => {
                config.config_warnings.push(
                    super::config_model_override_parse::ConfigWarning::config_key(
                        "grok_com_config.login_device_flow".to_string(),
                        super::config_model_override_parse::ConfigWarningKind::InvalidValue,
                        format!("expected a boolean, got {}", other.type_str()),
                    ),
                );
                None
            }
        };
        if config.client_version.is_none() {
            config.client_version = Self::default().client_version;
        }
        let model_overrides =
            crate::config::ModelOverrideConfig::resolve(None, None, raw_config, None);
        config.web_search_model = model_overrides.web_search;
        config.web_fetch_model = model_overrides.web_fetch;
        config.session_summary_model = model_overrides.session_summary;
        config.image_description_model = model_overrides.image_description;
        config.prompt_suggest_model_pin = model_overrides.prompt_suggestion;
        config.apply_env_overrides();
        Ok(config)
    }
    /// Populate trust-independent `#[serde(skip)]` subagent base fields.
    /// Must be called after `new_from_toml_cfg` on the **primary startup path** before the config is handed to `MvpAgent`.
    /// Project definitions are overlaid per cwd after that cwd's authoritative folder-trust resolve.
    pub(crate) fn resolve_subagents(&mut self, cli_flag: Option<bool>, raw_config: &toml::Value) {
        let sa = crate::config::SubagentsConfig::resolve(cli_flag, raw_config);
        let remote_settings = self.remote_settings.clone();
        self.resolve_subagent_limits(&sa, remote_settings.as_ref());
        self.subagents_enabled = sa.enabled;
        self.subagent_model_overrides = sa.models;
        self.subagent_toggle = sa.toggle;
        self.subagent_roles = sa.roles;
        self.subagent_personas = sa.personas;
        let env = std::env::var(crate::config::SubagentsConfig::ENV_MAX_DEPTH).ok();
        let remote = self
            .remote_settings
            .as_ref()
            .and_then(|r| r.subagents_max_depth);
        self.subagents_max_depth =
            crate::config::SubagentsConfig::resolve_max_depth(env.as_deref(), sa.max_depth, remote);
    }
    fn resolve_subagent_limits(
        &mut self,
        sa: &crate::config::SubagentsConfig,
        remote: Option<&crate::util::config::RemoteSettings>,
    ) {
        use crate::config::SubagentsConfig;
        let env = |name: &str| std::env::var(name).ok();
        self.subagents_max_concurrent = SubagentsConfig::resolve_max_concurrent(
            env(SubagentsConfig::ENV_MAX_CONCURRENT).as_deref(),
            sa.max_concurrent,
            remote.and_then(|r| r.subagents_max_concurrent),
        );
        self.subagents_sampling_limit = SubagentsConfig::resolve_sampling_limit(
            env(SubagentsConfig::ENV_SAMPLING_LIMIT).as_deref(),
            sa.sampling_limit,
            remote.and_then(|r| r.subagents_sampling_limit),
            self.subagents_max_concurrent,
        );
        self.subagents_limit_behavior = SubagentsConfig::resolve_limit_behavior(
            env(SubagentsConfig::ENV_LIMIT_BEHAVIOR).as_deref(),
            sa.limit_behavior.as_deref(),
            remote.and_then(|r| r.subagents_limit_behavior.as_deref()),
        );
        self.workflow_max_concurrent_agents = SubagentsConfig::resolve_workflow_max_concurrent(
            env(SubagentsConfig::ENV_WORKFLOW_MAX_CONCURRENT).as_deref(),
            sa.workflow_max_concurrent,
            remote.and_then(|r| r.workflow_max_concurrent_agents),
        );
    }
    /// Resolve all `#[serde(skip)]` runtime fields that have resolver functions.
    /// Call immediately after `new_from_toml_cfg()`. Fields resolved: subagents base layers (6 fields) via `SubagentsConfig::resolve` respect_gitignore via `ToolsConfig::resolve` disable_zdr_incompatible_tools via `ToolsConfig::resolve` media_gen_batch_limits via `ToolsConfig::resolve_max_parallel_*` managed_mcps_enabled via `ManagedMcpsConfig::resolve` web_search_model / session_summary_model / image_description_model / prompt_suggest_model_pin via `ModelOverrideConfig::resolve` memory_config via typed `Config::resolve_memory` disable_web_search (CLI flag ORed with config.toml) storage_mode via `StorageMode::resolve` path_not_found_hints from remote_settings
    /// Note: `worktree_type` is resolved directly in `MvpAgent::new` via `resolve_worktree_type` since it's an agent-level field, not a Config field.
    pub fn resolve_runtime_fields(&mut self, ctx: &RuntimeResolutionContext<'_>) {
        self.cli_subagents = ctx.cli_subagents;
        self.web_search_model_override = ctx.cli_web_search_model.map(|s| s.to_owned());
        self.session_summary_model_override = ctx.cli_session_summary_model.map(|s| s.to_owned());
        self.resolve_subagents(ctx.cli_subagents, ctx.raw_config);
        let env = std::env::var(crate::config::SubagentsConfig::ENV_MAX_DEPTH).ok();
        let toml_max = ctx
            .raw_config
            .get("subagents")
            .and_then(|s| s.get("max_depth"))
            .and_then(|v| v.as_integer());
        let remote = ctx.remote_settings.and_then(|r| r.subagents_max_depth);
        self.subagents_max_depth =
            crate::config::SubagentsConfig::resolve_max_depth(env.as_deref(), toml_max, remote);
        let subagents_toml = crate::config::SubagentsConfig {
            max_concurrent: ctx
                .raw_config
                .get("subagents")
                .and_then(|s| s.get("max_concurrent"))
                .and_then(|v| v.as_integer()),
            limit_behavior: ctx
                .raw_config
                .get("subagents")
                .and_then(|s| s.get("limit_behavior"))
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            workflow_max_concurrent: ctx
                .raw_config
                .get("subagents")
                .and_then(|s| s.get("workflow_max_concurrent"))
                .and_then(|v| v.as_integer()),
            ..Default::default()
        };
        self.resolve_subagent_limits(&subagents_toml, ctx.remote_settings);
        let tools = crate::config::ToolsConfig::resolve(ctx.raw_config);
        self.respect_gitignore = match self.requirements.respect_gitignore.pinned() {
            Some(pinned) => pinned,
            None => tools.respect_gitignore,
        };
        self.disable_zdr_incompatible_tools = tools.disable_zdr_incompatible_tools;
        self.zdr_video_output_s3 = tools.zdr_video_output_s3;
        self.media_gen_batch_limits = xai_grok_tools::media_gen_limits::MediaGenBatchLimits {
            max_image: crate::config::ToolsConfig::resolve_max_parallel_image_gen_calls(
                std::env::var(crate::config::ToolsConfig::ENV_MAX_PARALLEL_IMAGE_GEN_CALLS)
                    .ok()
                    .as_deref(),
                tools.media_gen.max_parallel_image_gen_calls,
                ctx.remote_settings
                    .and_then(|r| r.max_parallel_image_gen_calls),
            ),
            max_video: crate::config::ToolsConfig::resolve_max_parallel_video_gen_calls(
                std::env::var(crate::config::ToolsConfig::ENV_MAX_PARALLEL_VIDEO_GEN_CALLS)
                    .ok()
                    .as_deref(),
                tools.media_gen.max_parallel_video_gen_calls,
                ctx.remote_settings
                    .and_then(|r| r.max_parallel_video_gen_calls),
            ),
        };
        let mcps = crate::config::ManagedMcpsConfig::resolve(
            ctx.raw_config,
            ctx.remote_settings,
            ctx.is_headless,
        );
        self.managed_mcps_enabled = mcps.enabled;
        self.managed_mcp_gateway_tools_enabled = mcps.gateway_tools_enabled;
        let models = crate::config::ModelOverrideConfig::resolve(
            ctx.cli_web_search_model,
            ctx.cli_session_summary_model,
            ctx.raw_config,
            ctx.remote_settings,
        );
        self.web_search_model = models.web_search;
        self.web_fetch_model = models.web_fetch;
        self.session_summary_model = models.session_summary;
        self.image_description_model = models.image_description;
        self.prompt_suggest_model_pin = models.prompt_suggestion;
        self.memory_enabled_override = ctx.memory_enabled_override;
        let mem = self.resolve_memory(ctx.memory_enabled_override, ctx.remote_settings);
        self.memory_config = Some(mem);
        self.disable_web_search = self.disable_web_search || ctx.disable_web_search;
        self.todo_gate = ctx.todo_gate;
        self.laziness_debug_log = ctx.laziness_debug_log.map(std::path::Path::to_path_buf);
        self.storage_mode =
            crate::config::StorageMode::resolve(ctx.storage_mode, ctx.remote_settings);
        if let Some(v) = ctx.remote_settings.and_then(|s| s.path_not_found_hints) {
            self.path_not_found_hints = v;
        }
        self.compat_resolved = xai_grok_config::compat::resolve_compat_config(
            &self.compat,
            &xai_grok_config::compat::CompatEnv::from_process(),
            ctx.remote_settings,
        );
    }
    /// The memory resolution every backend applies.
    pub fn resolve_memory(
        &self,
        memory_enabled_override: Option<bool>,
        remote: Option<&crate::util::config::RemoteSettings>,
    ) -> crate::config::MemoryConfig {
        let default_flush = crate::config::MemoryFlushSettings::default();
        let default_pruning = crate::config::PruningSettings::default();
        crate::config::MemoryConfig::resolve_settings(
            memory_enabled_override,
            &self.memory,
            &self.memory_v2,
            self.compaction
                .memory_flush
                .as_ref()
                .unwrap_or(&default_flush),
            self.compaction.pruning.as_ref().unwrap_or(&default_pruning),
            remote,
        )
    }
    /// Re-resolve eagerly-resolved runtime fields using the current `Config` state and fresh `raw_config`.
    /// Builds a [`RuntimeResolutionContext`] from the CLI flags already stored on this `Config`.
    /// Integration test coverage: `tests/test_settings_refresh.rs`.
    pub(crate) fn re_resolve_runtime_fields(&mut self, raw_config: &toml::Value) {
        match Self::new_from_toml_cfg(raw_config) {
            Ok(parsed_config) => {
                self.memory = parsed_config.memory;
                self.memory_v2 = parsed_config.memory_v2;
                self.compaction = parsed_config.compaction;
            }
            Err(error) => {
                tracing::warn!(%error, "config parse failed during runtime re-resolution");
            }
        }
        let remote_settings = self.remote_settings.clone();
        let cli_web_search_model = self.web_search_model_override.clone();
        let cli_session_summary_model = self.session_summary_model_override.clone();
        let laziness_debug_log = self.laziness_debug_log.clone();
        let ctx = RuntimeResolutionContext {
            raw_config,
            remote_settings: remote_settings.as_ref(),
            is_headless: self.mode == AgentMode::Headless,
            cli_subagents: self.cli_subagents,
            cli_web_search_model: cli_web_search_model.as_deref(),
            cli_session_summary_model: cli_session_summary_model.as_deref(),
            memory_enabled_override: self.memory_enabled_override,
            disable_web_search: self.disable_web_search,
            todo_gate: self.todo_gate,
            laziness_debug_log: laziness_debug_log.as_deref(),
            storage_mode: None,
        };
        self.resolve_runtime_fields(&ctx);
        crate::util::config::set_remote_campaigns_from_settings(self.remote_settings.as_ref());
    }
    fn apply_env_overrides(&mut self) {
        self.telemetry.apply_env_overrides();
        if let Some(mode) = env_telemetry_mode("GROK_TELEMETRY_ENABLED") {
            self.features.telemetry = Some(mode);
        }
        self.grok_com_config.pin_login_team();
    }
    /// Whether product analytics may run. Every product analytics check calls this.
    pub fn product_analytics_enabled(&self, auth: Option<&xai_grok_login::GrokAuth>) -> bool {
        self.is_telemetry_enabled() && !auth.is_some_and(|auth| auth.is_zdr_team())
    }
    pub(crate) fn is_telemetry_enabled(&self) -> bool {
        self.resolve_telemetry_mode().value.is_enabled()
    }
    pub fn is_trace_upload_enabled(&self) -> bool {
        self.resolve_trace_upload().value
    }
    pub fn is_feedback_enabled(&self) -> bool {
        self.is_feature_enabled(Feature::Feedback)
    }
    pub(crate) fn is_session_recap_enabled(&self) -> bool {
        self.is_feature_enabled(Feature::SessionRecap)
    }
    pub(crate) fn is_turn_summary_enabled(&self) -> bool {
        self.is_feature_enabled(Feature::TurnSummary)
    }
    pub(crate) fn is_voice_mode_enabled(&self) -> bool {
        self.is_feature_enabled(Feature::VoiceMode)
    }
    pub(crate) fn is_two_pass_compaction_enabled(&self) -> bool {
        self.is_feature_enabled(Feature::TwoPassCompaction)
    }
    /// Codex remote compaction v2 gate. Default ON to match current codex-rs;
    /// `[features] remote_compaction_v2 = false` (or the environment override)
    /// falls back to local compaction.
    pub(crate) fn is_remote_compaction_v2_enabled(&self) -> bool {
        self.is_feature_enabled(Feature::RemoteCompactionV2)
    }
    pub(crate) fn resolve_telemetry_mode(&self) -> Resolved<TelemetryMode> {
        if !Distribution::current().allows(Capability::Telemetry) {
            return Resolved::new(TelemetryMode::Disabled, ConfigSource::Default);
        }
        if let Some(mode) = self.requirements.telemetry.pinned() {
            return Resolved::new(mode, ConfigSource::Requirement);
        }
        if env_bool("DISABLE_TELEMETRY") == Some(true) {
            return Resolved::new(TelemetryMode::Disabled, ConfigSource::Env);
        }
        if let Some(mode) = env_telemetry_mode("GROK_TELEMETRY_ENABLED") {
            return Resolved::new(mode, ConfigSource::Env);
        }
        if let Some(mode) = self.features.telemetry {
            return Resolved::new(mode, ConfigSource::Config);
        }
        if let Some(rs) = self.remote_settings.as_ref() {
            if let Some(mode_str) = rs.telemetry_mode.as_deref()
                && let Some(mode) = TelemetryMode::parse(mode_str)
            {
                return Resolved::new(mode, ConfigSource::Remote);
            }
            if let Some(val) = rs.telemetry_enabled {
                return Resolved::new(TelemetryMode::from(val), ConfigSource::Remote);
            }
        }
        Resolved::new(TelemetryMode::Disabled, ConfigSource::Default)
    }
    pub(crate) fn resolve_trace_upload(&self) -> Resolved<bool> {
        self.resolve_trace_upload_as(Distribution::current())
    }
    fn resolve_trace_upload_as(&self, distribution: Distribution) -> Resolved<bool> {
        if !distribution.allows(Capability::Telemetry) {
            return Resolved::new(false, ConfigSource::Default);
        }
        let mode = self.resolve_telemetry_mode();
        let ff = if mode.value.is_disabled() {
            None
        } else {
            self.remote_settings
                .as_ref()
                .and_then(|s| s.trace_upload_enabled)
        };
        BoolFlag::env("GROK_TELEMETRY_TRACE_UPLOAD")
            .requirement(self.requirements.trace_upload.pinned())
            .config(self.telemetry.trace_upload)
            .feature_flag(ff)
            .default(mode.value.is_enabled())
            .resolve()
    }
    /// Resolve jemalloc heap-profile config from stored remote settings and the current gates.
    pub fn resolve_jemalloc_heap_profile(
        &self,
        data_collection_disabled: bool,
    ) -> crate::heap_profile::JemallocHeapProfileConfig {
        let rs = self.remote_settings.as_ref();
        crate::heap_profile::resolve_jemalloc_heap_profile(
            rs.and_then(|s| s.jemalloc_heap_profile_enabled),
            rs.and_then(|s| s.jemalloc_heap_profile_thresholds_bytes.as_deref()),
            rs.and_then(|s| s.jemalloc_heap_profile_poll_interval_secs),
            data_collection_disabled,
            self.resolve_trace_upload().value,
            crate::heap_profile::prof_available(),
        )
    }
    /// Scoped resolve: fresh jemalloc fields and current gates, with no remote-settings rewrite.
    pub(crate) fn resolve_jemalloc_heap_profile_from_partial(
        &self,
        jemalloc_enabled: Option<bool>,
        jemalloc_thresholds: Option<&[u64]>,
        jemalloc_poll_interval_secs: Option<u64>,
        data_collection_disabled: bool,
    ) -> crate::heap_profile::JemallocHeapProfileConfig {
        crate::heap_profile::resolve_jemalloc_heap_profile(
            jemalloc_enabled,
            jemalloc_thresholds,
            jemalloc_poll_interval_secs,
            data_collection_disabled,
            self.resolve_trace_upload().value,
            crate::heap_profile::prof_available(),
        )
    }
    pub(crate) fn trace_upload_decision_debug(&self) -> serde_json::Value {
        let telemetry = self.resolve_telemetry_mode();
        let trace_upload = self.resolve_trace_upload();
        let req = &self.requirements.trace_upload;
        serde_json::json!({
            "trace_upload": trace_upload.value,
            "trace_upload_source": trace_upload.source.to_string(),
            "telemetry_mode": telemetry.value.to_string(),
            "telemetry_source": telemetry.source.to_string(),
            "in_requirement_pin": req.pinned(),
            "in_requirement_src": req.source().map(|s| s.to_string()),
            "in_env_trace_upload": std::env::var("GROK_TELEMETRY_TRACE_UPLOAD").ok(),
            "in_env_telemetry_enabled": std::env::var("GROK_TELEMETRY_ENABLED").ok(),
            "in_env_disable_telemetry": std::env::var("DISABLE_TELEMETRY").ok(),
            "in_cfg_telemetry_trace_upload": self.telemetry.trace_upload,
            "in_cfg_features_telemetry": self.features.telemetry.map(|m| m.to_string()),
            "in_remote_trace_upload_enabled": self
                .remote_settings
                .as_ref()
                .and_then(|s| s.trace_upload_enabled),
            "has_remote_settings": self.remote_settings.is_some(),
        })
    }
    /// Server-side doom-loop check policy. It covers the `x-grok-doom-loop-check` header, trigger parsing, and confident-signal resampling, all applied by the sampler.
    /// Merged PER-FIELD across the `[doom_loop_recovery]` TOML table and the remote settings `doom_loop_recovery` object. A partial remote object only overrides the fields it sets.
    /// Gate precedence: env `GROK_DOOM_LOOP_RECOVERY` > TOML `enabled` > remote `enabled` > default ON. Each layer's `false` is an independent kill switch, and `None` IS the off state, so disabled has exactly one spelling. Tunables have no env layer (TOML > remote > default) and are clamped to their documented ranges.
    pub(crate) fn resolve_doom_loop_recovery(
        &self,
    ) -> Option<xai_grok_sampling_types::DoomLoopRecoveryPolicy> {
        use xai_grok_sampling_types::DoomLoopRecoveryPolicy as Policy;
        let remote = self
            .remote_settings
            .as_ref()
            .and_then(|s| s.doom_loop_recovery.as_ref());
        let enabled = BoolFlag::env("GROK_DOOM_LOOP_RECOVERY")
            .config(self.doom_loop_recovery.enabled)
            .feature_flag(remote.and_then(|s| s.enabled))
            .default(true)
            .resolve()
            .value;
        enabled.then(|| Policy {
            max_threshold: self
                .doom_loop_recovery
                .max_threshold
                .or(remote.and_then(|s| s.max_threshold))
                .map_or(Policy::DEFAULT_MAX_THRESHOLD, Policy::clamp_max_threshold),
            max_retries: self
                .doom_loop_recovery
                .max_retries
                .or(remote.and_then(|s| s.max_retries))
                .map_or(Policy::DEFAULT_MAX_RETRIES, Policy::clamp_max_retries),
            window_tokens: self
                .doom_loop_recovery
                .window_tokens
                .or(remote.and_then(|s| s.window_tokens))
                .map_or(
                    Policy::DEFAULT_RECOVERY_WINDOW_TOKENS,
                    Policy::clamp_window_tokens,
                ),
        })
    }
    pub(crate) fn resolve_long_reasoning_reminder(
        &self,
    ) -> crate::session::long_reasoning_reminder::LongReasoningReminder {
        crate::session::long_reasoning_reminder::LongReasoningReminder::resolve(
            &self.long_reasoning_reminder,
            self.remote_settings
                .as_ref()
                .and_then(|s| s.long_reasoning_reminder.as_ref()),
        )
    }
    /// Automatic worktree GC policy.
    /// Precedence: env kill/dry-run > `[worktree.auto_gc]` TOML > remote `worktree_auto_gc` > defaults.
    /// Platform age-expiry (`process_cwd_scan_available`: linux+macos) is enforced inside `xai_fast_worktree::maybe_auto_gc`, not here.
    pub(crate) fn resolve_worktree_auto_gc(&self) -> xai_fast_worktree::ResolvedWorktreeAutoGc {
        crate::util::config::resolve_worktree_auto_gc_from_settings(
            Some(&self.worktree.auto_gc),
            self.remote_settings
                .as_ref()
                .and_then(|s| s.worktree_auto_gc.as_ref()),
        )
    }
    /// Gate first-run auto-registration of the official xAI marketplace source. Precedence: env `GROK_OFFICIAL_MARKETPLACE_AUTO_REGISTER` > remote settings > default off.
    /// The off default means only remote settings-targeted teams get it pre-public. No managed `.requirement` pin: `marketplace_allowlist` already gates sources.
    pub(crate) fn resolve_official_marketplace_auto_register(&self) -> Resolved<bool> {
        let ff = self
            .remote_settings
            .as_ref()
            .and_then(|s| s.official_marketplace_auto_register);
        BoolFlag::env("GROK_OFFICIAL_MARKETPLACE_AUTO_REGISTER")
            .feature_flag(ff)
            .default(false)
            .resolve()
    }
    /// Every tier this config can speak for.
    /// A caller with a different remote snapshot overrides `remote` and leaves the rest.
    pub(crate) fn feature_sources(&self, feature: Feature) -> FeatureSources {
        FeatureSources {
            pin: self.requirements.pinned_feature(feature),
            config: self.feature_values.get(&feature).copied(),
            remote: feature.remote_value(self.remote_settings.as_ref()),
            ..FeatureSources::from_process_env(feature)
        }
    }
    pub fn feature(&self, feature: Feature) -> Resolved<bool> {
        feature.resolve(self.feature_sources(feature))
    }
    pub fn feature_off_reason(&self, feature: Feature) -> Option<String> {
        feature.off_reason(self.feature_sources(feature))
    }
    pub fn is_feature_enabled(&self, feature: Feature) -> bool {
        self.feature(feature).value
    }
    pub(crate) fn is_title_refresh_enabled(&self) -> bool {
        self.resolve_title_refresh().value
    }
    /// Not a registry row: a row's default is a value, this one is another feature's answer read at call time.
    /// Pinnable anyway, the pin being its own tier.
    /// Unset it follows `turn_summary`; set it to decouple them.
    pub(crate) fn resolve_title_refresh(&self) -> Resolved<bool> {
        let ff = self.remote_settings.as_ref().and_then(|s| s.title_refresh);
        BoolFlag::env("GROK_TITLE_REFRESH")
            .requirement(self.requirements.title_refresh.pinned())
            .config(self.features.title_refresh)
            .feature_flag(ff)
            .default(self.is_feature_enabled(Feature::TurnSummary))
            .resolve()
    }
    /// `image_gen` (and `/imagine`). Default on.
    /// `imagine_tools_disabled` is a remote force-off (env/config cannot re-enable).
    /// Otherwise: requirement > env > `[features]` > remote > default.
    pub(crate) fn resolve_image_gen(&self) -> Resolved<bool> {
        use xai_grok_tools::implementations::grok_build::IMAGE_GEN_TOOL_NAME;
        if let Some(pinned) = self.requirements.image_gen.pinned() {
            return Resolved::new(pinned, ConfigSource::Requirement);
        }
        if self
            .remote_settings
            .as_ref()
            .is_some_and(|s| s.imagine_tool_disabled(IMAGE_GEN_TOOL_NAME))
        {
            return Resolved::new(false, ConfigSource::Remote);
        }
        BoolFlag::env("GROK_IMAGE_GEN")
            .config(self.features.image_gen)
            .feature_flag(
                self.remote_settings
                    .as_ref()
                    .and_then(|s| s.image_gen_enabled),
            )
            .default(true)
            .resolve()
    }
    /// `image_edit` tool gate.
    /// Same denylist / requirement pattern as [`Self::resolve_image_gen`]; no `[features]` key (defaults on).
    pub(crate) fn resolve_image_edit(&self) -> Resolved<bool> {
        use xai_grok_tools::implementations::grok_build::IMAGE_EDIT_TOOL_NAME;
        if let Some(pinned) = self.requirements.image_edit.pinned() {
            return Resolved::new(pinned, ConfigSource::Requirement);
        }
        if self
            .remote_settings
            .as_ref()
            .is_some_and(|s| s.imagine_tool_disabled(IMAGE_EDIT_TOOL_NAME))
        {
            return Resolved::new(false, ConfigSource::Remote);
        }
        BoolFlag::env("GROK_IMAGE_EDIT").default(true).resolve()
    }
    /// `image_to_video` / `reference_to_video` (and `/imagine-video`). Default on.
    /// Registered as a pair; denylisting either tool name (or `video_gen`) disables both.
    /// Otherwise same precedence as [`Self::resolve_image_gen`].
    pub(crate) fn resolve_video_gen(&self) -> Resolved<bool> {
        use xai_grok_tools::implementations::grok_build::{
            IMAGE_TO_VIDEO_TOOL_NAME, REFERENCE_TO_VIDEO_TOOL_NAME,
        };
        if let Some(pinned) = self.requirements.video_gen.pinned() {
            return Resolved::new(pinned, ConfigSource::Requirement);
        }
        if self.remote_settings.as_ref().is_some_and(|s| {
            s.imagine_tool_disabled(IMAGE_TO_VIDEO_TOOL_NAME)
                || s.imagine_tool_disabled(REFERENCE_TO_VIDEO_TOOL_NAME)
                || s.imagine_tool_disabled("video_gen")
        }) {
            return Resolved::new(false, ConfigSource::Remote);
        }
        BoolFlag::env("GROK_VIDEO_GEN")
            .config(self.features.video_gen)
            .feature_flag(
                self.remote_settings
                    .as_ref()
                    .and_then(|s| s.video_gen_enabled),
            )
            .default(true)
            .resolve()
    }
    /// Precedence: env `GROK_IMAGE_GEN_MODEL_OVERRIDE` > `[features] image_gen_model_override` config > remote settings `image_gen_model_override`.
    /// `None` falls back to the default model (`grok-imagine-image-quality`).
    pub(crate) fn resolve_image_gen_model_override(&self) -> Option<String> {
        resolve_string_flag(
            None,
            "GROK_IMAGE_GEN_MODEL_OVERRIDE",
            self.features.image_gen_model_override.as_deref(),
            self.remote_settings
                .as_ref()
                .and_then(|s| s.image_gen_model_override.as_deref()),
        )
        .map(|r| r.value)
    }
    pub(crate) fn resolve_image_edit_model_override(&self) -> Option<String> {
        resolve_string_flag(
            None,
            "GROK_IMAGE_EDIT_MODEL_OVERRIDE",
            self.features.image_edit_model_override.as_deref(),
            self.remote_settings
                .as_ref()
                .and_then(|s| s.image_edit_model_override.as_deref()),
        )
        .map(|r| r.value)
    }
    /// Goal mode (`/goal`) master switch. Default ON.
    /// Deployments that can't reach cli-chat-proxy `/v1/settings` never receive the remote settings `goal_enabled` flag.
    /// The default must not carve those deployments out (custom `models_base_url`, external `auth_provider_command`, air-gapped proxies).
    pub(crate) fn resolve_goal(&self) -> Resolved<bool> {
        let ff = self.remote_settings.as_ref().and_then(|s| s.goal_enabled);
        if ff == Some(false) {
            return Resolved::new(false, ConfigSource::Remote);
        }
        BoolFlag::env("GROK_GOAL")
            .config(self.goal.enabled)
            .feature_flag(ff)
            .default(true)
            .resolve()
    }
    /// Background workflows (`workflow` tool, `.grok/workflows/*.rhai`, `/deep-research`, host-owned `/goal` driver).
    /// Default ON: deployments that never receive remote settings still get workflows; `Some(false)` remote / config / env remains a kill-switch.
    pub(crate) fn resolve_workflows(&self) -> Resolved<bool> {
        let ff = self
            .remote_settings
            .as_ref()
            .and_then(|s| s.workflows_enabled);
        if ff == Some(false) {
            return Resolved::new(false, ConfigSource::Remote);
        }
        BoolFlag::env("GROK_WORKFLOWS")
            .config(self.workflows.enabled)
            .feature_flag(ff)
            .default(true)
            .resolve()
    }
    /// Classifier, planner, and summary all default to goal mode itself: when `/goal` is on they are on unless config/env/remote says otherwise.
    /// `goal_enabled` is the session's already-resolved master switch (the same value the actor stores).
    /// It is passed in so a sub-role default can never disagree with whether `/goal` is on.
    pub(crate) fn resolve_goal_classifier_enabled(&self, goal_enabled: bool) -> Resolved<bool> {
        BoolFlag::env("GROK_GOAL_CLASSIFIER")
            .config(self.goal.classifier_enabled)
            .feature_flag(
                self.remote_settings
                    .as_ref()
                    .and_then(|s| s.goal_classifier_enabled),
            )
            .default(goal_enabled)
            .resolve()
    }
    pub(crate) fn resolve_goal_planner_enabled(&self, goal_enabled: bool) -> Resolved<bool> {
        BoolFlag::env("GROK_GOAL_PLANNER")
            .config(self.goal.planner_enabled)
            .feature_flag(
                self.remote_settings
                    .as_ref()
                    .and_then(|s| s.goal_planner_enabled),
            )
            .default(goal_enabled)
            .resolve()
    }
    pub(crate) fn resolve_goal_summary_enabled(&self, goal_enabled: bool) -> Resolved<bool> {
        BoolFlag::env("GROK_GOAL_SUMMARY")
            .config(self.goal.summary_enabled)
            .feature_flag(
                self.remote_settings
                    .as_ref()
                    .and_then(|s| s.goal_summary_enabled),
            )
            .default(goal_enabled)
            .resolve()
    }
    /// Goal count resolver: env(parse) > config > remote > default, then clamp.
    /// An unparseable env value falls through to the next source.
    fn resolve_goal_u32(
        env_var: &str,
        config: Option<u32>,
        remote: Option<u32>,
        default: u32,
        clamp: impl Fn(u32) -> u32,
    ) -> Resolved<u32> {
        if let Some(env_value) = env_string(env_var)
            && let Ok(parsed) = env_value.parse::<u32>()
        {
            return Resolved::new(clamp(parsed), ConfigSource::Env);
        }
        if let Some(v) = config {
            return Resolved::new(clamp(v), ConfigSource::Config);
        }
        if let Some(v) = remote {
            return Resolved::new(clamp(v), ConfigSource::Remote);
        }
        Resolved::new(default, ConfigSource::Default)
    }
    /// Per-attempt adversarial-skeptic count, clamped to `[GOAL_VERIFIER_SKEPTIC_MIN, GOAL_VERIFIER_SKEPTIC_MAX]`.
    pub(crate) fn resolve_goal_verifier_count(&self) -> Resolved<u32> {
        use crate::session::goal_classifier::{
            GOAL_VERIFIER_SKEPTIC_COUNT, GOAL_VERIFIER_SKEPTIC_MAX, GOAL_VERIFIER_SKEPTIC_MIN,
        };
        Self::resolve_goal_u32(
            "GROK_GOAL_VERIFIER_N",
            self.goal.verifier_count,
            self.remote_settings
                .as_ref()
                .and_then(|s| s.goal_verifier_count),
            GOAL_VERIFIER_SKEPTIC_COUNT,
            |v| v.clamp(GOAL_VERIFIER_SKEPTIC_MIN, GOAL_VERIFIER_SKEPTIC_MAX),
        )
    }
    /// Per-goal classifier run cap, floored at `GOAL_CLASSIFIER_MAX_RUNS_MIN` with no upper ceiling.
    pub(crate) fn resolve_goal_classifier_max_runs(&self) -> Resolved<u32> {
        use crate::session::goal_classifier::{
            GOAL_CLASSIFIER_MAX_RUNS_DEFAULT, GOAL_CLASSIFIER_MAX_RUNS_MIN,
        };
        Self::resolve_goal_u32(
            "GROK_GOAL_CLASSIFIER_MAX",
            self.goal.classifier_max_runs,
            self.remote_settings
                .as_ref()
                .and_then(|s| s.goal_classifier_max_runs),
            GOAL_CLASSIFIER_MAX_RUNS_DEFAULT,
            |v| v.max(GOAL_CLASSIFIER_MAX_RUNS_MIN),
        )
    }
    /// Stall-triggered strategist cadence N (fires every N consecutive `NotAchieved`).
    /// Default tracks the resolved classifier cap (`max(1, cap / 2)`); floored at 1 so it can never silently disable.
    pub(crate) fn resolve_goal_strategist_every(&self, classifier_max_runs: u32) -> Resolved<u32> {
        Self::resolve_goal_u32(
            "GROK_GOAL_STRATEGIST_EVERY",
            self.goal.strategist_every,
            self.remote_settings
                .as_ref()
                .and_then(|s| s.goal_strategist_every),
            (classifier_max_runs / 2).max(1),
            |v| v.max(1),
        )
    }
    /// Re-verify escalation threshold; floored at 1. No remote layer.
    pub(crate) fn resolve_goal_reverify_after(&self) -> Resolved<u32> {
        Self::resolve_goal_u32(
            "GROK_GOAL_REVERIFY_AFTER",
            self.goal.reverify_after,
            None,
            crate::session::acp_session::GOAL_REVERIFY_AFTER_DEFAULT,
            |v| v.max(1),
        )
    }
    /// When `true`, every `/goal` role inherits the current model regardless of configured pairs.
    pub(crate) fn resolve_goal_use_current_model_only(&self) -> Resolved<bool> {
        BoolFlag::env("GROK_GOAL_USE_CURRENT_MODEL_ONLY")
            .config(self.goal.use_current_model_only)
            .default(false)
            .resolve()
    }
    /// Shared single-pair resolution. Precedence: the kill-switch yields `InheritCurrent`/`Config`, then `config_pair` yields `Explicit`/`Config`.
    /// After those, `remote_pair` yields `Explicit`/`Remote`, else `InheritCurrent`/`Default`. The chosen pair is cloned only on its branch.
    fn resolve_single_role_model(
        use_current_only: bool,
        config_pair: Option<&crate::util::config::GoalRoleModel>,
        remote_pair: Option<&crate::util::config::GoalRoleModel>,
    ) -> Resolved<GoalRoleModelChoice> {
        if use_current_only {
            return Resolved::new(GoalRoleModelChoice::InheritCurrent, ConfigSource::Config);
        }
        if let Some(pair) = config_pair {
            return Resolved::new(
                GoalRoleModelChoice::Explicit(pair.clone()),
                ConfigSource::Config,
            );
        }
        match remote_pair {
            Some(pair) => Resolved::new(
                GoalRoleModelChoice::Explicit(pair.clone()),
                ConfigSource::Remote,
            ),
            None => Resolved::new(GoalRoleModelChoice::InheritCurrent, ConfigSource::Default),
        }
    }
    /// Planner role model: `[goal]` config then remote. No env layer (only the kill-switch reads env). An `Explicit` pair is applied as `runtime_overrides.model`, resolved before `resolve_subagent_sampling_config`.
    /// It therefore wins over a user `[subagents.models]` pin. `InheritCurrent` hands precedence back to that pin.
    pub(crate) fn resolve_goal_planner_model(
        &self,
        use_current_only: bool,
    ) -> Resolved<GoalRoleModelChoice> {
        Self::resolve_single_role_model(
            use_current_only,
            self.goal.planner_model.as_ref(),
            self.remote_settings
                .as_ref()
                .and_then(|s| s.goal_planner_model.as_ref()),
        )
    }
    /// Strategist role model; same precedence as [`Self::resolve_goal_planner_model`].
    pub(crate) fn resolve_goal_strategist_model(
        &self,
        use_current_only: bool,
    ) -> Resolved<GoalRoleModelChoice> {
        Self::resolve_single_role_model(
            use_current_only,
            self.goal.strategist_model.as_ref(),
            self.remote_settings
                .as_ref()
                .and_then(|s| s.goal_strategist_model.as_ref()),
        )
    }
    /// Skeptic pool; same precedence as [`Self::resolve_goal_planner_model`] but over a pool.
    /// Pool order is preserved for the round-robin expansion in `expand_skeptic_assignment`.
    pub(crate) fn resolve_goal_skeptic_models(
        &self,
        use_current_only: bool,
    ) -> Resolved<Vec<GoalRoleModelChoice>> {
        if use_current_only {
            return Resolved::new(Vec::new(), ConfigSource::Config);
        }
        let to_choices = |pool: &[crate::util::config::GoalRoleModel]| {
            pool.iter()
                .cloned()
                .map(GoalRoleModelChoice::Explicit)
                .collect::<Vec<_>>()
        };
        if !self.goal.skeptic_models.is_empty() {
            return Resolved::new(to_choices(&self.goal.skeptic_models), ConfigSource::Config);
        }
        match self
            .remote_settings
            .as_ref()
            .map(|s| s.goal_skeptic_models.as_slice())
        {
            Some(pool) if !pool.is_empty() => Resolved::new(to_choices(pool), ConfigSource::Remote),
            _ => Resolved::new(Vec::new(), ConfigSource::Default),
        }
    }
    /// Resolve the mode: env `GROK_COMPACTION_MODE` > config > remote settings > default, with unrecognized values falling through.
    /// For `Segments`, attach the separately-resolved detail level.
    pub(crate) fn resolve_compaction_mode(&self) -> xai_chat_state::CompactionMode {
        resolve_compaction_mode_from(
            env_string("GROK_COMPACTION_MODE").as_deref(),
            self.features.compaction_mode.as_deref(),
            self.remote_settings
                .as_ref()
                .and_then(|r| r.compaction_mode.as_deref()),
        )
        .with_segment_detail(self.resolve_compaction_detail())
    }
    pub(crate) fn resolve_compaction_tool_choice(
        &self,
    ) -> crate::util::config::CompactionToolChoice {
        crate::util::config::resolve_compaction_tool_choice_from(
            env_string(crate::util::config::ENV_COMPACTION_TOOL_CHOICE).as_deref(),
            self.features.compaction_tool_choice.as_deref(),
            self.remote_settings
                .as_ref()
                .and_then(|r| r.compaction_tool_choice.as_deref()),
        )
    }
    /// Precedence: env `GROK_COMPACTION_DETAIL` > config `features.compaction_detail` > remote `compaction_detail` > default (`verbose`).
    /// Drives the `segments` verbatim detail level.
    fn resolve_compaction_detail(&self) -> xai_chat_state::CompactionDetail {
        resolve_compaction_detail_from(
            env_string("GROK_COMPACTION_DETAIL").as_deref(),
            self.features.compaction_detail.as_deref(),
            self.remote_settings
                .as_ref()
                .and_then(|r| r.compaction_detail.as_deref()),
        )
    }
    /// Resolve whether to use grok's default OAuth2 (xAI auth.x.ai).
    /// Enterprise OIDC (`oidc` in config.toml) always wins; this only gates the default xAI OAuth2 fallback when no enterprise OIDC is configured.
    /// Priority: `--oauth` > GROK_OAUTH_ENABLED env > default (true, meaning OAuth).
    pub(crate) fn resolve_grok_oauth(&self, cli_oidc: Option<bool>) -> Resolved<bool> {
        BoolFlag::env("GROK_OAUTH_ENABLED")
            .cli(cli_oidc)
            .default(true)
            .resolve()
    }
}
/// Canonical resolver for `mcp.liveness_watchers`. Stacks the full 7-step `BoolFlag` precedence: `requirement > cli > env (GROK_MCP_LIVENESS_WATCHERS) > config > managed > feature_flag > default (true)`.
/// `util::config::resolve_mcp_liveness_watchers` delegates here so the precedence is single-sourced.
/// The default is `true`, turning the watcher and dispatcher on by default; the flag exists primarily as a kill switch during the rollout.
pub(crate) fn resolve_mcp_liveness_watchers(
    requirement: Option<bool>,
    cli: Option<bool>,
    config: Option<bool>,
    managed: Option<bool>,
    feature_flag: Option<bool>,
) -> Resolved<bool> {
    BoolFlag::env("GROK_MCP_LIVENESS_WATCHERS")
        .requirement(requirement)
        .cli(cli)
        .config(config)
        .managed(managed)
        .feature_flag(feature_flag)
        .default(true)
        .resolve()
}
/// Canonical resolver for `mcp.auto_restart`. Stacks the full 7-step `BoolFlag` precedence: `requirement > cli > env (GROK_MCP_AUTO_RESTART) > config > managed > feature_flag > default (true)`.
/// Mirrors [`resolve_mcp_liveness_watchers`]. `util::config::resolve_mcp_auto_restart` delegates here so the precedence is single-sourced.
/// Recovery is on by default; opt out via `GROK_MCP_AUTO_RESTART=false`, `[features] mcp_auto_restart`, or `requirements.toml`.
pub(crate) fn resolve_mcp_auto_restart(
    requirement: Option<bool>,
    cli: Option<bool>,
    config: Option<bool>,
    managed: Option<bool>,
    feature_flag: Option<bool>,
) -> Resolved<bool> {
    BoolFlag::env("GROK_MCP_AUTO_RESTART")
        .requirement(requirement)
        .cli(cli)
        .config(config)
        .managed(managed)
        .feature_flag(feature_flag)
        .default(true)
        .resolve()
}
/// Kill switch for the transient turn-resubmit arm.
/// Standard `BoolFlag` precedence; env `GROK_TURN_TRANSIENT_RETRY`; default on.
pub(crate) fn resolve_turn_transient_retry(
    requirement: Option<bool>,
    cli: Option<bool>,
    config: Option<bool>,
    managed: Option<bool>,
    feature_flag: Option<bool>,
) -> Resolved<bool> {
    BoolFlag::env("GROK_TURN_TRANSIENT_RETRY")
        .requirement(requirement)
        .cli(cli)
        .config(config)
        .managed(managed)
        .feature_flag(feature_flag)
        .default(true)
        .resolve()
}
/// Canonical resolver for `mcp.push_server_status`.
/// Stacks the same 7-step `BoolFlag` precedence as [`resolve_mcp_liveness_watchers`]: `requirement > cli > env (GROK_MCP_PUSH_SERVER_STATUS) > config > managed > feature_flag > default (true)`.
/// `util::config::resolve_mcp_push_server_status` delegates here so the precedence is single-sourced. The default is `true`: the pager's subscription to `x.ai/mcp/server_status` is wired on by default. The flag exists primarily as a kill switch.
pub fn resolve_mcp_push_server_status(
    requirement: Option<bool>,
    cli: Option<bool>,
    config: Option<bool>,
    managed: Option<bool>,
    feature_flag: Option<bool>,
) -> Resolved<bool> {
    BoolFlag::env("GROK_MCP_PUSH_SERVER_STATUS")
        .requirement(requirement)
        .cli(cli)
        .config(config)
        .managed(managed)
        .feature_flag(feature_flag)
        .default(true)
        .resolve()
}
/// Canonical resolver for `mcp.recursive_config_watch`.
/// Stacks the same 7-step `BoolFlag` precedence as [`resolve_mcp_liveness_watchers`]: `requirement > cli > env (GROK_MCP_RECURSIVE_CONFIG_WATCH) > config > managed > feature_flag > default (true)`.
/// `util::config::resolve_mcp_recursive_config_watch` delegates here so the precedence is single-sourced. The default is `true`. It turns the two narrow non-recursive cwd watches on by default. The leader then falls back to the prior behavior: no cwd watches, and user-triggered refresh is the only project-config reload path.
pub(crate) fn resolve_mcp_recursive_config_watch(
    requirement: Option<bool>,
    cli: Option<bool>,
    config: Option<bool>,
    managed: Option<bool>,
    feature_flag: Option<bool>,
) -> Resolved<bool> {
    BoolFlag::env("GROK_MCP_RECURSIVE_CONFIG_WATCH")
        .requirement(requirement)
        .cli(cli)
        .config(config)
        .managed(managed)
        .feature_flag(feature_flag)
        .default(true)
        .resolve()
}
/// Sync analogue of [`BoolFlag`] for callers that run before the tokio runtime (e.g. `init_sentry`). Loads from disk and env directly rather than from a pre-built `Config`.
/// Same convention as [`BoolFlag`]: `resolve()` returns the *enabled* value. `disable_env` is sugar for "force-off if this env is truthy" and does not invert the convention.
/// Layer precedence: `requirements.toml` (admin pin) `managed_settings.json` env (Claude admin pin, force-off) process env via `disable_env` (force-off) process env via `enable_env` (either direction) merged config (user/managed defaults) `inherit`, then `default`
pub(crate) struct SyncBoolFlag {
    extract_toml: fn(&toml::Value) -> Option<bool>,
    disable_env: Option<&'static str>,
    enable_env: Option<fn() -> Option<bool>>,
    inherit: Option<fn() -> bool>,
    default: bool,
}
impl SyncBoolFlag {
    pub(crate) const fn new(extract_toml: fn(&toml::Value) -> Option<bool>) -> Self {
        Self {
            extract_toml,
            disable_env: None,
            enable_env: None,
            inherit: None,
            default: false,
        }
    }
    /// Force-off env name (e.g. `"DISABLE_TELEMETRY"`).
    /// Truthy at this name in `managed_settings.json` or process env disables the flag.
    pub(crate) const fn disable_env(mut self, name: &'static str) -> Self {
        self.disable_env = Some(name);
        self
    }
    /// Either-direction env resolver (typically `GROK_*`).
    /// Returns `Some(enabled)` for an explicit signal, `None` to fall through.
    pub(crate) const fn enable_env(mut self, resolver: fn() -> Option<bool>) -> Self {
        self.enable_env = Some(resolver);
        self
    }
    /// Fallback when no source above fires.
    pub(crate) const fn inherit(mut self, resolver: fn() -> bool) -> Self {
        self.inherit = Some(resolver);
        self
    }
    pub(crate) const fn default(mut self, val: bool) -> Self {
        self.default = val;
        self
    }
    pub(crate) fn resolve(&self) -> bool {
        if let Some(enabled) = read_requirements_toml()
            .as_ref()
            .and_then(|r| (self.extract_toml)(r))
        {
            return enabled;
        }
        if let Some(name) = self.disable_env
            && managed_settings_env_flag(name) == Some(true)
        {
            return false;
        }
        if let Some(name) = self.disable_env
            && env_bool(name) == Some(true)
        {
            return false;
        }
        if let Some(resolver) = self.enable_env
            && let Some(enabled) = resolver()
        {
            return enabled;
        }
        if let Some(enabled) = crate::config::load_effective_config()
            .ok()
            .as_ref()
            .and_then(|r| (self.extract_toml)(r))
        {
            return enabled;
        }
        self.inherit.map_or(self.default, |f| f())
    }
}
/// Sync slice of [`Config::resolve_telemetry_mode`] for use before the tokio runtime (e.g. `init_sentry`).
/// `true` only when explicitly off.
pub(crate) fn is_telemetry_disabled_sync() -> bool {
    !Distribution::current().allows(Capability::Telemetry)
        || !SyncBoolFlag::new(telemetry_enabled_from_toml)
            .disable_env("DISABLE_TELEMETRY")
            .enable_env(grok_telemetry_env_enabled)
            .resolve()
}
/// Like [`is_telemetry_disabled_sync`] but only `true` when telemetry is *explicitly* off.
/// Absence is not disabled (`.default(true)`), so remote-only enablement still builds the OTLP exporter (the runtime gate then governs it).
pub(crate) fn is_telemetry_explicitly_disabled_sync() -> bool {
    !Distribution::current().allows(Capability::Telemetry)
        || !SyncBoolFlag::new(telemetry_enabled_from_toml)
            .disable_env("DISABLE_TELEMETRY")
            .enable_env(grok_telemetry_env_enabled)
            .default(true)
            .resolve()
}
/// Sync sibling of [`is_telemetry_disabled_sync`] scoped to Sentry.
/// Inherits from telemetry when no Sentry-specific signal is set.
pub fn is_error_reporting_disabled_sync() -> bool {
    !Distribution::current().allows(Capability::ErrorReporting)
        || !SyncBoolFlag::new(error_reporting_enabled_from_toml)
            .disable_env("DISABLE_ERROR_REPORTING")
            .enable_env(|| env_bool("GROK_ERROR_REPORTING"))
            .inherit(|| !is_telemetry_disabled_sync())
            .resolve()
}
/// `[features] telemetry` as enabled bool.
/// SessionMetrics counts as enabled.
/// `None` for absent or unparseable.
fn telemetry_enabled_from_toml(root: &toml::Value) -> Option<bool> {
    match root.get("features")?.as_table()?.get("telemetry")? {
        toml::Value::Boolean(b) => Some(*b),
        toml::Value::String(s) => TelemetryMode::parse(s).map(|m| !m.is_disabled()),
        _ => None,
    }
}
/// `[diagnostics] error_reporting` as enabled bool.
/// Bool-only; no `session_metrics` equivalent.
/// `None` falls through to inheritance.
fn error_reporting_enabled_from_toml(root: &toml::Value) -> Option<bool> {
    root.get("diagnostics")?
        .as_table()?
        .get("error_reporting")?
        .as_bool()
}
/// `GROK_TELEMETRY_ENABLED` resolved through `TelemetryMode::parse` so the extended string forms (e.g. `"session_metrics"`) are accepted.
fn grok_telemetry_env_enabled() -> Option<bool> {
    env_telemetry_mode("GROK_TELEMETRY_ENABLED").map(|m| !m.is_disabled())
}
/// Load `~/.grok/requirements.toml` standalone so the admin pin can beat
/// env vars.
/// The merged config layer can't express that: last-merge-wins loses provenance.
pub(crate) fn read_requirements_toml() -> Option<toml::Value> {
    let path = crate::util::grok_home::grok_home().join("requirements.toml");
    let content = std::fs::read_to_string(&path).ok()?;
    toml::from_str(&content).ok()
}
/// Resolve the external-OTEL master switch exactly the way the external stream's activation does. **Requirement pin > `GROK_EXTERNAL_OTEL` env > `[telemetry].otel_enabled` config layer (managed config included) > off**.
/// The internal trace pipeline keys its "ignore `OTEL_EXPORTER_OTLP_*`" behavior off this value ([`EndpointsConfig::external_otel_master_switch`]).
/// So an org enable distributed via managed config / requirements (no env var) flips **both** sides together. A desync here would leave the internally-authed firehose honoring legacy `OTEL_*` repointing.
pub(crate) fn external_otel_master_switch_resolved() -> bool {
    external_otel_master_switch_from(
        xai_grok_config::load_merged_requirements().as_ref(),
        env_bool("GROK_EXTERNAL_OTEL"),
        crate::config::load_effective_config().ok().as_ref(),
    )
}
/// Testable core of [`external_otel_master_switch_resolved`].
pub(crate) fn external_otel_master_switch_from(
    requirements: Option<&toml::Value>,
    env_switch: Option<bool>,
    effective_config: Option<&toml::Value>,
) -> bool {
    let table_enabled = |v: Option<&toml::Value>| -> Option<bool> {
        v?.get("telemetry")?.get("otel_enabled")?.as_bool()
    };
    if let Some(pinned) = table_enabled(requirements) {
        return pinned;
    }
    if let Some(env) = env_switch {
        return env;
    }
    table_enabled(effective_config).unwrap_or(false)
}
fn telemetry_otel_str(t: &toml::Value, key: &str) -> Option<String> {
    t.get(key).and_then(toml::Value::as_str).map(str::to_owned)
}
fn telemetry_otel_ms(t: &toml::Value, key: &str) -> Option<String> {
    t.get(key).and_then(|v| {
        v.as_integer()
            .map(|i| i.to_string())
            .or_else(|| v.as_str().map(str::to_owned))
    })
}
fn telemetry_otel_file_config(
    t: &toml::Value,
) -> xai_grok_telemetry::external::ExternalOtelFileConfig {
    xai_grok_telemetry::external::ExternalOtelFileConfig {
        enabled: t.get("otel_enabled").and_then(toml::Value::as_bool),
        metrics_exporter: telemetry_otel_str(t, "otel_metrics_exporter"),
        logs_exporter: telemetry_otel_str(t, "otel_logs_exporter"),
        endpoint: telemetry_otel_str(t, "otel_endpoint"),
        protocol: telemetry_otel_str(t, "otel_protocol")
            .or_else(|| telemetry_otel_str(t, "otel_transport")),
        certificate: telemetry_otel_str(t, "otel_certificate"),
        client_certificate: telemetry_otel_str(t, "otel_client_certificate"),
        client_key: telemetry_otel_str(t, "otel_client_key"),
        log_user_prompts: t
            .get("otel_log_user_prompts")
            .and_then(toml::Value::as_bool),
        log_tool_details: t
            .get("otel_log_tool_details")
            .and_then(toml::Value::as_bool),
        log_assistant_responses: t
            .get("otel_log_assistant_responses")
            .and_then(toml::Value::as_bool),
        log_tool_content: t
            .get("otel_log_tool_content")
            .and_then(toml::Value::as_bool),
        timeout: telemetry_otel_ms(t, "otel_timeout"),
        metric_export_interval: telemetry_otel_ms(t, "otel_metric_export_interval"),
        logs_endpoint: telemetry_otel_str(t, "otel_logs_endpoint"),
        metrics_endpoint: telemetry_otel_str(t, "otel_metrics_endpoint"),
        logs_protocol: telemetry_otel_str(t, "otel_logs_protocol"),
        metrics_protocol: telemetry_otel_str(t, "otel_metrics_protocol"),
        logs_certificate: telemetry_otel_str(t, "otel_logs_certificate"),
        metrics_certificate: telemetry_otel_str(t, "otel_metrics_certificate"),
        logs_client_certificate: telemetry_otel_str(t, "otel_logs_client_certificate"),
        logs_client_key: telemetry_otel_str(t, "otel_logs_client_key"),
        metrics_client_certificate: telemetry_otel_str(t, "otel_metrics_client_certificate"),
        metrics_client_key: telemetry_otel_str(t, "otel_metrics_client_key"),
        include_session_id: t
            .get("otel_metrics_include_session_id")
            .and_then(toml::Value::as_bool),
    }
}
/// Resolve the external OTEL stream configuration at process startup. Env and local config only: remote settings are not yet available when tracing init runs.
/// Layering follows `resolve_telemetry_mode`: **requirement > env > config > remote > default**. The `[telemetry]` `otel_*` keys from the effective config sit under the env vars.
/// That config already includes managed-config layers distributed by `grok setup`. Requirements pins are applied on top, and the remote layer is restrictive-only and asynchronous ([`apply_external_otel_remote_policy`]).
pub fn resolve_external_otel_config(
    client: xai_grok_telemetry::external::config::ExternalClientInfo,
) -> Option<xai_grok_telemetry::external::ExternalOtelConfig> {
    let requirements = xai_grok_config::load_merged_requirements();
    resolve_external_otel_config_with(
        crate::config::load_effective_config().ok().as_ref(),
        requirements.as_ref(),
        |name| std::env::var(name).ok(),
        client,
        EndpointsConfig::default().internal_otlp_consumed_standard_vars(),
    )
}
/// Testable core of [`resolve_external_otel_config`]: all inputs injected so tests don't race on process env / disk.
pub(crate) fn resolve_external_otel_config_with(
    effective_config: Option<&toml::Value>,
    requirements: Option<&toml::Value>,
    getenv: impl Fn(&str) -> Option<String>,
    client: xai_grok_telemetry::external::config::ExternalClientInfo,
    internal_pipeline_consumed_otel_vars: bool,
) -> Option<xai_grok_telemetry::external::ExternalOtelConfig> {
    let pins =
        crate::agent::external_otel_pin::RequirementOtelPins::from_requirements(requirements);
    let file_cfg: Option<xai_grok_telemetry::external::ExternalOtelFileConfig> = effective_config
        .and_then(|cfg| cfg.get("telemetry"))
        .cloned()
        .map(|mut telemetry| {
            if let Some(table) = telemetry.as_table_mut() {
                pins.hide_unlisted_file_siblings(table);
            }
            telemetry_otel_file_config(&telemetry)
        });
    let getenv_pinned = crate::agent::external_otel_pin::getenv_with_pins(&pins, getenv);
    let mut resolved = xai_grok_telemetry::external::ExternalOtelConfig::resolve_with(
        getenv_pinned,
        file_cfg.as_ref(),
    )?;
    resolved.client = client;
    resolved.internal_pipeline_consumed_otel_vars = internal_pipeline_consumed_otel_vars;
    Some(resolved)
}
/// Apply the restrictive-only remote-settings policy for the external OTEL stream (fleet kill switch and content-gate lock).
/// Tighten-only by construction (there is no remote enable direction), so it is safe to call on every settings refresh.
pub(crate) fn apply_external_otel_remote_policy(
    settings: Option<&crate::util::config::RemoteSettings>,
) {
    let Some(settings) = settings else { return };
    let policy = xai_grok_telemetry::external::ExternalOtelRemotePolicy {
        force_disable: settings.external_otel_disabled.unwrap_or(false),
        lock_content_gates: settings.external_otel_content_gates_locked.unwrap_or(false),
    };
    if policy.force_disable || policy.lock_content_gates {
        xai_grok_telemetry::external::apply_remote_policy(policy);
    }
}
/// Seed free-function remote caches after writing `Config.remote_settings`. Called from `init.rs` at boot and from the agent when backgrounded settings arrive later.
/// So every side effect here must be idempotent and safe to re-apply. The emission-gate flip is owned by [`crate::agent::otel_gate::OtelGate`], not here.
/// The `force_disable` write here is `Relaxed`; the synchronizing publish is `OtelGate::apply_and_open`. That publish applies the same tighten-only policy and then opens the gate with a `Release` swap. Removing that second application to deduplicate would leave only the `Relaxed` store and reopen an ARM visibility hole.
/// `origin` is the cli-chat-proxy base URL `settings` were fetched from; per-origin caches key on it.
pub fn apply_remote_settings_side_effects(
    settings: Option<&crate::util::config::RemoteSettings>,
    origin: &str,
) {
    let Some(s) = settings else { return };
    let origin_trusted = crate::util::is_prod_cli_chat_proxy_url(
        &EndpointsConfig::from_effective_config().proxy_url(),
    );
    xai_grok_config::signed_policy::apply_remote_managed_config_signature_verification(
        s.managed_config_signature_verification,
        origin_trusted,
    );
    crate::util::config::cache_remote_mcp_startup_timeout_secs(s.mcp_startup_timeout_secs);
    crate::util::config::cache_remote_max_mcp_output_bytes(s.max_mcp_output_bytes);
    crate::util::config::cache_remote_auto_mode(s.auto_mode.clone());
    crate::util::config::cache_remote_prompt_suggestions(s.prompt_suggestions.clone());
    crate::util::config::cache_remote_turn_summary_config(s.turn_summary_config.clone());
    crate::util::config::cache_remote_session_recap_config(s.session_recap_config.clone());
    crate::util::config::cache_remote_remember_tool_approvals(s.remember_tool_approvals);
    crate::util::config::cache_remote_crash_handler_enabled(s.crash_handler_enabled);
    crate::util::config::cache_remote_accept_request_encodings(origin, &s.accept_request_encodings);
    apply_external_otel_remote_policy(settings);
    crate::session::normalize_cache::NormalizeCache::global()
        .set_enabled(s.image_normalize_cache_enabled.unwrap_or(false));
}
/// Read `env.<key>` from Claude-compat `managed_settings.json`.
/// `Some(true)` indicates a force-off signal from a Mac-MDM-style admin policy.
fn managed_settings_env_flag(key: &str) -> Option<bool> {
    let path = xai_grok_config::claude_managed_settings_path()?;
    let content = std::fs::read_to_string(&path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&content).ok()?;
    xai_grok_workspace::permission::resolution::json_env_flag(json.get("env"), key)
}
/// External auth with a custom models endpoint takes every model from that endpoint.
/// `[model.*]` tables then never reach the catalog, inference routing, or credential choice.
/// `[models] allowed_models` is ignored too. A `requirements.toml` pin still applies.
fn drop_model_tables_under_external_auth(config: &mut Config) {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    if (config.config_models.is_empty() && config.models.allowed_models.is_none())
        || crate::agent::remote_config::CatalogSource::for_config(config)
            != crate::agent::remote_config::CatalogSource::ModelsEndpoint
    {
        return;
    }
    let ignored: Vec<String> = config.config_models.drain(..).map(|(key, _)| key).collect();
    let ignored_allowed_models = config.models.allowed_models.take();
    LOGGED
        .call_once(|| {
            tracing::info!(
            ?ignored,
            ?ignored_allowed_models,
            "external auth with a custom models endpoint: ignoring [model.*] entries and allowed_models"
        );
        });
}
/// P2.0 catalog inference seam: fill routing metadata the catalog row omitted
/// (LiteLLM-style `{id, object, owned_by}` rows) using the row-aware
/// `catalog_wire` resolvers — the row's explicit field first, then the
/// slug-keyed fallback. Runs after donor inheritance and before the P1
/// endpoint-default fill, so the effective priority is: config > donor >
/// explicit row field > catalog inference > endpoint defaults > built-in.
///
/// Backend fills require a default value with no explicit live observation.
/// Anthropic infers Messages; Other retains endpoint-default behavior.
/// Family inference is unchanged: `model_family` is filled
/// with "xai" for Xai rows and "codex" for OpenAi rows — "codex" is the
/// provider-family string that gates the Codex Responses wire dialect in
/// `xai-grok-sampler::provider` and matches the live gpt rows; a deliberate
/// convention, not a generic "openai" label.
fn fill_from_catalog_inference(entry: &mut ModelEntry) {
    let info = &mut entry.info;
    // Row-aware: the row's explicit `model_family` is consulted before any
    // slug inference; `None` or an unmappable string defers to the slug.
    let family = resolve_family(info.model_family, &info.model);
    if info.model_family.is_none() {
        let inferred = match family {
            CatalogFamily::Xai => Some("xai"),
            CatalogFamily::OpenAi => Some("codex"),
            // Anthropic: family is pinned per row; there is no slug
            // inference to a family string. Other: nothing to infer.
            CatalogFamily::Anthropic | CatalogFamily::Other => None,
        };
        if let Some(model_family) = inferred {
            tracing::debug!(
                model = %info.model,
                inferred = model_family,
                source = "catalog-inference",
                "hydrated model without model_family, inferring provider family"
            );
            info.model_family = Some(model_family.into());
        }
    }
    if info.api_backend == ApiBackend::default()
        && info.feed_api_backend.is_none()
        && family != CatalogFamily::Other
    {
        // Explicit feed defaults are not absent. Legacy OpenAI slugs keep
        // ChatCompletions; only an actual backend change is recorded.
        let inferred = match family {
            CatalogFamily::Anthropic => ApiBackend::Messages,
            CatalogFamily::Xai | CatalogFamily::OpenAi => resolve_api_backend(None, &info.model),
            CatalogFamily::Other => ApiBackend::default(),
        };
        if inferred != info.api_backend {
            tracing::debug!(
                model = %info.model,
                inferred = ?inferred,
                source = "catalog-inference",
                "hydrated model at built-in api_backend, inferring from catalog row/slug"
            );
            info.api_backend.clone_from(&inferred);
        }
    }
    if info.reasoning_efforts.is_empty() {
        let inferred = resolve_reasoning_efforts(None, &info.model);
        if !inferred.is_empty() {
            tracing::debug!(
                model = %info.model,
                menu = ?inferred.iter().map(|option| option.value).collect::<Vec<_>>(),
                source = "catalog-inference",
                "hydrated model without a reasoning menu, inferring from catalog row/slug"
            );
            info.reasoning_efforts = inferred;
            // Keep the legacy effort gate/default consistent with the filled
            // menu; idempotent, and the resolve_model_list derive pass
            // re-running later is a no-op.
            info.derive_reasoning_effort_fields();
        }
    }
}
/// P1 provider-default seam: fill a hydrated entry's fields that are still at their
/// built-in defaults from the `[endpoints]` provider defaults.
/// Runs after donor inheritance and before `[model.<id>]` config overrides, so the
/// effective priority is: config > donor > endpoint defaults > built-in defaults.
/// Never touches a field that moved off its built-in default, so with no endpoint
/// defaults configured every entry comes out byte-identical to stock.
fn fill_from_endpoint_defaults(entry: &mut ModelEntry, endpoints: &EndpointsConfig) {
    let info = &mut entry.info;
    if info.api_backend == ApiBackend::default()
        && info.feed_api_backend.is_none()
        && let Some(backend) = &endpoints.default_api_backend
    {
        if is_anthropic_model(&info.model) && backend != &ApiBackend::Messages {
            // ANTHROPIC-WIRE-1 (cut 2): a claude row must never leave this
            // seam on the chat/responses wire — the endpoint default is
            // refused (logged) and Messages is inferred instead.
            tracing::warn!(
                model = %info.model,
                endpoint_default = ?backend,
                inferred = "messages",
                source = "endpoint-defaults",
                "Anthropic model at built-in api_backend must not inherit a non-messages endpoint default; inferring messages"
            );
            info.api_backend = ApiBackend::Messages;
        } else {
            tracing::debug!(
                model = %info.model,
                inherited = ?backend,
                source = "endpoint-defaults",
                "hydrated model at built-in api_backend, filling from endpoint defaults"
            );
            info.api_backend.clone_from(backend);
        }
    }
    if info.context_window.get() == DEFAULT_CONTEXT_WINDOW
        && let Some(context_window) = endpoints.default_context_window.and_then(NonZeroU64::new)
    {
        tracing::debug!(
            model = %info.model,
            from = DEFAULT_CONTEXT_WINDOW,
            inherited = context_window.get(),
            source = "endpoint-defaults",
            "hydrated model at built-in context_window, filling from endpoint defaults"
        );
        info.context_window = context_window;
    }
    if info.agent_type == DEFAULT_AGENT_TYPE
        && let Some(agent_type) = &endpoints.default_agent_type
    {
        tracing::debug!(
            model = %info.model,
            inherited = %agent_type,
            source = "endpoint-defaults",
            "hydrated model at built-in agent_type, filling from endpoint defaults"
        );
        info.agent_type.clone_from(agent_type);
    }
    if info.model_family.is_none()
        && let Some(model_family) = &endpoints.default_model_family
        // COMP-1 defense-in-depth (W-1 Task 0.3-B): the "codex" value is a
        // privileged dialect family — it selects the Codex Responses wire
        // dialect, which unlocks the compaction_trigger append, the verbatim
        // raw-carrier splice, and the <multi_agent_mode> developer-item
        // injection in xai-grok-sampler. An endpoint-wide default must never
        // grant it to an uncatalogued model: that blanket fill is the
        // over-hydration that sent on-prem vLLM families down the Codex path
        // (COMP-1). Codex must be declared per row (or arrive via catalog
        // inference, which maps gpt-* slugs to "codex" before this fill
        // runs); any other default value still fills as before.
        && *model_family != xai_grok_sampling_types::ModelFamily::Codex
    {
        tracing::debug!(
            model = %info.model,
            inherited = %model_family,
            source = "endpoint-defaults",
            "hydrated model without model_family, filling from endpoint defaults"
        );
        info.model_family = Some(*model_family);
    }
    if info.extra_headers.is_empty() && !endpoints.default_extra_headers.is_empty() {
        tracing::debug!(
            model = %info.model,
            header_keys = ?endpoints.default_extra_headers.keys().collect::<Vec<_>>(),
            source = "endpoint-defaults",
            "hydrated model without extra_headers, filling from endpoint defaults"
        );
        info.extra_headers
            .clone_from(&endpoints.default_extra_headers);
    }
    if entry.env_key.is_none()
        && let Some(env_key) = &endpoints.default_env_key
    {
        tracing::debug!(
            model = %info.model,
            inherited = %env_key,
            source = "endpoint-defaults",
            "hydrated model without env_key, filling from endpoint defaults"
        );
        entry.env_key = Some(env_key.clone());
    }

    // ANTHROPIC-WIRE-1 (cut 2, defense in depth): any Anthropic row still on
    // a non-messages backend after all fills (e.g. donor-inherited) is a
    // fidelity break — warn, don't rewrite (downstream overrides are the
    // operator's explicit choice).
    if is_anthropic_model(&info.model) && info.api_backend != ApiBackend::Messages {
        tracing::warn!(
            model = %info.model,
            api_backend = ?info.api_backend,
            "defense in depth: Anthropic model resolved to a non-messages api_backend"
        );
    }
}
/// np-fix-strict-infer (ruling 15 addendum 4): strictness for a live row that
/// omits `strict_responses_input` and has no bundled donor. Keyed on the
/// model family (the projector's boundary key), never on `base_url`, so a
/// hermetic test that swaps only `base_url` sees production strictness.
/// OpenAI-family slugs on the Responses wire are strict (REPLAY-1); grok,
/// gemini and other Responses backends stay lenient. `-oss` open-weight
/// slugs classify as OpenAI but are usually served by non-OpenAI Responses
/// backends, so they stay lenient. An explicit row value always wins.
fn infer_strict_responses_input(info: &ModelInfo) -> bool {
    info.api_backend == ApiBackend::Responses
        && xai_grok_sampling_types::catalog_family(&info.model) == CatalogFamily::OpenAi
        && !info.model.to_ascii_lowercase().contains("-oss")
}
/// Historical model keys from the pre-bake seed (fc7d64a), retained for
/// compatibility controls. Every same-key bundled row can now donate.
pub(crate) const PRE_BAKE_SEED_KEYS: [&str; 3] = ["grok-4.6", "grok-4.5", "gpt-5.6-sol"];

/// Assemble the final model map. Priority (highest wins):
/// config.toml `[model.*]` > prefetched (remote) > hardcoded defaults.
pub(crate) fn resolve_model_list(
    cfg: &Config,
    prefetched: Option<IndexMap<String, ModelEntry>>,
) -> IndexMap<String, ModelEntry> {
    let mut resolved: IndexMap<String, ModelEntry> = IndexMap::new();
    let mut bundled_extra: IndexMap<String, IndexMap<String, String>> = IndexMap::new();
    if cfg.endpoints.has_custom_endpoint() {
        tracing::info!(
            models_base_url = ?cfg.endpoints.models_base_url,
            models_list_url = ?cfg.endpoints.models_list_url,
            "custom models endpoint active, skipping built-in defaults",
        );
    } else {
        let defaults = default_model_entries(&cfg.endpoints);
        tracing::debug!(count = defaults.len(), "loaded default models");
        for (key, entry) in defaults.iter() {
            if !entry.info.extra_headers.is_empty() {
                bundled_extra.insert(key.clone(), entry.info.extra_headers.clone());
            }
        }
        resolved.extend(defaults);
        // merge: bundled rows still run the row-aware fills before they donate.
        for entry in resolved.values_mut() {
            fill_from_catalog_inference(entry);
            fill_from_endpoint_defaults(entry, &cfg.endpoints);
        }
    }
    // np-fix-strict-infer: live rows that omit `strict_responses_input` and
    // have no bundled donor; inferred after the backend fills below.
    let mut strict_infer_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(mut prefetched) = prefetched {
        tracing::debug!(count = prefetched.len(), "loaded prefetched models");
        let default_cw = DEFAULT_CONTEXT_WINDOW;
        for (key, entry) in prefetched.iter_mut() {
            let donor = resolved.get(key);
            if entry.info.feed_strict_responses_input.is_none()
                && !entry.info.strict_responses_input
            {
                // The bundled row's flag rides along with its other donations.
                match donor {
                    Some(donor) => {
                        entry.info.strict_responses_input = donor.info.strict_responses_input;
                    }
                    None => {
                        strict_infer_keys.insert(key.clone());
                    }
                }
            }
            if let Some(donor) = donor {
                if !has_explicit_context_window(&entry.info, default_cw)
                    && has_explicit_context_window(&donor.info, default_cw)
                {
                    tracing::debug!(
                        model_key = %key,
                        model = %entry.info.model,
                        client_default = default_cw,
                        inherited = donor.info.context_window.get(),
                        donor_model = %donor.info.model,
                        "prefetched model missing context_window, inheriting from hardcoded default"
                    );
                    entry.info.context_window = donor.info.context_window;
                    entry.info.context_windows = donor.info.context_windows.clone();
                }
                if entry.info.agent_type == DEFAULT_AGENT_TYPE {
                    entry.info.agent_type.clone_from(&donor.info.agent_type);
                }
                if let Some(wire) = &mut entry.info.wire_capabilities {
                    wire.max_output_tokens = donor
                        .info
                        .wire_capabilities
                        .as_ref()
                        .and_then(|w| w.max_output_tokens);
                } else if entry
                    .info
                    .feed_api_backend
                    .as_ref()
                    .is_none_or(|backend| backend == &donor.info.api_backend)
                {
                    entry
                        .info
                        .wire_capabilities
                        .clone_from(&donor.info.wire_capabilities);
                }
                if entry.info.tool_search_variants.is_none() {
                    entry
                        .info
                        .tool_search_variants
                        .clone_from(&donor.info.tool_search_variants);
                }
                if entry.info.api_backend == ApiBackend::default()
                    && entry.info.feed_api_backend.is_none()
                {
                    // The feed omitted the backend, so the derived mode was
                    // computed against the ChatCompletions default. Re-derive
                    // once the donor's family is known. An explicit mode does
                    // not match that default derivation and is kept.
                    let derived_for_default = ToolSearchMode::from_legacy_flag(
                        entry.info.supports_search_tool,
                        ApiBackend::default(),
                    );
                    let derived = entry.info.tool_search == derived_for_default;
                    entry.info.api_backend.clone_from(&donor.info.api_backend);
                    if derived {
                        entry.info.tool_search = ToolSearchMode::from_legacy_flag(
                            entry.info.supports_search_tool,
                            entry.info.api_backend.clone(),
                        );
                    } else {
                        entry.info.supports_search_tool = entry
                            .info
                            .tool_search
                            .legacy_admission_bit(entry.info.api_backend.clone());
                    }
                }
            }
            if let Some(bundled) = bundled_extra.get(key) {
                for (header_key, header_value) in bundled {
                    if !entry
                        .info
                        .extra_headers
                        .iter()
                        .any(|(k, _)| k.eq_ignore_ascii_case(header_key))
                    {
                        entry
                            .info
                            .extra_headers
                            .insert(header_key.clone(), header_value.clone());
                    }
                }
            }
            if resolved.contains_key(key) {
                tracing::debug!(model_key = %key, "prefetched model overriding default");
            }
        }
        resolved = prefetched;
    }
    for entry in resolved.values_mut() {
        fill_from_catalog_inference(entry);
        fill_from_endpoint_defaults(entry, &cfg.endpoints);
    }
    for key in &strict_infer_keys {
        if let Some(entry) = resolved.get_mut(key)
            && infer_strict_responses_input(&entry.info)
        {
            tracing::debug!(
                model_key = %key,
                model = %entry.info.model,
                source = "catalog-inference",
                "live row omitted strict_responses_input, inferring strict from model family"
            );
            entry.info.strict_responses_input = true;
        }
    }
    let mut explicit_api_backend_keys = std::collections::HashSet::new();
    let mut explicit_supports_effort_false_keys = std::collections::HashSet::new();
    let mut explicit_menu_keys = std::collections::HashSet::new();
    for (key, model_override) in &cfg.config_models {
        let had_base = resolved.contains_key(key);
        let base = resolved.shift_remove(key);
        if !had_base {
            tracing::debug!(model_key = %key, "config model adding new entry (not in defaults/prefetched)");
            if model_override.context_window.is_none() && model_override.context_windows.is_none() {
                tracing::debug!(
                    model_key = %key,
                    default = 200_000,
                    "new model missing context_window, defaulting to 200000 — set context_window in [model.{}] to override",
                    key,
                );
            }
        }
        let with_provider = model_override.model_provider.as_deref().map(|pid| {
            match cfg.model_providers.get(pid) {
                Some(provider) => model_override.with_provider_defaults(provider, pid),
                None => model_override.with_missing_provider(),
            }
        });
        let effective = with_provider.as_ref().unwrap_or(model_override);
        if effective.api_backend.is_some() {
            explicit_api_backend_keys.insert(key.as_str());
        }
        if effective.supports_reasoning_effort == Some(false)
            && effective.reasoning_efforts.is_empty()
        {
            explicit_supports_effort_false_keys.insert(key.as_str());
        }
        if !effective.reasoning_efforts.is_empty() {
            explicit_menu_keys.insert(key.as_str());
        }
        let mut entry = effective.apply(key, base, &cfg.endpoints);
        let session_bearer_unsafe = !crate::util::is_xai_api_bearer_url(&entry.info.base_url)
            || entry
                .api_base_url
                .as_deref()
                .is_some_and(|url| !crate::util::is_xai_api_bearer_url(url));
        if let Some(pid) = model_override.model_provider.as_deref()
            && entry.auth_provider.is_none()
            && session_bearer_unsafe
        {
            entry.auth_provider = Some(xai_grok_login::AuthProviderRef::fail_closed(format!(
                "model_provider:{pid} (fail-closed)"
            )));
        }
        tracing::debug!(
            model_key = %key,
            base_url = %entry.info.base_url,
            has_api_key = entry.api_key.is_some(),
            env_key = ?entry.env_key,
            auth_provider = entry.auth_provider.as_ref().map(|p| p.name.as_str()),
            model_provider = model_override.model_provider.as_deref(),
            had_base,
            "config model override applied"
        );
        resolved.insert(key.clone(), entry);
    }
    for (key, entry) in resolved.iter_mut() {
        let has_key = entry.auth_provider.is_some() && entry.own_credential().is_some();
        if let Some(ref mut provider) = entry.auth_provider {
            if provider.is_fail_closed() {
                continue;
            }
            if has_key {
                provider.attach_trusted_config(None);
                continue;
            }
            let config = cfg.model_commands.get(key).filter(|binding| {
                binding.name() == provider.name
                    && binding.matches_route(
                        &entry.info.model,
                        &entry.info.base_url,
                        entry.api_base_url.as_deref(),
                    )
            });
            if config.is_none() {
                tracing::warn!(
                    model_key = %key,
                    provider = %provider.name,
                    "auth provider requires a matching user-global model and destination"
                );
            }
            provider.attach_trusted_config(config);
        }
    }
    {
        let default_cw = DEFAULT_CONTEXT_WINDOW;
        let donors: std::collections::HashMap<
            String,
            (std::num::NonZeroU64, Vec<std::num::NonZeroU64>, ApiBackend),
        > = resolved
            .values()
            .filter(|e| has_explicit_context_window(&e.info, default_cw))
            .map(|e| {
                (
                    e.info.model.clone(),
                    (
                        e.info.context_window,
                        e.info.context_windows.clone(),
                        e.info.api_backend.clone(),
                    ),
                )
            })
            .collect();
        let mut menu_donors: std::collections::HashMap<String, (Vec<ReasoningEffortOption>, bool)> =
            std::collections::HashMap::new();
        for (key, e) in &resolved {
            if e.info.reasoning_efforts.is_empty() {
                continue;
            }
            let same_key = *key == e.info.model;
            if same_key
                || (!explicit_menu_keys.contains(key.as_str())
                    && !menu_donors.contains_key(&e.info.model))
            {
                menu_donors.insert(
                    e.info.model.clone(),
                    (
                        e.info.reasoning_efforts.clone(),
                        e.info.reasoning_effort_server_default,
                    ),
                );
            }
        }
        for (key, entry) in resolved.iter_mut() {
            if let Some((donor_cw, donor_choices, donor_backend)) = donors.get(&entry.info.model) {
                if !has_explicit_context_window(&entry.info, default_cw) {
                    tracing::debug!(
                        model = %entry.info.model,
                        from = default_cw,
                        to = donor_cw.get(),
                        "slug-match: inheriting context_window from sibling catalog entry"
                    );
                    entry.info.context_window = *donor_cw;
                    entry.info.context_windows.clone_from(donor_choices);
                }
                if !explicit_api_backend_keys.contains(key.as_str())
                    && entry.info.api_backend == ApiBackend::default()
                    && entry.info.feed_api_backend.is_none()
                    && *donor_backend != ApiBackend::default()
                {
                    entry.info.api_backend.clone_from(donor_backend);
                }
            }
            if entry.info.reasoning_efforts.is_empty()
                && let Some((menu, server_default)) = menu_donors.get(&entry.info.model)
            {
                tracing::debug!(
                    model_key = %key,
                    model = %entry.info.model,
                    "slug-match: inheriting reasoning_efforts from sibling catalog entry"
                );
                entry.info.reasoning_efforts.clone_from(menu);
                entry.info.reasoning_effort_server_default = *server_default;
            }
        }
    }
    if let Some(ref global_agent_type) = cfg.models.agent_type {
        tracing::warn!(
            global_agent_type = %global_agent_type,
            "[models] agent_type is deprecated. Set agent_type on each [model.X] entry instead."
        );
        for entry in resolved.values_mut() {
            if entry.info.agent_type == DEFAULT_AGENT_TYPE {
                entry.info.agent_type = global_agent_type.clone();
            }
        }
    }
    apply_global_extra_headers(&mut resolved, &cfg.models);
    apply_global_scalar_defaults(&mut resolved, &cfg.models);
    for key in &explicit_supports_effort_false_keys {
        if let Some(entry) = resolved.get_mut(*key) {
            entry.info.supports_reasoning_effort = false;
            entry.info.reasoning_efforts.clear();
            entry.info.reasoning_effort = None;
            entry.info.reasoning_effort_server_default = false;
        }
    }
    for entry in resolved.values_mut() {
        entry.info.derive_reasoning_effort_fields();
    }
    resolved
}
/// A nonempty menu counts as explicit even when the scalar equals the parser fallback `default_cw`.
fn has_explicit_context_window(info: &ModelInfo, default_cw: u64) -> bool {
    info.context_window.get() != default_cw || !info.context_windows.is_empty()
}
/// Layer 6 of [`resolve_model_list`]: fold the global `[models].extra_headers` into every model as a base. The presence check is case-insensitive because the sampler lowers these into an `http::HeaderMap`.
/// A global `X-Foo` must not shadow a per-model `x-foo`. A per-model `[model.<id>].extra_headers` (applied earlier) therefore wins per key.
fn apply_global_extra_headers(resolved: &mut IndexMap<String, ModelEntry>, models: &ModelsConfig) {
    if models.extra_headers.is_empty() {
        return;
    }
    tracing::debug!(
        header_keys = ?models.extra_headers.keys().collect::<Vec<_>>(),
        model_count = resolved.len(),
        "applying global [models].extra_headers default to all models"
    );
    for entry in resolved.values_mut() {
        for (k, v) in &models.extra_headers {
            let present = entry
                .info
                .extra_headers
                .keys()
                .any(|ek| ek.eq_ignore_ascii_case(k));
            if !present {
                entry.info.extra_headers.insert(k.clone(), v.clone());
            }
        }
    }
}
/// Layer 7 of [`resolve_model_list`]: fill scalar `[models]` defaults into any model that left the field unset.
/// Per-model (Layer 3) and remote-prefetched (Layer 2) values already populated theirs, so they win via `get_or_insert`.
/// The global default is a fallback, not a clamp.
fn apply_global_scalar_defaults(
    resolved: &mut IndexMap<String, ModelEntry>,
    models: &ModelsConfig,
) {
    for entry in resolved.values_mut() {
        let info = &mut entry.info;
        if let Some(v) = models.temperature {
            info.temperature.get_or_insert(v);
        }
        if let Some(v) = models.top_p {
            info.top_p.get_or_insert(v);
        }
        if let Some(v) = models.max_completion_tokens {
            info.max_completion_tokens.get_or_insert(v);
        }
        if let Some(v) = models.max_retries {
            info.max_retries.get_or_insert(v);
        }
        if let Some(v) = models.rate_limit_retry_threshold {
            info.rate_limit_retry_threshold.get_or_insert(v);
        }
        if let Some(v) = models.inference_idle_timeout_secs {
            info.inference_idle_timeout_secs.get_or_insert(v);
        }
        if let Some(v) = models.subagent_rate_limit_max_attempts {
            info.subagent_rate_limit_max_attempts.get_or_insert(v);
        }
        if let Some(v) = models.stream_tool_calls {
            info.stream_tool_calls.get_or_insert(v);
        }
        if let Some(v) = models.cache_ttl.clone() {
            info.cache_ttl.get_or_insert(v);
        }
        if let Some(v) = models.thinking_replay.clone() {
            info.thinking_replay.get_or_insert(v);
        }
        if let Some(v) = models.top_k {
            info.top_k.get_or_insert(v);
        }
        if let Some(v) = models.stop_sequences.clone() {
            info.stop_sequences.get_or_insert(v);
        }
        if let Some(v) = models.disable_parallel_tool_use {
            info.disable_parallel_tool_use.get_or_insert(v);
        }
        if let Some(v) = models.tools_cache_breakpoint.clone() {
            info.tools_cache_breakpoint.get_or_insert(v);
        }
        // MGW F1 (apex-ayl.115): the F2/F5 chain verbatim (the row layer
        // carries the RAW comma-string / decl list; resolution happens in
        // sampling_config_for_model).
        if let Some(v) = models.server_tools.clone() {
            info.server_tools.get_or_insert(v);
        }
        if let Some(v) = models.mcp_servers.clone() {
            info.mcp_servers.get_or_insert(v);
        }
        if let Some(v) = models.mcp_toolset_server.clone() {
            info.mcp_toolset_server.get_or_insert(v);
        }
    }
}
/// Built-in default models. Prefer `resolve_model_list()`.
pub(crate) fn default_model_entries(endpoints: &EndpointsConfig) -> IndexMap<String, ModelEntry> {
    default_models(endpoints)
        .into_iter()
        .map(|(key, entry)| (key, ModelEntry::from_config_entry(&entry)))
        .collect()
}
/// Resolve a model against the available model map.
/// Checks the map key (id) first, then falls back to a slug scan.
pub(crate) fn find_model_by_id<'a>(
    models: &'a IndexMap<String, ModelEntry>,
    model_id: &str,
) -> Option<&'a ModelEntry> {
    models
        .get(model_id)
        .or_else(|| models.values().find(|m| m.info.has_model_id(model_id)))
}
/// 47b: the tier that last set a model field during binding replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldSource {
    BuiltIn,
    ProxyRow,
    Donor,
    /// AUTHORITY-47B-1 (apex-72c): an explicit field of the BUNDLED
    /// (baked) row for a key WITHOUT a prefetched (live) row — the
    /// bundled row is the effective resolver's own Layer-1 base, so the
    /// field rides from it (offline bindings only; the prefetched path
    /// keeps Donor).
    BundledRow,
    CatalogInference,
    EndpointDefaults,
    Config,
    SiblingInheritance,
}

/// 47b: a model field value plus the authority that last set it.
#[derive(Debug, Clone)]
pub(crate) struct FieldAuthority<T> {
    pub value: T,
    pub source: FieldSource,
}

/// 47b: one inference branch the resolver may have fired, enumerated on the
/// authority view so tests can pin reachability (m-2).
#[derive(Debug, Clone)]
pub(crate) struct InferenceBranch {
    pub name: &'static str,
    pub reachable_for_messages: bool,
    pub fired: bool,
}

/// 47b: the per-field authority snapshot of a bound messages-wire model.
#[derive(Debug, Clone)]
pub(crate) struct ModelAuthorityView {
    pub model: String,
    pub context_window: FieldAuthority<NonZeroU64>,
    pub api_backend: FieldAuthority<ApiBackend>,
    pub model_family: FieldAuthority<Option<xai_grok_sampling_types::ModelFamily>>,
    pub max_completion_tokens: FieldAuthority<Option<u32>>,
    pub reasoning_efforts: FieldAuthority<Vec<ReasoningEffortOption>>,
    pub cache_ttl: FieldAuthority<Option<String>>,
    pub thinking_replay: FieldAuthority<Option<String>>,
    pub top_k: FieldAuthority<Option<u32>>,
    pub stop_sequences: FieldAuthority<Option<String>>,
    pub disable_parallel_tool_use: FieldAuthority<Option<bool>>,
    pub tools_cache_breakpoint: FieldAuthority<Option<String>>,
    /// MGW F1 (apex-ayl.115): the raw shell-row forms (the resolver keeps
    /// the comma-string / decl list — resolution to canonical slugs
    /// happens in `sampling_config_for_model`).
    pub server_tools: FieldAuthority<Option<String>>,
    pub mcp_servers: FieldAuthority<Option<Vec<McpServerDecl>>>,
    pub mcp_toolset_server: FieldAuthority<Option<String>>,
    pub inference_branches: Vec<InferenceBranch>,
}

/// REQVALID-1 47b (Option C): the per-field authority replay behind the
/// strict binding gate. The VALUES are read straight off the real
/// `resolve_model_list` output (the STOP-4 guard pins compare them 1:1);
/// the SOURCES replay the 6-tier chain
/// `config > donor > explicit row field > catalog inference > endpoint
/// defaults > built-in` in seam order, where every seam writes only
/// fields still at their built-in default, so "the tier that last set it"
/// is well-defined:
/// - a prefetched key replays the per-key donor seam (bundled default at
///   the same key), the P2.0 catalog-inference seam, and the P1
///   endpoint-default seam on the raw row, in that order;
/// - a key without a prefetched row starts from its BUNDLED row (the
///   baked Layer-1 base, AUTHORITY-47B-1): an explicit bundled field
///   that differs from the built-in default carries BundledRow
///   authority; for non-pre-bake keys the row-aware seams then run on
///   the bundled row exactly as in the resolver (fills label
///   CatalogInference / EndpointDefaults); pre-bake seed keys keep exact
///   pre-bake behavior (no seams, no donation offline); a key with no
///   bundled row (custom endpoint / config-only) starts from the
///   `ModelEntry::fallback` base, which the built-in tier owns;
/// - the `[model.<key>]` config tier runs last (highest).
/// The post-resolve sibling-slug pass and the `[models]` global scalar
/// defaults are NOT part of the 6-tier chain: Option C retires the sibling
/// pass as a messages-wire binding authority (it stays in the effective
/// resolver, STOP-4). The global scalar fills are config-file authority,
/// so they label as Config.
fn model_authority_view(
    cfg: &Config,
    key: &str,
    prefetched: &Option<IndexMap<String, ModelEntry>>,
    resolved: &ModelEntry,
) -> ModelAuthorityView {
    let endpoints = &cfg.endpoints;
    let override_cfg = cfg.config_models.get(key);
    let provider_backend_override = override_cfg.and_then(|ov| {
        ov.model_provider
            .as_deref()
            .map(|pid| match cfg.model_providers.get(pid) {
                Some(provider) => ov.with_provider_defaults(provider, pid),
                None => ov.with_missing_provider(),
            })
    });
    let backend_override_cfg = provider_backend_override.as_ref().or(override_cfg);
    let row = prefetched.as_ref().and_then(|rows| rows.get(key));
    let bundled = if endpoints.has_custom_endpoint() {
        None
    } else {
        Some(default_model_entries(endpoints))
    };
    let donor = bundled.as_ref().and_then(|entries| entries.get(key));
    // AUTHORITY-47B-1 (apex-72c): the BUNDLED row for this key — any key
    // (pre-bake seed or generated addition), mirroring the resolver's
    // Layer-1 base (`resolved.extend(seed)`). For non-prefetched keys
    // the replay starts from this row, and the row-aware seams run on it
    // for EVERY key (ZC-PREBAKE-SEAM-1 / apex-b0f: the pre-bake seam
    // exemption is retired — mirrors the resolver's bundled path).
    let bundled_entry = bundled.as_ref().and_then(|entries| entries.get(key));
    let is_prefetched = row.is_some();
    let info = &resolved.info;

    // ---- api_backend: donor seam -> catalog inference -> endpoint
    // defaults -> config tier (each step only when still at the built-in
    // default, mirroring the seam order in `resolve_model_list`).
    // AUTHORITY-47B-1: the non-prefetched starting value is the bundled
    // row's field (BundledRow when it moved off the built-in default).
    // The prefetched path keeps the pre-bake donor start (built-in default
    // when no donor applies): the row block below assigns this field only
    // inside its branches, so a broader start would leak past the seam
    // guards.
    let mut api_backend = if is_prefetched {
        donor
            .map(|d| d.info.api_backend.clone())
            .unwrap_or_default()
    } else {
        bundled_entry
            .map(|b| b.info.api_backend.clone())
            .unwrap_or_default()
    };
    let mut api_backend_source = if !is_prefetched
        && bundled_entry.is_some_and(|b| b.info.api_backend != ApiBackend::default())
    {
        FieldSource::BundledRow
    } else {
        FieldSource::BuiltIn
    };
    let mut endpoint_inference_fired = false;
    if let Some(row) = row {
        if row.info.api_backend != ApiBackend::default() || row.info.feed_api_backend.is_some() {
            api_backend = row.info.api_backend.clone();
            api_backend_source = FieldSource::ProxyRow;
        } else {
            if let Some(donor) = donor {
                api_backend = donor.info.api_backend.clone();
                api_backend_source = FieldSource::Donor;
            }
            let family = resolve_family(row.info.model_family, &row.info.model);
            if api_backend == ApiBackend::default()
                && row.info.feed_api_backend.is_none()
                && family != CatalogFamily::Other
            {
                let inferred = match family {
                    CatalogFamily::Anthropic => ApiBackend::Messages,
                    CatalogFamily::Xai | CatalogFamily::OpenAi => {
                        resolve_api_backend(None, &row.info.model)
                    }
                    CatalogFamily::Other => ApiBackend::default(),
                };
                if inferred != api_backend {
                    api_backend = inferred;
                    api_backend_source = FieldSource::CatalogInference;
                }
            }
            if api_backend == ApiBackend::default()
                && row.info.feed_api_backend.is_none()
                && let Some(backend) = &endpoints.default_api_backend
            {
                if is_anthropic_model(&row.info.model) && backend != &ApiBackend::Messages {
                    api_backend = ApiBackend::Messages;
                    api_backend_source = FieldSource::EndpointDefaults;
                    endpoint_inference_fired = true;
                } else {
                    api_backend = backend.clone();
                    api_backend_source = FieldSource::EndpointDefaults;
                }
            }
        }
    }
    // AUTHORITY-47B-1: non-prefetched — the resolver runs the row-aware
    // seams on the bundled row for EVERY key (apex-b0f); mirror them
    // 1:1 so the replay labels seam fills identically.
    if !is_prefetched && let Some(b) = bundled_entry {
        let family = resolve_family(b.info.model_family, &b.info.model);
        if api_backend == ApiBackend::default()
            && b.info.feed_api_backend.is_none()
            && family != CatalogFamily::Other
        {
            let inferred = match family {
                CatalogFamily::Anthropic => ApiBackend::Messages,
                CatalogFamily::Xai | CatalogFamily::OpenAi => {
                    resolve_api_backend(None, &b.info.model)
                }
                CatalogFamily::Other => ApiBackend::default(),
            };
            if inferred != api_backend {
                api_backend = inferred;
                api_backend_source = FieldSource::CatalogInference;
            }
        }
        if api_backend == ApiBackend::default()
            && b.info.feed_api_backend.is_none()
            && let Some(backend) = &endpoints.default_api_backend
        {
            if is_anthropic_model(&b.info.model) && backend != &ApiBackend::Messages {
                api_backend = ApiBackend::Messages;
                api_backend_source = FieldSource::EndpointDefaults;
                endpoint_inference_fired = true;
            } else {
                api_backend = backend.clone();
                api_backend_source = FieldSource::EndpointDefaults;
            }
        }
    }
    if let Some(backend) = backend_override_cfg.and_then(|ov| ov.api_backend.as_ref()) {
        api_backend = backend.clone();
        api_backend_source = FieldSource::Config;
    }
    debug_assert_eq!(
        api_backend, info.api_backend,
        "api_backend replay diverged from the resolver for {key:?}"
    );

    // ---- context_window: donor cw seam (256k placeholder only) -> P1
    // endpoint cw fill (256k placeholder only) -> config tier. The 200k
    // `ModelInfo::fallback` placeholder is an explicit row value for seam
    // purposes (only the 256k hydration placeholder is seam-eligible).
    let fallback_cw = endpoints
        .default_context_window
        .and_then(NonZeroU64::new)
        .unwrap_or_else(|| NonZeroU64::new(200_000).expect("200000 is non-zero"));
    let mut context_window = bundled_entry
        .map(|b| b.info.context_window)
        .unwrap_or(fallback_cw);
    let mut context_window_source =
        if !is_prefetched && bundled_entry.is_some_and(|b| b.info.context_window != fallback_cw) {
            FieldSource::BundledRow
        } else {
            FieldSource::BuiltIn
        };
    if let Some(row) = row {
        context_window = row.info.context_window;
        if row.info.context_window.get() == DEFAULT_CONTEXT_WINDOW {
            if let Some(donor) = donor
                && donor.info.context_window.get() != DEFAULT_CONTEXT_WINDOW
            {
                context_window = donor.info.context_window;
                context_window_source = FieldSource::Donor;
            }
            if context_window.get() == DEFAULT_CONTEXT_WINDOW
                && let Some(cw) = endpoints.default_context_window.and_then(NonZeroU64::new)
            {
                context_window = cw;
                context_window_source = FieldSource::EndpointDefaults;
            }
        } else {
            context_window_source = FieldSource::ProxyRow;
        }
    }
    // AUTHORITY-47B-1: the resolver's P1 endpoint cw fill also runs on
    // the non-prefetched bundled rows for EVERY key (apex-b0f; 256k
    // placeholder only, value-based — mirror 1:1).
    if !is_prefetched {
        if context_window.get() == DEFAULT_CONTEXT_WINDOW
            && let Some(cw) = endpoints.default_context_window.and_then(NonZeroU64::new)
        {
            context_window = cw;
            context_window_source = FieldSource::EndpointDefaults;
        }
    }
    if let Some(cw) = override_cfg.and_then(|ov| ov.context_window.and_then(NonZeroU64::new)) {
        context_window = cw;
        context_window_source = FieldSource::Config;
    }
    // The sibling pass can supply a missing window independently of an
    // explicit feed backend. Record that provenance without changing the wire.
    if context_window.get() == DEFAULT_CONTEXT_WINDOW
        && context_window != info.context_window
        && cfg.config_models.values().any(|sibling| {
            sibling.model.as_ref() == Some(&info.model)
                && sibling.context_window == Some(info.context_window.get())
        })
    {
        context_window = info.context_window;
        context_window_source = FieldSource::SiblingInheritance;
    }
    debug_assert_eq!(
        context_window, info.context_window,
        "context_window replay diverged from the resolver for {key:?}"
    );

    // ---- model_family: explicit row field -> catalog inference (Xai ->
    // "xai", OpenAi -> "codex") -> P1 endpoint family fill -> config tier.
    // AUTHORITY-47B-1: non-prefetched keys start from the bundled row's
    // field; the prefetched path keeps the donor start because the row
    // block assigns this field only inside its branches (a broader start
    // would leak past the `is_none()` seam guards).
    let mut model_family = if is_prefetched {
        donor.map(|d| d.info.model_family).unwrap_or_default()
    } else {
        bundled_entry
            .map(|b| b.info.model_family)
            .unwrap_or_default()
    };
    let mut model_family_source =
        if !is_prefetched && bundled_entry.is_some_and(|b| b.info.model_family.is_some()) {
            FieldSource::BundledRow
        } else {
            FieldSource::BuiltIn
        };
    if let Some(row) = row {
        if let Some(family) = &row.info.model_family {
            model_family = Some(*family);
            model_family_source = FieldSource::ProxyRow;
        } else {
            match resolve_family(None, &row.info.model) {
                CatalogFamily::Xai => {
                    model_family = Some("xai".into());
                    model_family_source = FieldSource::CatalogInference;
                }
                CatalogFamily::OpenAi => {
                    model_family = Some("codex".into());
                    model_family_source = FieldSource::CatalogInference;
                }
                CatalogFamily::Anthropic | CatalogFamily::Other => {}
            }
            if model_family.is_none()
                && let Some(family) = &endpoints.default_model_family
                && *family != xai_grok_sampling_types::ModelFamily::Codex
            {
                model_family = Some(*family);
                model_family_source = FieldSource::EndpointDefaults;
            }
        }
    }
    // AUTHORITY-47B-1: non-prefetched — the resolver's family inference
    // + endpoint family fill run on the bundled row for EVERY key
    // (apex-b0f); mirror 1:1.
    if !is_prefetched && let Some(b) = bundled_entry {
        if model_family.is_none() {
            match resolve_family(b.info.model_family, &b.info.model) {
                CatalogFamily::Xai => {
                    model_family = Some("xai".into());
                    model_family_source = FieldSource::CatalogInference;
                }
                CatalogFamily::OpenAi => {
                    model_family = Some("codex".into());
                    model_family_source = FieldSource::CatalogInference;
                }
                CatalogFamily::Anthropic | CatalogFamily::Other => {}
            }
        }
        if model_family.is_none()
            && let Some(family) = &endpoints.default_model_family
            && *family != xai_grok_sampling_types::ModelFamily::Codex
        {
            model_family = Some(*family);
            model_family_source = FieldSource::EndpointDefaults;
        }
    }
    if let Some(family) = override_cfg.and_then(|ov| ov.model_family.as_ref()) {
        model_family = Some(*family);
        model_family_source = FieldSource::Config;
    }
    debug_assert_eq!(
        model_family, info.model_family,
        "model_family replay diverged from the resolver for {key:?}"
    );

    // ---- max_completion_tokens: explicit row field -> [model.<key>] ->
    // [models] global (config-file authority); no donor/catalog/P1 seam
    // touches this field.
    let mut max_completion_tokens = bundled_entry
        .map(|b| b.info.max_completion_tokens)
        .unwrap_or_default();
    let mut max_completion_tokens_source = if !is_prefetched
        && bundled_entry.is_some_and(|b| b.info.max_completion_tokens.is_some())
    {
        FieldSource::BundledRow
    } else {
        FieldSource::BuiltIn
    };
    if let Some(row) = row {
        max_completion_tokens = row.info.max_completion_tokens;
        if row.info.max_completion_tokens.is_some() {
            max_completion_tokens_source = FieldSource::ProxyRow;
        }
    }
    if let Some(tokens) = override_cfg.and_then(|ov| ov.max_completion_tokens) {
        max_completion_tokens = Some(tokens);
        max_completion_tokens_source = FieldSource::Config;
    } else if max_completion_tokens.is_none()
        && let Some(tokens) = cfg.models.max_completion_tokens
    {
        max_completion_tokens = Some(tokens);
        max_completion_tokens_source = FieldSource::Config;
    }
    debug_assert_eq!(
        max_completion_tokens, info.max_completion_tokens,
        "max_completion_tokens replay diverged from the resolver for {key:?}"
    );

    // ---- reasoning_efforts: explicit row field -> catalog inference ->
    // [model.<key>] config tier (a non-empty override wins even over a
    // row menu).
    let mut reasoning_efforts = bundled_entry
        .map(|b| b.info.reasoning_efforts.clone())
        .unwrap_or_default();
    let mut reasoning_efforts_source =
        if !is_prefetched && bundled_entry.is_some_and(|b| !b.info.reasoning_efforts.is_empty()) {
            FieldSource::BundledRow
        } else {
            FieldSource::BuiltIn
        };
    if let Some(row) = row {
        reasoning_efforts = row.info.reasoning_efforts.clone();
        if !row.info.reasoning_efforts.is_empty() {
            reasoning_efforts_source = FieldSource::ProxyRow;
        } else {
            let inferred = resolve_reasoning_efforts(None, &row.info.model);
            if !inferred.is_empty() {
                reasoning_efforts = inferred;
                reasoning_efforts_source = FieldSource::CatalogInference;
            }
        }
    }
    // AUTHORITY-47B-1: the resolver's menu inference also runs on the
    // non-prefetched bundled rows for EVERY key (apex-b0f); mirror 1:1.
    if !is_prefetched && let Some(b) = bundled_entry {
        if reasoning_efforts.is_empty() {
            let inferred = resolve_reasoning_efforts(None, &b.info.model);
            if !inferred.is_empty() {
                reasoning_efforts = inferred;
                reasoning_efforts_source = FieldSource::CatalogInference;
            }
        }
    }
    if let Some(override_cfg) = override_cfg
        && !override_cfg.reasoning_efforts.is_empty()
    {
        reasoning_efforts = override_cfg.reasoning_efforts.clone();
        reasoning_efforts_source = FieldSource::Config;
    }
    debug_assert_eq!(
        reasoning_efforts, info.reasoning_efforts,
        "reasoning_efforts replay diverged from the resolver for {key:?}"
    );

    // ---- cache_ttl: explicit row field -> [model.<key>] -> [models]
    // global (config-file authority); no seam touches this field.
    let mut cache_ttl = bundled_entry
        .map(|b| b.info.cache_ttl.clone())
        .unwrap_or_default();
    let mut cache_ttl_source =
        if !is_prefetched && bundled_entry.is_some_and(|b| b.info.cache_ttl.is_some()) {
            FieldSource::BundledRow
        } else {
            FieldSource::BuiltIn
        };
    if let Some(row) = row {
        cache_ttl = row.info.cache_ttl.clone();
        if row.info.cache_ttl.is_some() {
            cache_ttl_source = FieldSource::ProxyRow;
        }
    }
    if let Some(ttl) = override_cfg.and_then(|ov| ov.cache_ttl.as_ref()) {
        cache_ttl = Some(ttl.clone());
        cache_ttl_source = FieldSource::Config;
    } else if cache_ttl.is_none()
        && let Some(ttl) = &cfg.models.cache_ttl
    {
        cache_ttl = Some(ttl.clone());
        cache_ttl_source = FieldSource::Config;
    }
    debug_assert_eq!(
        cache_ttl, info.cache_ttl,
        "cache_ttl replay diverged from the resolver for {key:?}"
    );

    // ---- thinking_replay: MSGW-THINKREPLAY-1 (apex-ayl.108.1) — explicit
    // row field -> [model.<key>] -> [models] global (config-file
    // authority); no seam touches this field (the `cache_ttl` chain
    // verbatim). The bundled leg reads the shell ModelInfo (the models
    // crate is off-scope — the bundled constructor sets it to None).
    let mut thinking_replay = bundled_entry
        .map(|b| b.info.thinking_replay.clone())
        .unwrap_or_default();
    let mut thinking_replay_source =
        if !is_prefetched && bundled_entry.is_some_and(|b| b.info.thinking_replay.is_some()) {
            FieldSource::BundledRow
        } else {
            FieldSource::BuiltIn
        };
    if let Some(row) = row {
        thinking_replay = row.info.thinking_replay.clone();
        if row.info.thinking_replay.is_some() {
            thinking_replay_source = FieldSource::ProxyRow;
        }
    }
    if let Some(tr) = override_cfg.and_then(|ov| ov.thinking_replay.as_ref()) {
        thinking_replay = Some(tr.clone());
        thinking_replay_source = FieldSource::Config;
    } else if thinking_replay.is_none()
        && let Some(tr) = &cfg.models.thinking_replay
    {
        thinking_replay = Some(tr.clone());
        thinking_replay_source = FieldSource::Config;
    }
    debug_assert_eq!(
        thinking_replay, info.thinking_replay,
        "thinking_replay replay diverged from the resolver for {key:?}"
    );

    // ---- top_k / stop_sequences: MGW F2 (apex-ayl.113) — explicit row
    // field -> [model.<key>] -> [models] global (config-file authority);
    // no seam touches these fields (the `cache_ttl` chain verbatim).
    let mut top_k = bundled_entry.map(|b| b.info.top_k).unwrap_or_default();
    let mut top_k_source =
        if !is_prefetched && bundled_entry.is_some_and(|b| b.info.top_k.is_some()) {
            FieldSource::BundledRow
        } else {
            FieldSource::BuiltIn
        };
    if let Some(row) = row {
        top_k = row.info.top_k;
        if row.info.top_k.is_some() {
            top_k_source = FieldSource::ProxyRow;
        }
    }
    if let Some(v) = override_cfg.and_then(|ov| ov.top_k) {
        top_k = Some(v);
        top_k_source = FieldSource::Config;
    } else if top_k.is_none()
        && let Some(v) = cfg.models.top_k
    {
        top_k = Some(v);
        top_k_source = FieldSource::Config;
    }
    debug_assert_eq!(
        top_k, info.top_k,
        "top_k replay diverged from the resolver for {key:?}"
    );

    let mut stop_sequences = bundled_entry
        .map(|b| b.info.stop_sequences.clone())
        .unwrap_or_default();
    let mut stop_sequences_source =
        if !is_prefetched && bundled_entry.is_some_and(|b| b.info.stop_sequences.is_some()) {
            FieldSource::BundledRow
        } else {
            FieldSource::BuiltIn
        };
    if let Some(row) = row {
        stop_sequences = row.info.stop_sequences.clone();
        if row.info.stop_sequences.is_some() {
            stop_sequences_source = FieldSource::ProxyRow;
        }
    }
    if let Some(v) = override_cfg.and_then(|ov| ov.stop_sequences.as_ref()) {
        stop_sequences = Some(v.clone());
        stop_sequences_source = FieldSource::Config;
    } else if stop_sequences.is_none()
        && let Some(v) = &cfg.models.stop_sequences
    {
        stop_sequences = Some(v.clone());
        stop_sequences_source = FieldSource::Config;
    }
    debug_assert_eq!(
        stop_sequences, info.stop_sequences,
        "stop_sequences replay diverged from the resolver for {key:?}"
    );

    // ---- disable_parallel_tool_use / tools_cache_breakpoint: MGW F5
    // (apex-ayl.114) — the `cache_ttl`/F2 chain verbatim (bool is Copy;
    // the PLURAL row key stays a string here — resolution to
    // Option<ToolCacheBreakpoint> happens in sampling_config_for_model).
    let mut disable_parallel_tool_use = bundled_entry
        .map(|b| b.info.disable_parallel_tool_use)
        .unwrap_or_default();
    let mut disable_parallel_tool_use_source = if !is_prefetched
        && bundled_entry.is_some_and(|b| b.info.disable_parallel_tool_use.is_some())
    {
        FieldSource::BundledRow
    } else {
        FieldSource::BuiltIn
    };
    if let Some(row) = row {
        disable_parallel_tool_use = row.info.disable_parallel_tool_use;
        if row.info.disable_parallel_tool_use.is_some() {
            disable_parallel_tool_use_source = FieldSource::ProxyRow;
        }
    }
    if let Some(v) = override_cfg.and_then(|ov| ov.disable_parallel_tool_use) {
        disable_parallel_tool_use = Some(v);
        disable_parallel_tool_use_source = FieldSource::Config;
    } else if disable_parallel_tool_use.is_none()
        && let Some(v) = cfg.models.disable_parallel_tool_use
    {
        disable_parallel_tool_use = Some(v);
        disable_parallel_tool_use_source = FieldSource::Config;
    }
    debug_assert_eq!(
        disable_parallel_tool_use, info.disable_parallel_tool_use,
        "disable_parallel_tool_use replay diverged from the resolver for {key:?}"
    );

    let mut tools_cache_breakpoint = bundled_entry
        .map(|b| b.info.tools_cache_breakpoint.clone())
        .unwrap_or_default();
    let mut tools_cache_breakpoint_source = if !is_prefetched
        && bundled_entry.is_some_and(|b| b.info.tools_cache_breakpoint.is_some())
    {
        FieldSource::BundledRow
    } else {
        FieldSource::BuiltIn
    };
    if let Some(row) = row {
        tools_cache_breakpoint = row.info.tools_cache_breakpoint.clone();
        if row.info.tools_cache_breakpoint.is_some() {
            tools_cache_breakpoint_source = FieldSource::ProxyRow;
        }
    }
    if let Some(v) = override_cfg.and_then(|ov| ov.tools_cache_breakpoint.as_ref()) {
        tools_cache_breakpoint = Some(v.clone());
        tools_cache_breakpoint_source = FieldSource::Config;
    } else if tools_cache_breakpoint.is_none()
        && let Some(v) = &cfg.models.tools_cache_breakpoint
    {
        tools_cache_breakpoint = Some(v.clone());
        tools_cache_breakpoint_source = FieldSource::Config;
    }
    debug_assert_eq!(
        tools_cache_breakpoint, info.tools_cache_breakpoint,
        "tools_cache_breakpoint replay diverged from the resolver for {key:?}"
    );

    // ---- server_tools / mcp_servers / mcp_toolset_server: MGW F1
    // (apex-ayl.115) — the `cache_ttl`/F2/F5 chain verbatim (the row
    // layer keeps the RAW forms; canonical-slug resolution happens in
    // sampling_config_for_model).
    let mut server_tools = bundled_entry
        .map(|b| b.info.server_tools.clone())
        .unwrap_or_default();
    let mut server_tools_source =
        if !is_prefetched && bundled_entry.is_some_and(|b| b.info.server_tools.is_some()) {
            FieldSource::BundledRow
        } else {
            FieldSource::BuiltIn
        };
    if let Some(row) = row {
        server_tools = row.info.server_tools.clone();
        if row.info.server_tools.is_some() {
            server_tools_source = FieldSource::ProxyRow;
        }
    }
    if let Some(v) = override_cfg.and_then(|ov| ov.server_tools.as_ref()) {
        server_tools = Some(v.clone());
        server_tools_source = FieldSource::Config;
    } else if server_tools.is_none()
        && let Some(v) = &cfg.models.server_tools
    {
        server_tools = Some(v.clone());
        server_tools_source = FieldSource::Config;
    }
    debug_assert_eq!(
        server_tools, info.server_tools,
        "server_tools replay diverged from the resolver for {key:?}"
    );

    let mut mcp_servers = bundled_entry
        .map(|b| b.info.mcp_servers.clone())
        .unwrap_or_default();
    let mut mcp_servers_source =
        if !is_prefetched && bundled_entry.is_some_and(|b| b.info.mcp_servers.is_some()) {
            FieldSource::BundledRow
        } else {
            FieldSource::BuiltIn
        };
    if let Some(row) = row {
        mcp_servers = row.info.mcp_servers.clone();
        if row.info.mcp_servers.is_some() {
            mcp_servers_source = FieldSource::ProxyRow;
        }
    }
    if let Some(v) = override_cfg.and_then(|ov| ov.mcp_servers.as_ref()) {
        mcp_servers = Some(v.clone());
        mcp_servers_source = FieldSource::Config;
    } else if mcp_servers.is_none()
        && let Some(v) = &cfg.models.mcp_servers
    {
        mcp_servers = Some(v.clone());
        mcp_servers_source = FieldSource::Config;
    }
    debug_assert_eq!(
        mcp_servers, info.mcp_servers,
        "mcp_servers replay diverged from the resolver for {key:?}"
    );

    let mut mcp_toolset_server = bundled_entry
        .map(|b| b.info.mcp_toolset_server.clone())
        .unwrap_or_default();
    let mut mcp_toolset_server_source =
        if !is_prefetched && bundled_entry.is_some_and(|b| b.info.mcp_toolset_server.is_some()) {
            FieldSource::BundledRow
        } else {
            FieldSource::BuiltIn
        };
    if let Some(row) = row {
        mcp_toolset_server = row.info.mcp_toolset_server.clone();
        if row.info.mcp_toolset_server.is_some() {
            mcp_toolset_server_source = FieldSource::ProxyRow;
        }
    }
    if let Some(v) = override_cfg.and_then(|ov| ov.mcp_toolset_server.as_ref()) {
        mcp_toolset_server = Some(v.clone());
        mcp_toolset_server_source = FieldSource::Config;
    } else if mcp_toolset_server.is_none()
        && let Some(v) = &cfg.models.mcp_toolset_server
    {
        mcp_toolset_server = Some(v.clone());
        mcp_toolset_server_source = FieldSource::Config;
    }
    debug_assert_eq!(
        mcp_toolset_server, info.mcp_toolset_server,
        "mcp_toolset_server replay diverged from the resolver for {key:?}"
    );

    // ---- m-2: enumerate every inference branch that can produce a
    // Messages backend, with honest reachability/fired flags.
    // AUTHORITY-47B-1: the row the resolver's inference seams actually
    // ran on — the prefetched row when present, else the bundled row for
    // EVERY non-prefetched key (the seams run on it there too for all
    // keys, apex-b0f).
    let inference_input = row.or(bundled_entry);
    let inference_branches = vec![
        InferenceBranch {
            name: "catalog-inference-to-messages",
            reachable_for_messages: inference_input.is_some_and(|r| {
                r.info.api_backend == ApiBackend::default()
                    && r.info.feed_api_backend.is_none()
                    && resolve_family(r.info.model_family, &r.info.model)
                        == CatalogFamily::Anthropic
                    && !donor.is_some_and(|d| d.info.api_backend != ApiBackend::default())
            }),
            fired: api_backend_source == FieldSource::CatalogInference
                && api_backend == ApiBackend::Messages,
        },
        InferenceBranch {
            name: "donor-inheritance-to-messages",
            reachable_for_messages: row.is_some_and(|r| {
                r.info.api_backend == ApiBackend::default() && r.info.feed_api_backend.is_none()
            }) && donor
                .is_some_and(|d| d.info.api_backend == ApiBackend::Messages),
            fired: api_backend_source == FieldSource::Donor && api_backend == ApiBackend::Messages,
        },
        InferenceBranch {
            name: "endpoint-defaults-inference-to-messages",
            // ANTHROPIC-WIRE-1 (cut 2) refusal branch: an anthropic row
            // meeting a non-messages endpoint default is the shape that
            // always reaches it for the messages wire (T29 m-2).
            reachable_for_messages: inference_input.is_some_and(|r| {
                r.info.api_backend == ApiBackend::default()
                    && r.info.feed_api_backend.is_none()
                    && resolve_family(r.info.model_family, &r.info.model)
                        != CatalogFamily::Anthropic
                    && !donor.is_some_and(|d| d.info.api_backend != ApiBackend::default())
            }) && is_anthropic_model(&info.model)
                && endpoints
                    .default_api_backend
                    .as_ref()
                    .is_some_and(|b| b != &ApiBackend::Messages),
            fired: endpoint_inference_fired,
        },
    ];

    ModelAuthorityView {
        model: info.model.clone(),
        context_window: FieldAuthority {
            value: context_window,
            source: context_window_source,
        },
        api_backend: FieldAuthority {
            value: api_backend,
            source: api_backend_source,
        },
        model_family: FieldAuthority {
            value: model_family,
            source: model_family_source,
        },
        max_completion_tokens: FieldAuthority {
            value: max_completion_tokens,
            source: max_completion_tokens_source,
        },
        reasoning_efforts: FieldAuthority {
            value: reasoning_efforts,
            source: reasoning_efforts_source,
        },
        cache_ttl: FieldAuthority {
            value: cache_ttl,
            source: cache_ttl_source,
        },
        thinking_replay: FieldAuthority {
            value: thinking_replay,
            source: thinking_replay_source,
        },
        top_k: FieldAuthority {
            value: top_k,
            source: top_k_source,
        },
        stop_sequences: FieldAuthority {
            value: stop_sequences,
            source: stop_sequences_source,
        },
        disable_parallel_tool_use: FieldAuthority {
            value: disable_parallel_tool_use,
            source: disable_parallel_tool_use_source,
        },
        tools_cache_breakpoint: FieldAuthority {
            value: tools_cache_breakpoint,
            source: tools_cache_breakpoint_source,
        },
        server_tools: FieldAuthority {
            value: server_tools,
            source: server_tools_source,
        },
        mcp_servers: FieldAuthority {
            value: mcp_servers,
            source: mcp_servers_source,
        },
        mcp_toolset_server: FieldAuthority {
            value: mcp_toolset_server,
            source: mcp_toolset_server_source,
        },
        inference_branches,
    }
}

/// REQVALID-1 47b (Option C): the strict messages-wire model binding
/// gate. A requested slug binds by EXACT `info.model` equality over the
/// resolved catalog — the 47a `alias_slug` version-separator bridge and
/// the sibling-slug inheritance pass are retired as binding authorities
/// here (the alias bridge survives only inside the R5 max_output table as
/// a documented exception; the sibling pass stays in the effective
/// resolver, out of the 6-tier authority chain). Zero exact matches is a
/// typed absence rejection; more than one (duplicate twin rows — 1M
/// context-window variants sharing a wire slug — are operator-sanctioned,
/// apex-ayl.136) binds instead of rejecting: 6-tier priority (an explicit
/// [model.<key>] config row beats a prefetched row, which beats a
/// bundled row) with same-tier ties broken by resolved-map order
/// (deterministic; mirrors `find_model_by_id`'s slug scan within a
/// tier). On a bound entry, a Messages `api_backend` additionally
/// requires an EXPLICIT authority (an explicit row field or a
/// `[model.<id>]` config entry) — a Messages backend that arrived by
/// inference (donor, catalog, or endpoint defaults — including the
/// anthropic endpoint-default inference-to-messages branch) fails closed
/// with a typed rejection. In-memory only: the gate performs no proxy
/// metadata fetch per operation (T31) and no `ModelInfo::fallback`-shaped
/// binding.
pub(crate) fn bind_messages_wire_model(
    cfg: &Config,
    prefetched: Option<IndexMap<String, ModelEntry>>,
    requested_slug: &str,
) -> Result<ModelAuthorityView, SamplingError> {
    let models = resolve_model_list(cfg, prefetched.clone());
    let matches: Vec<(String, &ModelEntry)> = models
        .iter()
        .filter(|(_, entry)| entry.info.model == requested_slug)
        .map(|(key, entry)| (key.clone(), entry))
        .collect();
    let (key, entry) = match matches.as_slice() {
        [(key, entry)] => (key, *entry),
        [] => {
            return Err(SamplingError::InvalidConfiguration(
                "messages-wire binding failed: no catalog model with an exact info.model slug match (the 47b gate is exact-match only; the dotted/hyphen alias and prefix bridges are retired)",
            ));
        }
        _ => {
            // Duplicate twin rows are operator-sanctioned (1M context-window
            // variants sharing a wire slug, apex-ayl.136). Selection
            // follows the 6-tier authority chain (the same sources
            // model_authority_view tiers by): an explicit [model.<key>]
            // config row beats a prefetched row, which beats a bundled
            // row; same-tier ties break by resolved-map order
            // (deterministic — mirrors find_model_by_id's slug scan
            // within a tier). A bundled twin row can therefore never
            // shadow the user's explicit config row for the slug.
            let chosen = matches
                .iter()
                .enumerate()
                .min_by_key(|(pos, (key, _))| {
                    let tier = if cfg.config_models.contains_key(key) {
                        0u8
                    } else if prefetched
                        .as_ref()
                        .map_or(false, |rows| rows.contains_key(key))
                    {
                        1
                    } else {
                        2
                    };
                    (tier, *pos)
                })
                .expect("matches is non-empty in the _ arm");
            let (key, entry) = (&chosen.1.0, chosen.1.1);
            tracing::debug!(
                requested_slug,
                candidate_keys = ?matches
                    .iter()
                    .map(|(k, _)| k.as_str())
                    .collect::<Vec<_>>(),
                bound_key = key.as_str(),
                "47b gate: duplicate info.model slug — bound by tier priority (config > prefetched > bundled), map-order tie-break"
            );
            (key, entry)
        }
    };
    let view = model_authority_view(cfg, key, &prefetched, entry);
    if view.api_backend.value == ApiBackend::Messages
        && !matches!(
            view.api_backend.source,
            FieldSource::Config | FieldSource::ProxyRow
        )
    {
        return Err(SamplingError::InvalidConfiguration(
            "messages-wire binding failed: a Messages api_backend requires an explicit authority (an explicit row api_backend field or a [model.<id>] config entry); an inferred messages backend fails closed",
        ));
    }
    Ok(view)
}
/// Whether the EFFECTIVE Auto-mode classifier model supports reasoning effort. That is the model actually routed to (`aux_model` when the aux sampler resolved), else the session model the worker falls back to.
/// A model not found in the catalog resolves `false` (conservative; also covers the Tier-2 synthetic proxy entry). Drives the built-in `low` effort default.
pub(crate) fn effective_classifier_supports_re(
    aux_model: Option<&str>,
    session_model: &str,
    models: &IndexMap<String, ModelEntry>,
) -> bool {
    find_model_by_id(models, aux_model.unwrap_or(session_model))
        .map(|e| e.info().supports_reasoning_effort)
        .unwrap_or(false)
}
/// One reasoning effort, and the model id that reaches it.
/// Most models leave this list empty and send one id at every effort.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelVariant {
    pub effort: ReasoningEffort,
    pub model_id: String,
}
/// CATALOG-BAKE-1 (apex-071, D2): map one embedded-catalog row (the
/// enriched `xai-grok-models::DefaultModelEntry`) into a
/// [`ModelEntryConfig`] for the Layer-1 base. Mirrors the pre-bake
/// seed-row mapping: endpoint defaults fill `base_url` unless the row pins
/// its own native endpoint, and the generated cap aliases
/// fold into the runtime caps (`max_input_tokens` -> `context_window`,
/// `max_output_tokens` -> `max_completion_tokens`, values above u32::MAX
/// dropped), and the feed provenance fields stay `None` — they are
/// feed-only, and a bundled row is not a feed row (apex-93d semantics
/// preserved).
pub(crate) fn entry_config_from_default_row(
    row: &crate::models::DefaultModelEntry,
    endpoints: &EndpointsConfig,
) -> ModelEntryConfig {
    let api_backend = row.api_backend.clone().unwrap_or_default();
    let tool_search = row.resolved_tool_search();
    // The enum is the switch. For baked rows the projected bit matches today's
    // `supports_search_tool` fold: off stays closed, Responses client and
    // Messages server stay open. Responses server stays closed until the
    // hosted declaration lands.
    let supports_search_tool = tool_search.legacy_admission_bit(api_backend.clone());
    let scalar = row
        .context_window
        .or_else(|| row.max_input_tokens.and_then(NonZeroU64::new));
    let (context_window, context_windows) =
        context_window_choices(scalar, row.context_windows.as_deref().unwrap_or_default())
            .unwrap_or_else(|| {
                (
                    NonZeroU64::new(200_000).expect("200000 is non-zero"),
                    Vec::new(),
                )
            });
    ModelEntryConfig {
        id: row.id.clone(),
        model: row.model.clone(),
        model_family: row.model_family,
        multi_agent_v2: row.multi_agent_v2,
        strict_responses_input: row.strict_responses_input.unwrap_or(false),
        supports_search_tool,
        tool_search,
        tool_search_variants: row.tool_search_variants.clone(),
        wire_capabilities: row.wire_capabilities.clone().map(|mut wire| {
            wire.max_output_tokens = [
                row.max_completion_tokens,
                row.max_output_tokens.and_then(|n| u32::try_from(n).ok()),
            ]
            .into_iter()
            .flatten()
            .filter_map(std::num::NonZeroU32::new)
            .min();
            wire
        }),
        base_url: row
            .base_url
            .clone()
            .unwrap_or_else(|| endpoints.resolve_inference_base_url()),
        api_base_url: row
            .base_url
            .is_none()
            .then(|| endpoints.xai_api_base_url.clone()),
        name: row.name.clone(),
        description: row.description.clone(),
        context_window,
        feed_max_input_tokens: None,
        feed_max_output_tokens: None,
        feed_api_backend: None,
        feed_strict_responses_input: None,
        auto_compact_threshold_percent: row.auto_compact_threshold_percent,
        system_prompt_label: row.system_prompt_label.clone(),
        temperature: None,
        top_p: None,
        max_completion_tokens: row
            .max_completion_tokens
            .or_else(|| row.max_output_tokens.and_then(|v| u32::try_from(v).ok())),
        api_backend,
        auth_scheme: row.auth_scheme,
        // Only catalog declarations select these built-in edit profiles.
        // User-configured rows keep their explicit agent or the normal default.
        agent_type: match row.model_family {
            Some(xai_grok_sampling_types::ModelFamily::Codex) => "codex".to_owned(),
            Some(
                xai_grok_sampling_types::ModelFamily::Xai
                | xai_grok_sampling_types::ModelFamily::Anthropic
                | xai_grok_sampling_types::ModelFamily::Google
                | xai_grok_sampling_types::ModelFamily::OpenAi,
            ) => "grok-build".to_owned(),
            _ => default_agent_type(),
        },
        inference_idle_timeout_secs: None,
        max_retries: None,
        rate_limit_retry_threshold: None,
        subagent_rate_limit_max_attempts: None,
        api_key: None,
        env_key: None,
        extra_headers: row
            .extra_headers
            .as_ref()
            .map(|h| h.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
        use_concise: false,
        hidden: false,
        supported_in_api: true,
        reasoning_effort: row.reasoning_effort,
        supports_reasoning_effort: row.supports_reasoning_effort.unwrap_or(false),
        reasoning_efforts: row.reasoning_efforts.clone().unwrap_or_default(),
        variants: Vec::new(),
        supports_backend_search: row.supports_backend_search.unwrap_or(false),
        normalize_content_types: false,
        compactions_remaining: row.compactions_remaining,
        compaction_at_tokens: row.compaction_at_tokens,
        show_model_fingerprint: false,
        stream_tool_calls: None,
        laziness_detector: LazinessDetectorPerModelConfig::default(),
        cache_ttl: row.cache_ttl.clone(),
        // MSGW-THINKREPLAY-1 (apex-ayl.108.1): same ruling for the
        // thinking_replay row key (xai-grok-models is off-scope; the
        // operator surface is config.toml).
        thinking_replay: None,
        // MGW F2 (apex-ayl.113): the bundled catalog rows carry no top_k /
        // stop_sequences keys (xai-grok-models is off-scope; the operator
        // surface is config.toml).
        // MGW F5 (apex-ayl.114): same ruling for the two tool-control keys
        // (disable_parallel_tool_use / tools_cache_breakpoint).
        // MCP server and tool-set bindings remain config-only.
        top_k: None,
        stop_sequences: None,
        disable_parallel_tool_use: None,
        tools_cache_breakpoint: None,
        server_tools: row.server_tools.clone(),
        mcp_servers: None,
        mcp_toolset_server: None,
        notice: None,
        context_windows,
        max_request_bytes: None,
        reasoning_effort_server_default: false,
        reasoning_summary: None,
    }
}
fn default_models(endpoints: &EndpointsConfig) -> IndexMap<String, ModelEntryConfig> {
    // CATALOG-BAKE-1 (apex-071, D1/D2): the bundled seed IS the merged
    // catalog (role pins + models array in `default_models.json`); the
    // enriched crate rows carry the full curated fields, so the offline
    // fallback carries the whole curated catalog.
    let rows = crate::models::default_model_rows();
    tracing::debug!(
        count = rows.len(),
        "loaded default models from the embedded catalog"
    );
    rows.iter()
        .map(|m| {
            assert!(
                !m.model.is_empty(),
                "default_models.json: entry id={:?} has empty `model` field",
                m.id
            );
            let key = m.id.clone().unwrap_or_else(|| m.model.clone());
            (key, entry_config_from_default_row(m, endpoints))
        })
        .collect()
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelEntryConfig {
    /// Stable unique identifier for this catalog entry.
    /// When present, used as the catalog map key.
    /// Falls back to `model` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The routing slug sent in API requests.
    pub model: String,
    /// See [`ModelInfo::model_family`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_family: Option<xai_grok_sampling_types::ModelFamily>,
    /// Per-model native (v2) multi-agent gate (MA-3, spec Q1.2). `Some(true)`
    /// is one conjunct of the `NativeAgentsEnabled` formula; `None`/`false`
    /// ship dark. Deliberately has no endpoint- or global-level default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_agent_v2: Option<bool>,
    /// See [`ModelInfo::strict_responses_input`].
    #[serde(default)]
    pub strict_responses_input: bool,
    /// Native hosted tool discovery (S3a): the row advertises the model-side
    /// `tool_search` contract. Absent = false (gate stays closed).
    #[serde(default)]
    pub supports_search_tool: bool,
    /// Resolved tool search mode. Absent on the wire JSON means
    /// [`ToolSearchMode::Off`] via serde default. Baked and TOML resolution
    /// set this from an explicit `tool_search` or from `supports_search_tool`.
    #[serde(default)]
    pub tool_search: ToolSearchMode,
    /// Ordered native Messages search variants; absent defaults to BM25.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_search_variants: Option<xai_grok_sampling_types::ToolSearchVariants>,
    /// Protocol capabilities. Routes can restrict these at binding time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_capabilities: Option<xai_grok_sampling_types::WireCapabilities>,
    /// The base URL of the model. e.g. "https://api.x.ai/v1"
    pub base_url: String,
    /// Human-readable display name of the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Message clients show while this model is selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<ModelNotice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    /// The API key for this model's provider.
    /// If not set, falls back to env_key, then XAI_API_KEY.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Environment variable name(s) that hold the provider API key.
    /// Accepts a string or an array (first set, non-empty value wins).
    /// If not set, falls back to XAI_API_KEY.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_key: Option<EnvKeys>,
    /// Values: "chat_completions" (default), "responses", "messages", "generate_content"
    #[serde(default)]
    pub api_backend: ApiBackend,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_scheme: Option<AuthScheme>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub supports_reasoning_effort: bool,
    /// Per-model reasoning-effort menu (source of truth).
    /// The two legacy fields above are derived from this list when it is non-empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<ReasoningEffortOption>,
    /// True when the endpoint advertised the menu without naming a default; the request then omits the effort so the server applies its own.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reasoning_effort_server_default: bool,
    /// The id to send for each effort, empty unless the backend spells the effort into the model id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<ModelVariant>,
    /// Extra headers to send with requests to this model's endpoint.
    /// Useful for BYOK (Bring Your Own Key) scenarios.
    /// Example: { "x-anthropic-api-key" = "sk-ant-..." }
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub extra_headers: IndexMap<String, String>,
    /// The total context window size in tokens for this model.
    /// Used for auto-compact threshold calculations.
    /// Required: BYOK users must explicitly set this in config.toml.
    pub context_window: NonZeroU64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_windows: Vec<NonZeroU64>,
    /// CATALOG-HYDRATE-1 (apex-93d): the raw context-window value the live
    /// `/v1/models` feed reported for this row (via any accepted feed key),
    /// observed before the fetch-time fold applies `DEFAULT_CONTEXT_WINDOW`.
    /// `None` = the feed reported no window for this row, so `context_window`
    /// is a config row, a donor/endpoint fill, or the default — never the
    /// feed. Provenance only: routing and compaction read `context_window`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_max_input_tokens: Option<u64>,
    /// CATALOG-HYDRATE-1 (apex-93d): the raw max-output budget the live
    /// `/v1/models` feed reported for this row, observed before the u32
    /// fold into `max_completion_tokens` (a feed value > u32::MAX keeps its
    /// provenance even when the fold drops it). `None` = the feed reported
    /// no budget. Provenance only: the wire budget reads
    /// `max_completion_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_max_output_tokens: Option<u64>,
    /// Valid explicit backend from the live feed, before default folding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_api_backend: Option<ApiBackend>,
    /// Explicit `strict_responses_input` from the live feed; `None` = the row
    /// omitted it, so the merge donates or infers it (np-fix-strict-infer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_strict_responses_input: Option<bool>,
    /// Provider request-body cap in bytes; unset resolves to the `api_backend` default (30 MB for `messages`, else 50 MiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_bytes: Option<NonZeroU64>,
    /// Per-model auto-compact threshold (0-100). When the session's token usage exceeds this percentage of `context_window`, the conversation is summarized.
    /// Resolver precedence: requirements > env > user (per-model > global) > managed (per-model > global). Below those: remote per-model (this field) > remote global > 85.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_threshold_percent: Option<u8>,
    /// Per-model system-prompt identity label (not UI `name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_label: Option<String>,
    /// The base URL to use when authenticating with an API key (non-session auth).
    /// When set, `base_url` is used for session-based auth and `api_base_url` for API key auth.
    /// When not set, `base_url` is used for all auth methods (e.g. BYOK / third-party models).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_base_url: Option<String>,
    /// When true, this model uses concise mode (compact system prompt, concise tool output, concise user message prefix, reduced toolset).
    #[serde(default, skip_serializing_if = "is_false")]
    pub use_concise: bool,
    /// The type of system prompt to use for this model.
    /// e.g. "grok-build", "codex".
    #[serde(default = "default_agent_type")]
    pub agent_type: String,
    /// Maximum seconds to wait between SSE chunks during inference streaming. When no chunk is received within this duration, the request fails with a non-retryable `IdleTimeout` error.
    /// This is a per-chunk deadline that resets on every received chunk, NOT a total-turn timeout. Default: 300 seconds (5 minutes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_idle_timeout_secs: Option<u64>,
    /// Maximum number of retries for transient API errors (429, 500, 502, etc.)
    /// during a single inference request. Default: 5.
    /// Can also be set via the `GROK_MAX_RETRIES` environment variable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    /// Total-attempt ceiling for rate-limited requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_retry_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_rate_limit_max_attempts: Option<u32>,
    /// Exclude from the client model picker; still usable internally (web_search, etc.).
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
    /// When false, only OAuth users see this in the picker.
    #[serde(default = "default_true")]
    pub supported_in_api: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub supports_backend_search: bool,
    /// apex-ayl.77 E2 ruling R-B (binding flag spec): rewrite
    /// `input_text`/`output_text` content parts to `"text"` for a Responses
    /// shim that rejects the native part types. Row-level named opt-in; no
    /// model family implies it, and a row without it keeps the spec parts.
    #[serde(default, skip_serializing_if = "is_false")]
    pub normalize_content_types: bool,
    /// Per-model config for the `x-compactions-remaining` header; `None` disables it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compactions_remaining: Option<CompactionsRemaining>,
    /// Per-model config for the `x-compaction-at` header; `None` disables it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_at_tokens: Option<CompactionAtTokens>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub show_model_fingerprint: bool,
    /// Inject `stream_tool_calls: true` into the request body so the upstream emits per-chunk `function_call_arguments.delta`.
    /// Without this set, xAI API models send args as one delta event, defeating the purpose of streaming.
    /// Per-model opt-in: BYOK endpoints that don't understand the flag should leave this unset to avoid request errors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_tool_calls: Option<bool>,
    /// Responses API `reasoning.summary` for this model; unset keeps the built-in `concise`.
    /// `none` omits the field for BYOK gateways that reject it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_summary: Option<ReasoningSummary>,
    /// Per-model Layer-3 LazinessDetector configuration.
    /// Defaults to the all-disabled state via `#[serde(default)]`.
    #[serde(default, skip_serializing_if = "is_default_laziness_detector")]
    pub laziness_detector: LazinessDetectorPerModelConfig,
    /// Messages-wire stable-head cache retention tier ("5m" or "1h");
    /// `None` = the wire default 5m. Unknown values are refused (warned)
    /// in `sampling_config_for_model` and map to the 5m default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<String>,
    /// Older-assistant thinking replay policy (MSGW-THINKREPLAY-1,
    /// apex-ayl.108.1); `None` = all-older cap-aware verbatim replay.
    /// Unknown values are refused (warned) in `sampling_config_for_model`
    /// and map to the default (replay ON).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_replay: Option<String>,
    /// Top-k sampling (docs GA L3060); `None` = absent on the wire.
    /// Mutually exclusive with `thinking` locally (Gate 4/5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    /// Custom stop strings (docs GA L1246), comma-separated; split +
    /// trimmed in `sampling_config_for_model` (empty → `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<String>,
    /// Disable parallel tool use (F5, apex-ayl.114); row key
    /// `disable_parallel_tool_use` (bool). `None` = unset (absent on the
    /// wire).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_parallel_tool_use: Option<bool>,
    /// Per-tool cache breakpoint (F5, apex-ayl.114); PLURAL row key
    /// `tools_cache_breakpoint`, `off` | `last` (case-insensitive; unknown
    /// values soft-refused in `sampling_config_for_model`). SINGULAR struct
    /// field — intentional, do not unify. `None` = unset (Off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_cache_breakpoint: Option<String>,
    /// Server-tool member selection (F1, apex-ayl.115); the row key
    /// `server_tools` is a comma-separated STRING of family names or dated
    /// slugs; resolved to canonical dated type strings in
    /// `sampling_config_for_model` (unknown slugs soft-refused — warn +
    /// skip). `None` = unset (no members).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_tools: Option<String>,
    /// Remote MCP server declarations (F1, apex-ayl.115, BETA shape); the
    /// row key `mcp_servers` is the cut's one structured (array-of-tables)
    /// key — the `extra_headers` object-row precedent. The row layer
    /// carries the raw ST decl form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<McpServerDecl>>,
    /// Names an `mcp_servers` entry; pairs with the "mcp_toolset" member
    /// (F1, apex-ayl.115). Pairing violations are HARD-refused at config
    /// load. `None` = unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_toolset_server: Option<String>,
}
impl Default for ModelEntryConfig {
    /// Matches the per-field serde defaults so construction sites (tests especially) can use `..Default::default()`
    /// and new fields don't ripple through every literal. `model`, `base_url`, and `context_window` have no serde
    /// default (they are required in config.toml); here they are empty / the inert minimum and real entries must set them.
    fn default() -> Self {
        Self {
            id: None,
            model: String::new(),
            model_family: None,
            base_url: String::new(),
            name: None,
            description: None,
            notice: None,
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            api_key: None,
            env_key: None,
            api_backend: ApiBackend::default(),
            auth_scheme: None,
            reasoning_effort: None,
            supports_reasoning_effort: false,
            reasoning_efforts: Vec::new(),
            reasoning_effort_server_default: false,
            variants: Vec::new(),
            extra_headers: IndexMap::new(),
            context_window: NonZeroU64::MIN,
            context_windows: Vec::new(),
            max_request_bytes: None,
            auto_compact_threshold_percent: None,
            system_prompt_label: None,
            api_base_url: None,
            use_concise: false,
            agent_type: default_agent_type(),
            inference_idle_timeout_secs: None,
            max_retries: None,
            rate_limit_retry_threshold: None,
            subagent_rate_limit_max_attempts: None,
            hidden: false,
            supported_in_api: true,
            supports_backend_search: false,
            compactions_remaining: None,
            compaction_at_tokens: None,
            show_model_fingerprint: false,
            stream_tool_calls: None,
            reasoning_summary: None,
            laziness_detector: LazinessDetectorPerModelConfig::default(),
            multi_agent_v2: None,
            strict_responses_input: false,
            supports_search_tool: false,
            tool_search: ToolSearchMode::Off,
            tool_search_variants: None,
            wire_capabilities: None,
            feed_max_input_tokens: None,
            feed_max_output_tokens: None,
            feed_api_backend: None,
            feed_strict_responses_input: None,
            normalize_content_types: false,
            cache_ttl: None,
            thinking_replay: None,
            top_k: None,
            stop_sequences: None,
            disable_parallel_tool_use: None,
            tools_cache_breakpoint: None,
            server_tools: None,
            mcp_servers: None,
            mcp_toolset_server: None,
        }
    }
}
/// Derives `PartialEq` on `f32`, which is fine for the current shape. Both `f32` fields default to `None`, so there's no parsed-vs-literal `0.7` float equality footgun.
/// If a future default introduces `Some(0.7)`, this helper must be reworked (e.g. compare on tolerance, or switch to a bit-pattern compare).
/// Otherwise `skip_serializing_if` starts emitting `[laziness_detector]` blocks for every model in `config.toml`.
fn is_default_laziness_detector(cfg: &LazinessDetectorPerModelConfig) -> bool {
    cfg == &LazinessDetectorPerModelConfig::default()
}
/// A `[model.foo]` entry from config.toml, parsed directly from raw TOML (bypassing deep merge).
/// Scalar fields are `Option` so absent means "inherit from defaults/prefetched".
/// The collection fields (`extra_headers`, `reasoning_efforts`) merge only when non-empty and so cannot express "override to empty."
#[derive(Clone, Debug, Serialize, Deserialize, Default, JsonSchema)]
#[serde(default)]
pub struct ConfigModelOverride {
    #[serde(skip)]
    pub provider: xai_grok_shell_base::provider::ProviderSelection,
    pub model: Option<String>,
    pub model_family: Option<xai_grok_sampling_types::ModelFamily>,
    /// True when the target backend enforces the strict OpenAI/Azure
    /// Responses input schema (replayed reasoning items with a non-empty
    /// `content` array 400 with `array_above_max_length` — REPLAY-1).
    /// Absent = false (lenient, byte-identical replay).
    #[serde(default)]
    pub strict_responses_input: bool,
    /// Native hosted tool discovery (S3a): the row advertises the model-side
    /// `tool_search` contract. TRI-STATE on an override: absent leaves the
    /// bundled row untouched, `true` enables, `false` DISABLES a bundled row
    /// that ships it enabled. A plain `bool` here was a one-way latch, so an
    /// operator could not turn native discovery off for a legacy-path A/B arm
    /// on the same binary.
    #[serde(default)]
    pub supports_search_tool: Option<bool>,
    /// Per-row tool search mode (`off` | `server` | `client`).
    /// Absent inherits the resolved row. An explicit value replaces it and
    /// selects the mode. Messages client projection also requires its beta.
    /// `supports_search_tool = true` still maps when this is absent
    /// (Messages → server, Responses → client).
    #[serde(default)]
    pub tool_search: Option<ToolSearchMode>,
    /// Ordered Messages native search types: bm25, regex, or both; absent inherits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_search_variants: Option<xai_grok_sampling_types::ToolSearchVariants>,
    /// Native hosted tool discovery (S3a): the operator's per-row list of tool
    /// NAMES to withhold on the admitted route, comma-separated. Absent leaves
    /// the row's list untouched (inherit); a present value replaces it.
    pub deferred_tools: Option<String>,
    /// Protocol capabilities. Routes can restrict these at binding time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_capabilities: Option<xai_grok_sampling_types::WireCapabilities>,
    pub base_url: Option<String>,
    /// Directory containing this model's mTLS client certificate and private key.
    /// Requires one HTTPS `base_url`; an alternate `api_base_url` is rejected.
    pub mtls_cert_dir: Option<PathBuf>,
    pub name: Option<String>,
    pub description: Option<String>,
    /// A notice with blank `text` clears the inherited one.
    pub notice: Option<ModelNotice>,
    pub api_key: Option<String>,
    /// Env var name(s) for the provider key: string or array in config.toml.
    pub env_key: Option<EnvKeys>,
    /// Name of a `[auth_provider.<name>]` credential helper that mints this model's bearer token.
    /// Static `api_key` / `env_key` win when both are set.
    pub auth_provider: Option<String>,
    pub model_provider: Option<String>,
    pub api_base_url: Option<String>,
    pub max_completion_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub api_backend: Option<ApiBackend>,
    pub auth_scheme: Option<AuthScheme>,
    /// Per-model native (v2) multi-agent gate (MA-3, spec Q1.2); `None` = dark.
    pub multi_agent_v2: Option<bool>,
    #[serde(default)]
    pub extra_headers: IndexMap<String, String>,
    #[serde(default)]
    pub query_params: IndexMap<String, String>,
    #[serde(default)]
    pub env_http_headers: IndexMap<String, String>,
    pub context_window: Option<u64>,
    pub context_windows: Option<Vec<NonZeroU64>>,
    pub max_request_bytes: Option<NonZeroU64>,
    /// Per-model auto-compact threshold override (0-100) from `[model.<id>]`.
    /// Read directly by `resolve_auto_compact_threshold_percent`.
    /// Intentionally NOT merged into `ModelInfo.auto_compact_threshold_percent` so the resolver can keep user-per-model distinct from GB-per-model.
    pub auto_compact_threshold_percent: Option<u8>,
    /// Per-model system-prompt identity; not merged into `ModelInfo` (tiered resolve).
    pub system_prompt_label: Option<String>,
    pub use_concise: Option<bool>,
    pub agent_type: Option<String>,
    pub inference_idle_timeout_secs: Option<u64>,
    pub max_retries: Option<u32>,
    pub rate_limit_retry_threshold: Option<u32>,
    pub subagent_rate_limit_max_attempts: Option<u32>,
    pub hidden: Option<bool>,
    pub supported_in_api: Option<bool>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub supports_reasoning_effort: Option<bool>,
    pub reasoning_efforts: Vec<ReasoningEffortOption>,
    pub supports_backend_search: Option<bool>,
    /// Rewrite Responses `input_text`/`output_text` parts to `"text"` for a
    /// text-only shim. Absent = inherit (baked rows ship false). `true` opts
    /// the row in; `false` clears a donor that set it.
    pub normalize_content_types: Option<bool>,
    /// Aliases must be registered in `config_model_override_parse::ALIASES`; serde rejects a table that contains both spellings otherwise.
    #[serde(alias = "send_compactions_remaining")]
    pub compactions_remaining: Option<CompactionsRemaining>,
    pub compaction_at_tokens: Option<CompactionAtTokens>,
    pub show_model_fingerprint: Option<bool>,
    pub stream_tool_calls: Option<bool>,
    /// Messages-wire stable-head cache retention tier ("5m" or "1h").
    /// Absent = inherit (donor/prefetched, else `[models]` global, else
    /// the wire default 5m).
    pub cache_ttl: Option<String>,
    pub reasoning_summary: Option<ReasoningSummary>,
    /// Older-assistant thinking replay policy (apex-ayl.108.1).
    /// Absent = inherit.
    pub thinking_replay: Option<String>,
    /// Top-k sampling (docs GA L3060). Absent = inherit.
    pub top_k: Option<u32>,
    /// Custom stop strings (docs GA L1246), comma-separated. Absent = inherit.
    pub stop_sequences: Option<String>,
    /// Disable parallel tool use (F5, apex-ayl.114). Absent = inherit.
    pub disable_parallel_tool_use: Option<bool>,
    /// Per-tool cache breakpoint (F5, apex-ayl.114), `off` | `last`.
    /// Absent = inherit.
    pub tools_cache_breakpoint: Option<String>,
    /// Server-tool member selection (F1, apex-ayl.115), comma-separated
    /// family names or dated slugs. Absent = inherit.
    pub server_tools: Option<String>,
    /// Remote MCP server declarations (F1, apex-ayl.115, BETA shape),
    /// array-of-tables row value. Absent = inherit.
    pub mcp_servers: Option<Vec<McpServerDecl>>,
    /// Names an `mcp_servers` entry; pairs with the "mcp_toolset" member
    /// (F1, apex-ayl.115). Absent = inherit.
    pub mcp_toolset_server: Option<String>,
}
impl ConfigModelOverride {
    pub(crate) fn apply(
        &self,
        key: &str,
        base: Option<ModelEntry>,
        endpoints: &EndpointsConfig,
    ) -> ModelEntry {
        // CATALOG-HYDRATE-1 (apex-93d): row-vs-live-feed ceiling sanity.
        // The operator row is authority — a row above the live feed's
        // reported ceiling is unsafe (e.g. a compaction budget beyond the
        // provider's input window) and gets a warn, never a clamp or a
        // failure. Below-ceiling rows are intentional tight (cost posture)
        // and stay silent; an absent feed ceiling is unjudgeable, also
        // silent.
        // The feed ceilings are read before `base` is consumed below.
        let feed_input_ceiling = base
            .as_ref()
            .and_then(|base| base.info.feed_max_input_tokens);
        let feed_output_ceiling = base
            .as_ref()
            .and_then(|base| base.info.feed_max_output_tokens);
        let mut entry = base.unwrap_or_else(|| ModelEntry::fallback(key, endpoints));
        if let Some(row_context_window) = self.context_window
            && let Some(feed_ceiling) = feed_input_ceiling
            && row_context_window > feed_ceiling
        {
            tracing::warn!(
                model_key = %key,
                row_context_window,
                feed_max_input_tokens = feed_ceiling,
                "config row context_window exceeds the live feed max_input_tokens ceiling; operator row kept (no clamp)"
            );
        }
        if let Some(row_max_completion_tokens) = self.max_completion_tokens
            && let Some(feed_ceiling) = feed_output_ceiling
            && u64::from(row_max_completion_tokens) > feed_ceiling
        {
            tracing::warn!(
                model_key = %key,
                row_max_completion_tokens,
                feed_max_output_tokens = feed_ceiling,
                "config row max_completion_tokens exceeds the live feed max_output_tokens ceiling; operator row kept (no clamp)"
            );
        }
        if let Some(ref v) = self.model {
            entry.info.model = v.clone();
        }
        if self.model_family.is_some() {
            entry.info.model_family.clone_from(&self.model_family);
        }
        if self.strict_responses_input {
            entry.info.strict_responses_input = true;
        }
        if let Some(v) = self.supports_search_tool {
            entry.info.supports_search_tool = v;
        }
        if let Some(variants) = &self.tool_search_variants {
            entry.info.tool_search_variants = Some(variants.clone());
        }
        if let Some(ref v) = self.deferred_tools {
            entry.info.deferred_tools = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        entry.info.provider = self.provider.clone();
        if let Some(wire) = &self.wire_capabilities {
            let ceiling = entry
                .info
                .wire_capabilities
                .as_ref()
                .and_then(|w| w.max_output_tokens);
            let mut wire = wire.clone();
            wire.max_output_tokens = ceiling;
            entry.info.wire_capabilities = Some(wire);
        }
        if let Some(ref v) = self.base_url {
            entry.info.base_url = v.clone();
            if self.api_base_url.is_none() {
                entry.api_base_url = None;
            }
        }
        if self.mtls_cert_dir.is_some() {
            entry.mtls_cert_dir.clone_from(&self.mtls_cert_dir);
        }
        if self.name.is_some() {
            entry.info.name.clone_from(&self.name);
        }
        if self.description.is_some() {
            entry.info.description.clone_from(&self.description);
        }
        if let Some(notice) = &self.notice {
            entry.info.notice = notice.clone().normalized();
        }
        if self.max_completion_tokens.is_some() {
            entry.info.max_completion_tokens = self.max_completion_tokens;
        }
        if self.temperature.is_some() {
            entry.info.temperature = self.temperature;
        }
        if self.top_p.is_some() {
            entry.info.top_p = self.top_p;
        }
        if let Some(ref v) = self.api_backend {
            entry.info.api_backend = v.clone();
        }
        let policy_mode = self
            .wire_capabilities
            .as_ref()
            .map(|w| w.tool_search)
            .filter(|_| self.supports_search_tool.is_none());
        if let Some(mode) = self.tool_search.or(policy_mode) {
            entry.info.tool_search = mode;
            entry.info.supports_search_tool =
                mode.legacy_admission_bit(entry.info.api_backend.clone());
        } else if self.supports_search_tool.is_some() || self.api_backend.is_some() {
            entry.info.tool_search = ToolSearchMode::from_legacy_flag(
                entry.info.supports_search_tool,
                entry.info.api_backend.clone(),
            );
        }
        if let Some(v) = self.auth_scheme {
            entry.info.auth_scheme = v;
        } else if entry.info.api_backend == ApiBackend::Messages
            && (self.base_url.is_some()
                || (self.api_backend.is_some() && entry.info.auth_scheme == AuthScheme::Bearer))
        {
            entry.info.auth_scheme =
                default_auth_scheme(&entry.info.api_backend, &entry.info.base_url);
        }
        if let Some(v) = self.multi_agent_v2 {
            entry.info.multi_agent_v2 = Some(v);
        }
        if !self.extra_headers.is_empty() {
            entry.info.extra_headers = self.extra_headers.clone();
        }
        if !self.query_params.is_empty() {
            entry.info.query_params = self.query_params.clone();
        }
        if !self.env_http_headers.is_empty() {
            entry.info.env_http_headers = self.env_http_headers.clone();
        }
        let scalar = self.context_window.and_then(NonZeroU64::new);
        let windows = match self
            .context_windows
            .as_deref()
            .filter(|listed| !listed.is_empty())
        {
            Some(listed) => context_window_choices(scalar, listed),
            None => {
                scalar.and_then(|cw| context_window_choices(Some(cw), &entry.info.context_windows))
            }
        };
        if let Some((cw, choices)) = windows {
            entry.info.context_window = cw;
            entry.info.context_windows = choices;
        }
        if self.max_request_bytes.is_some() {
            entry.info.max_request_bytes = self.max_request_bytes;
        }
        if let Some(v) = self.use_concise {
            entry.info.use_concise = v;
        }
        if let Some(ref at) = self.agent_type {
            entry.info.agent_type.clone_from(at);
        }
        if self.inference_idle_timeout_secs.is_some() {
            entry.info.inference_idle_timeout_secs = self.inference_idle_timeout_secs;
        }
        if self.max_retries.is_some() {
            entry.info.max_retries = self.max_retries;
        }
        if self.rate_limit_retry_threshold.is_some() {
            entry.info.rate_limit_retry_threshold = self.rate_limit_retry_threshold;
        }
        if self.subagent_rate_limit_max_attempts.is_some() {
            entry.info.subagent_rate_limit_max_attempts = self.subagent_rate_limit_max_attempts;
        }
        if let Some(v) = self.hidden {
            entry.info.hidden = v;
        }
        if let Some(v) = self.supported_in_api {
            entry.info.supported_in_api = v;
        }
        if self.reasoning_effort.is_some() {
            entry.info.reasoning_effort = self.reasoning_effort;
        }
        if let Some(v) = self.supports_reasoning_effort {
            entry.info.supports_reasoning_effort = v;
        } else if !entry.info.supports_reasoning_effort
            && matches!(
                entry.info.api_backend,
                ApiBackend::Messages | ApiBackend::GenerateContent | ApiBackend::Interactions
            )
        {
            entry.info.supports_reasoning_effort = true;
        }
        if !self.reasoning_efforts.is_empty() {
            entry.info.reasoning_efforts = self.reasoning_efforts.clone();
            entry.info.reasoning_effort_server_default = false;
        }
        if let Some(v) = self.supports_backend_search.or_else(|| {
            self.wire_capabilities
                .as_ref()
                .map(|w| w.hosted_tools.backend_search)
        }) {
            entry.info.supports_backend_search = v;
        }
        if let Some(v) = self.normalize_content_types {
            entry.info.normalize_content_types = v;
        }
        if self.compactions_remaining.is_some() {
            entry.info.compactions_remaining = self.compactions_remaining;
        }
        if self.compaction_at_tokens.is_some() {
            entry.info.compaction_at_tokens = self.compaction_at_tokens;
        }
        if let Some(v) = self.show_model_fingerprint {
            entry.info.show_model_fingerprint = v;
        }
        if self.stream_tool_calls.is_some() {
            entry.info.stream_tool_calls = self.stream_tool_calls;
        }
        if self.cache_ttl.is_some() {
            entry.info.cache_ttl = self.cache_ttl.clone();
        }
        if self.thinking_replay.is_some() {
            entry.info.thinking_replay = self.thinking_replay.clone();
        }
        if self.top_k.is_some() {
            entry.info.top_k = self.top_k;
        }
        if self.stop_sequences.is_some() {
            entry.info.stop_sequences = self.stop_sequences.clone();
        }
        if self.disable_parallel_tool_use.is_some() {
            entry.info.disable_parallel_tool_use = self.disable_parallel_tool_use;
        }
        if self.tools_cache_breakpoint.is_some() {
            entry.info.tools_cache_breakpoint = self.tools_cache_breakpoint.clone();
        }
        if self.server_tools.is_some() {
            entry.info.server_tools = self.server_tools.clone();
        }
        if self.mcp_servers.is_some() {
            entry.info.mcp_servers = self.mcp_servers.clone();
        }
        if self.mcp_toolset_server.is_some() {
            entry.info.mcp_toolset_server = self.mcp_toolset_server.clone();
        }
        if self.reasoning_summary.is_some() {
            entry.info.reasoning_summary = self.reasoning_summary;
        }
        // A helper selects its own auth group. Never inherit a fallback
        // credential from a catalog row or endpoint default for this route.
        if self.api_key.is_some() || self.auth_provider.is_some() {
            entry.api_key.clone_from(&self.api_key);
        }
        if self.env_key.is_some() || self.auth_provider.is_some() {
            entry.env_key.clone_from(&self.env_key);
        }
        if let Some(ref name) = self.auth_provider {
            entry.auth_provider = Some(xai_grok_login::AuthProviderRef::unresolved(name.clone()));
        }
        if self.api_base_url.is_some() {
            entry.api_base_url.clone_from(&self.api_base_url);
        }
        if self.supported_in_api.is_none()
            && (self.api_key.is_some() || self.env_key.is_some() || self.auth_provider.is_some())
        {
            entry.info.supported_in_api = true;
        }
        entry
    }
}
/// Shared model metadata: the common fields across all model sources.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    #[serde(skip)]
    pub provider: xai_grok_shell_base::provider::ProviderSelection,
    /// Stable unique identifier for this catalog entry.
    /// Falls back to `model` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The routing slug sent in API requests.
    pub model: String,
    /// Provider family that mints this model's conversation items (e.g. "xai"); `None` means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_family: Option<xai_grok_sampling_types::ModelFamily>,
    /// Per-model native (v2) multi-agent gate (MA-3, spec Q1.2); `None` = dark.
    /// The gate formula ANDs this row with the `multi_agent_v2` feature and
    /// the subagents-enabled disjunct (single enablement point, MA-3 Q1.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_agent_v2: Option<bool>,
    /// True when the target backend enforces the strict OpenAI/Azure
    /// Responses input schema; gates the REPLAY-1 reasoning-item input
    /// projection in the sampler transport seam.
    #[serde(default)]
    pub strict_responses_input: bool,
    /// Native hosted tool discovery (S3a): the resolved row advertises the
    /// model-side `tool_search` contract; the capability gate (T4) reads
    /// this through the existing config plumbing. Default false (off).
    #[serde(default)]
    pub supports_search_tool: bool,
    /// Resolved tool search mode. [`ToolSearchMode::Off`] on the baked grok rows.
    #[serde(default)]
    pub tool_search: ToolSearchMode,
    /// Ordered native Messages search variants; absent defaults to BM25.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_search_variants: Option<xai_grok_sampling_types::ToolSearchVariants>,
    /// Native hosted tool discovery (S3a): the operator's per-row list of tool
    /// NAMES to withhold (`defer_loading: true`) on the admitted route. Empty
    /// withholds nothing, so an unmarked row stays byte-identical to the
    /// pre-surface wire. Only a `[model.<id>]` override sets it; baked rows
    /// ship empty (deferral is probe-evidence driven, never a bundled default).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_tools: Vec<String>,
    /// Protocol capabilities. Routes can restrict these at binding time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_capabilities: Option<xai_grok_sampling_types::WireCapabilities>,
    /// The base URL of the model (session endpoint). e.g. "https://cli-chat-proxy.grok.com/v1"
    pub base_url: String,
    /// Human-readable name of the model.
    /// Honored by both the picker (`/model`) and `/session-info`: when set, that's the label shown to users in either consumer.
    pub name: Option<String>,
    pub description: Option<String>,
    /// Message clients show while this model is selected; sent as ACP `_meta.notice`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<ModelNotice>,
    pub max_completion_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub api_backend: ApiBackend,
    pub auth_scheme: AuthScheme,
    pub extra_headers: IndexMap<String, String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub query_params: IndexMap<String, String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub env_http_headers: IndexMap<String, String>,
    pub context_window: NonZeroU64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_windows: Vec<NonZeroU64>,
    /// CATALOG-HYDRATE-1 (apex-93d): raw feed ceilings preserved through
    /// `ModelInfo::from_config` (from the fetch-side `ModelEntryConfig`)
    /// and the `models_cache.json` round-trip, so resolution can
    /// distinguish feed-value vs config-row vs default after the
    /// fetch-time fold. `None` = the feed reported no value for this row.
    /// Provenance only — see [`ModelEntryConfig::feed_max_input_tokens`] /
    /// [`ModelEntryConfig::feed_max_output_tokens`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_max_input_tokens: Option<u64>,
    /// See [`ModelEntryConfig::feed_max_output_tokens`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_max_output_tokens: Option<u64>,
    /// Valid explicit backend from the live feed, before default folding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_api_backend: Option<ApiBackend>,
    /// Explicit `strict_responses_input` from the live feed; `None` = the row
    /// omitted it, so the merge donates or infers it (np-fix-strict-infer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_strict_responses_input: Option<bool>,
    /// Explicit request-body cap only; `sampling_config_for_model` applies the `api_backend` default so the catalog never persists it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_bytes: Option<NonZeroU64>,
    /// Per-model auto-compact threshold (0-100).
    /// `None` defers to the global / default tiers in `resolve_auto_compact_threshold_percent`.
    pub auto_compact_threshold_percent: Option<u8>,
    /// Per-model system-prompt identity (not UI picker `name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_label: Option<String>,
    /// When true, this model uses concise mode (compact system prompt, concise tool output, concise user message prefix, reduced toolset).
    pub use_concise: bool,
    /// Always has a value; defaults to `"grok-build-plan"` when the server or user config doesn't specify one.
    #[serde(default = "default_agent_type")]
    pub agent_type: String,
    /// Per-chunk idle timeout for inference streaming (see `ModelEntryConfig`).
    pub inference_idle_timeout_secs: Option<u64>,
    pub max_retries: Option<u32>,
    /// Total-attempt ceiling for rate-limited requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_retry_threshold: Option<u32>,
    pub subagent_rate_limit_max_attempts: Option<u32>,
    /// Never show in picker (any auth). See also `supported_in_api`.
    pub hidden: bool,
    /// May the user select this model for normal chat?
    /// Derived from `allowed_models` in `resolve_model_catalog`; never persisted.
    #[serde(skip_serializing, default = "default_true")]
    pub user_selectable: bool,
    /// When false, only OAuth users see this in the picker.
    #[serde(default = "default_true")]
    pub supported_in_api: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    /// When true, the UI shows effort controls for this model.
    pub supports_reasoning_effort: bool,
    /// Per-model reasoning-effort menu (source of truth); legacy fields derived from it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<ReasoningEffortOption>,
    /// The menu came without a default; leave `reasoning_effort` unset so the request omits it and the server applies its own.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reasoning_effort_server_default: bool,
    /// The id to send for each effort, empty unless the backend spells the effort into the model id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<ModelVariant>,
    pub supports_backend_search: bool,
    /// apex-ayl.77 E2 ruling R-B — the BINDING row key (`[model.<id>]` /
    /// catalog row). Named opt-in to rewrite `input_text`/`output_text`
    /// content parts to `"text"` for a Responses shim that rejects the
    /// native part types. Absent/false = spec parts on the wire, whatever
    /// the row's `model_family`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub normalize_content_types: bool,
    /// Per-model config for the `x-compactions-remaining` header; `None` disables it.
    pub compactions_remaining: Option<CompactionsRemaining>,
    /// Per-model config for the `x-compaction-at` header; `None` disables it.
    pub compaction_at_tokens: Option<CompactionAtTokens>,
    pub show_model_fingerprint: bool,
    /// When `Some(true)`, the sampler injects `stream_tool_calls: true`
    pub stream_tool_calls: Option<bool>,
    /// Responses API `reasoning.summary` override; `None` keeps the request builder's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_summary: Option<ReasoningSummary>,
    /// Per-model Layer-3 LazinessDetector configuration. Defaults to the all-disabled state.
    /// The feature is per-model opt-in, with a second-step `max_nudges_per_session > 0` opt-in for actually injecting nudges.
    /// See [`LazinessDetectorPerModelConfig`].
    #[serde(default)]
    pub laziness_detector: LazinessDetectorPerModelConfig,
    /// Messages-wire stable-head cache retention tier ("5m" or "1h");
    /// `None` = the wire default 5m.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<String>,
    /// Older-assistant thinking replay policy (MSGW-THINKREPLAY-1,
    /// apex-ayl.108.1); `None` = all-older cap-aware verbatim replay,
    /// `"off"` = the legacy one-request strip (xli S-031 parity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_replay: Option<String>,
    /// Top-k sampling (docs GA L3060); `None` = absent on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    /// Custom stop strings (docs GA L1246), comma-separated; split +
    /// trimmed in `sampling_config_for_model` (empty → `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<String>,
    /// Disable parallel tool use (F5, apex-ayl.114); `None` = absent on the
    /// wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_parallel_tool_use: Option<bool>,
    /// Per-tool cache breakpoint (F5, apex-ayl.114); PLURAL row key
    /// `tools_cache_breakpoint` (`off` | `last`), resolved to
    /// `Option<ToolCacheBreakpoint>` in `sampling_config_for_model`
    /// (`off`/absent ⇒ `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_cache_breakpoint: Option<String>,
    /// Server-tool member selection (F1, apex-ayl.115): the RAW
    /// comma-separated family/dated-slug string (scalar form); resolved
    /// to canonical dated type strings in `sampling_config_for_model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_tools: Option<String>,
    /// Remote MCP server declarations (F1, apex-ayl.115, BETA shape): the
    /// raw ST decl form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<McpServerDecl>>,
    /// Names an `mcp_servers` entry; pairs with the "mcp_toolset" member
    /// (F1, apex-ayl.115).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_toolset_server: Option<String>,
}
impl Default for ModelInfo {
    /// [`Self::fallback`] with an empty slug, so construction sites (tests especially) can use `..Default::default()`
    /// and new fields don't ripple through every literal.
    fn default() -> Self {
        Self::fallback("")
    }
}

fn default_auth_scheme(backend: &ApiBackend, base_url: &str) -> AuthScheme {
    if *backend == ApiBackend::Messages
        && url::Url::parse(base_url)
            .is_ok_and(|url| url.scheme() == "https" && url.host_str() == Some("api.anthropic.com"))
    {
        AuthScheme::XApiKey
    } else {
        AuthScheme::Bearer
    }
}

impl ModelInfo {
    /// Minimal fallback descriptor for an unknown model slug.
    /// Used when a configured model ID isn't found in presets or remote models.
    pub fn fallback(slug: &str) -> Self {
        ModelInfo {
            provider: Default::default(),
            user_selectable: true,
            id: None,
            model: slug.to_owned(),
            model_family: None,
            multi_agent_v2: None,
            strict_responses_input: false,
            supports_search_tool: false,
            tool_search: ToolSearchMode::Off,
            tool_search_variants: None,
            deferred_tools: Vec::new(),
            wire_capabilities: None,
            base_url: String::new(),
            name: None,
            description: None,
            notice: None,
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            api_backend: ApiBackend::default(),
            auth_scheme: Default::default(),
            extra_headers: IndexMap::new(),
            query_params: IndexMap::new(),
            env_http_headers: IndexMap::new(),
            context_window: NonZeroU64::new(200_000).unwrap(),
            feed_max_input_tokens: None,
            feed_max_output_tokens: None,
            feed_api_backend: None,
            feed_strict_responses_input: None,
            context_windows: Vec::new(),
            max_request_bytes: None,
            auto_compact_threshold_percent: None,
            system_prompt_label: None,
            use_concise: false,
            agent_type: default_agent_type(),
            inference_idle_timeout_secs: None,
            max_retries: None,
            rate_limit_retry_threshold: None,
            subagent_rate_limit_max_attempts: None,
            hidden: false,
            supported_in_api: true,
            reasoning_effort: None,
            supports_reasoning_effort: false,
            reasoning_efforts: Vec::new(),
            reasoning_effort_server_default: false,
            variants: Vec::new(),
            supports_backend_search: false,
            normalize_content_types: false,
            compactions_remaining: None,
            compaction_at_tokens: None,
            show_model_fingerprint: false,
            stream_tool_calls: None,
            reasoning_summary: None,
            laziness_detector: LazinessDetectorPerModelConfig::default(),
            cache_ttl: None,
            thinking_replay: None,
            top_k: None,
            stop_sequences: None,
            disable_parallel_tool_use: None,
            tools_cache_breakpoint: None,
            server_tools: None,
            mcp_servers: None,
            mcp_toolset_server: None,
        }
    }
    pub(crate) fn from_config(entry: &ModelEntryConfig) -> Self {
        ModelInfo {
            provider: Default::default(),
            user_selectable: true,
            id: entry.id.clone(),
            model: entry.model.clone(),
            model_family: entry.model_family,
            multi_agent_v2: entry.multi_agent_v2.clone(),
            strict_responses_input: entry.strict_responses_input,
            supports_search_tool: entry.supports_search_tool,
            tool_search: entry.tool_search,
            tool_search_variants: entry.tool_search_variants.clone(),
            deferred_tools: Vec::new(),
            wire_capabilities: entry.wire_capabilities.clone(),
            base_url: entry.base_url.clone(),
            name: entry.name.clone(),
            description: entry.description.clone(),
            notice: entry.notice.clone(),
            max_completion_tokens: entry.max_completion_tokens,
            temperature: entry.temperature,
            top_p: entry.top_p,
            api_backend: entry.api_backend.clone(),
            auth_scheme: entry
                .auth_scheme
                .unwrap_or_else(|| default_auth_scheme(&entry.api_backend, &entry.base_url)),
            extra_headers: entry.extra_headers.clone(),
            query_params: IndexMap::new(),
            env_http_headers: IndexMap::new(),
            context_window: entry.context_window,
            feed_max_input_tokens: entry.feed_max_input_tokens,
            feed_max_output_tokens: entry.feed_max_output_tokens,
            feed_api_backend: entry.feed_api_backend.clone(),
            feed_strict_responses_input: entry.feed_strict_responses_input,
            context_windows: entry.context_windows.clone(),
            max_request_bytes: entry.max_request_bytes,
            auto_compact_threshold_percent: entry.auto_compact_threshold_percent,
            system_prompt_label: entry.system_prompt_label.clone(),
            use_concise: entry.use_concise,
            agent_type: entry.agent_type.clone(),
            inference_idle_timeout_secs: entry.inference_idle_timeout_secs,
            max_retries: entry.max_retries,
            rate_limit_retry_threshold: entry.rate_limit_retry_threshold,
            subagent_rate_limit_max_attempts: entry.subagent_rate_limit_max_attempts,
            hidden: entry.hidden,
            supported_in_api: entry.supported_in_api,
            reasoning_effort: entry.reasoning_effort,
            supports_reasoning_effort: entry.supports_reasoning_effort,
            reasoning_efforts: entry.reasoning_efforts.clone(),
            reasoning_effort_server_default: entry.reasoning_effort_server_default,
            variants: entry.variants.clone(),
            supports_backend_search: entry.supports_backend_search,
            normalize_content_types: entry.normalize_content_types,
            compactions_remaining: entry.compactions_remaining,
            compaction_at_tokens: entry.compaction_at_tokens,
            show_model_fingerprint: entry.show_model_fingerprint,
            stream_tool_calls: entry.stream_tool_calls,
            reasoning_summary: entry.reasoning_summary,
            laziness_detector: entry.laziness_detector.clone(),
            cache_ttl: entry.cache_ttl.clone(),
            thinking_replay: entry.thinking_replay.clone(),
            top_k: entry.top_k,
            stop_sequences: entry.stop_sequences.clone(),
            disable_parallel_tool_use: entry.disable_parallel_tool_use,
            tools_cache_breakpoint: entry.tools_cache_breakpoint.clone(),
            server_tools: entry.server_tools.clone(),
            mcp_servers: entry.mcp_servers.clone(),
            mcp_toolset_server: entry.mcp_toolset_server.clone(),
        }
    }
    /// Whether `id` is one of the ids this model sends: its own, or the one it uses at some effort.
    pub(crate) fn has_model_id(&self, id: &str) -> bool {
        self.model == id || self.variants.iter().any(|variant| variant.model_id == id)
    }
    /// Whether `window` is this model's default window or an entry in its menu.
    pub(crate) fn supports_context_window(&self, window: NonZeroU64) -> bool {
        self.context_window == window || self.context_windows.contains(&window)
    }
    /// The id to send at this effort.
    ///
    /// Every variant must name an effort this model offers and a non-empty id, or it routes to something nobody can select.
    pub(crate) fn model_at(&self, effort: ReasoningEffort) -> &str {
        debug_assert!(
            self.variants.iter().all(|variant| {
                !variant.model_id.is_empty()
                    && (self.reasoning_efforts.is_empty()
                        || self
                            .reasoning_efforts
                            .iter()
                            .any(|option| option.value == variant.effort))
            }),
            "model {} has a variant with an empty id or an effort its menu does not offer",
            self.model
        );
        self.variants
            .iter()
            .find(|variant| variant.effort == effort)
            .map_or(self.model.as_str(), |variant| variant.model_id.as_str())
    }
    /// Derive the legacy effort gate/default from `reasoning_efforts`. The shell's internal reads (support gate, wire default, session modes) then treat a menu-only model as supported.
    /// The single derive site; `to_acp_model_info` then just reads these fields. Idempotent (the remote path already sets them); the empty-list path leaves both legacy fields untouched.
    fn derive_reasoning_effort_fields(&mut self) {
        if self.reasoning_efforts.is_empty() {
            return;
        }
        self.supports_reasoning_effort = true;
        if self.reasoning_effort.is_none() {
            let first = if self.reasoning_effort_server_default {
                None
            } else {
                self.reasoning_efforts.first()
            };
            self.reasoning_effort = self
                .reasoning_efforts
                .iter()
                .find(|opt| opt.default)
                .or(first)
                .map(|opt| opt.value);
        }
    }
    /// Whether this model appears in the picker for the given auth mode.
    /// | `hidden` | `supported_in_api` | OAuth user | API-key user | |----------|--------------------|------------|--------------| | true | _ | hidden | hidden | | false | true | visible | visible | | false | false | visible | **hidden** |
    pub(crate) fn visible_for_auth(&self, is_session_auth: bool) -> bool {
        !self.hidden && (is_session_auth || self.supported_in_api)
    }
    /// One rule for the model list, explicit task-model admission, and the task-model presentation.
    pub(crate) fn is_picker_eligible(&self, is_session_auth: bool) -> bool {
        self.user_selectable && self.visible_for_auth(is_session_auth)
    }
}
/// Flat struct so credential and endpoint fields coexist after deep-merge.
/// Routing reads fields, not provenance.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ModelEntry {
    pub info: ModelInfo,
    /// Local mTLS client identity directory selected with an explicit model-level `base_url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtls_cert_dir: Option<PathBuf>,
    pub api_key: Option<String>,
    pub env_key: Option<EnvKeys>,
    /// Named credential helper (`[model.<id>] auth_provider = "<name>"`), resolved against `[auth_provider.<name>]` by `resolve_model_list`.
    /// Config-file models only: the built-in catalog never carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_provider: Option<xai_grok_login::AuthProviderRef>,
    /// When set, `base_url` is used for session auth, `api_base_url` for API-key auth.
    pub api_base_url: Option<String>,
}
impl ModelEntry {
    /// Minimal fallback entry for an unknown model slug.
    pub fn fallback(slug: &str, endpoints: &EndpointsConfig) -> Self {
        let mut info = ModelInfo::fallback(slug);
        info.base_url = endpoints.resolve_inference_base_url();
        // `ModelInfo::fallback` hardcodes a 200k placeholder, not `DEFAULT_CONTEXT_WINDOW`,
        // so the "still at built-in default" fill below would never catch it; apply the
        // endpoint default unconditionally when present (the placeholder is a stand-in).
        if let Some(context_window) = endpoints.default_context_window.and_then(NonZeroU64::new) {
            info.context_window = context_window;
        }
        let mut entry = Self {
            info,
            mtls_cert_dir: None,
            api_key: None,
            env_key: None,
            auth_provider: None,
            api_base_url: None,
        };
        fill_from_endpoint_defaults(&mut entry, endpoints);
        entry
    }
    pub fn info(&self) -> &ModelInfo {
        &self.info
    }
    pub(crate) fn from_config_entry(entry: &ModelEntryConfig) -> Self {
        Self {
            info: ModelInfo::from_config(entry),
            mtls_cert_dir: None,
            api_key: entry.api_key.clone(),
            env_key: entry.env_key.clone(),
            auth_provider: None,
            api_base_url: entry.api_base_url.clone(),
        }
    }
    /// Non-empty `api_key`, else first non-empty resolved `env_key`.
    /// `None` falls through to the session / global key.
    /// Static only: never consults auth-provider tokens.
    pub(crate) fn own_credential(&self) -> Option<String> {
        first_own_credential(self.api_key.as_deref(), self.env_key.as_ref())
    }
    /// The provider governing this model's bearer: `None` when a static `api_key`/`env_key` resolves.
    /// The turn paths consult this, so a shadowed provider never runs.
    pub(crate) fn effective_auth_provider(&self) -> Option<&xai_grok_login::AuthProviderRef> {
        if self.own_credential().is_some() {
            return None;
        }
        self.auth_provider.as_ref()
    }
    /// `true` when the model has a non-empty `api_key`, an `env_key` that resolves to a non-empty value, or a named auth provider.
    /// Probes `std::env::var` at call time: result is not stable across env changes.
    /// Never executes a provider command.
    pub(crate) fn has_own_credentials(&self) -> bool {
        self.own_credential().is_some() || self.auth_provider.is_some()
    }
}
impl std::ops::Deref for ModelEntry {
    type Target = ModelInfo;
    fn deref(&self) -> &ModelInfo {
        &self.info
    }
}
fn is_false(v: &bool) -> bool {
    !v
}
fn default_true() -> bool {
    true
}
/// Codebase indexing setting for `[features] codebase_indexing`.
/// Patterns are matched against the git root when available, otherwise the cwd, which allows explicitly indexing non-git directories.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum CodebaseIndexingSetting {
    Enabled(bool),
    Patterns(Vec<String>),
}
impl Default for CodebaseIndexingSetting {
    fn default() -> Self {
        Self::Enabled(true)
    }
}
impl CodebaseIndexingSetting {
    /// Should `path` be indexed? For `Enabled(true)`, always yes (caller gates on git-root).
    /// For `Patterns`, path must match an include and not match any `!exclude`.
    pub(crate) fn should_index(&self, path: &std::path::Path) -> bool {
        match self {
            Self::Enabled(b) => *b,
            Self::Patterns(patterns) => {
                let path_str = path.to_string_lossy();
                let matches_any = |pats: &[&str]| {
                    pats.iter()
                        .any(|p| glob::Pattern::new(p).is_ok_and(|pat| pat.matches(&path_str)))
                };
                let (excludes, includes): (Vec<_>, Vec<_>) =
                    patterns.iter().partition(|p| p.starts_with('!'));
                let excludes: Vec<&str> = excludes
                    .iter()
                    .map(|p| p.strip_prefix('!').unwrap_or(p.as_str()))
                    .collect();
                let includes: Vec<&str> = includes.iter().map(|p| p.as_str()).collect();
                let included = includes.is_empty() || matches_any(&includes);
                let excluded = matches_any(&excludes);
                included && !excluded
            }
        }
    }
}
/// Optional role pair that drops a malformed value to `None` (with a warn) instead of failing the whole config parse.
/// One typo must not wipe the config. Mirrors the remote tolerance in `util::config::remote`.
fn de_tolerant_goal_role_model<'de, D>(
    deserializer: D,
) -> Result<Option<crate::util::config::GoalRoleModel>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<toml::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|v| {
        v.try_into()
            .map_err(|e| tracing::warn!(error = %e, "[goal] role model: dropped malformed value"))
            .ok()
    }))
}
/// Skeptic pool variant of [`de_tolerant_goal_role_model`]: a non-array yields an empty pool.
/// Malformed entries are dropped, survivor order preserved (the skeptic round-robin depends on it).
fn de_tolerant_goal_role_models<'de, D>(
    deserializer: D,
) -> Result<Vec<crate::util::config::GoalRoleModel>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<toml::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(toml::Value::Array(arr)) => arr
            .into_iter()
            .filter_map(|v| {
                v.try_into()
                    .map_err(|e| {
                        tracing::warn!(error = %e, "[goal] skeptic model: dropped malformed entry");
                    })
                    .ok()
            })
            .collect(),
        _ => Vec::new(),
    })
}
/// `[goal]` section: the canonical home for `/goal` configuration.
/// Field names mirror the remote `goal_*` keys with the prefix dropped, so config and remote stay 1:1.
/// Per-key precedence is env > this config > remote > default.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct GoalConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planner_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub use_current_model_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier_max_runs: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strategist_every: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reverify_after: Option<u32>,
    #[serde(
        default,
        deserialize_with = "de_tolerant_goal_role_model",
        skip_serializing_if = "Option::is_none"
    )]
    pub planner_model: Option<crate::util::config::GoalRoleModel>,
    #[serde(
        default,
        deserialize_with = "de_tolerant_goal_role_model",
        skip_serializing_if = "Option::is_none"
    )]
    pub strategist_model: Option<crate::util::config::GoalRoleModel>,
    #[serde(
        default,
        deserialize_with = "de_tolerant_goal_role_models",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub skeptic_models: Vec<crate::util::config::GoalRoleModel>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct WorkflowsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}
/// `[auto_mode]` section: server-side configuration for Auto permission mode. ONE struct serves both the local `[auto_mode]` TOML table and the remote settings `auto_mode` JSON object, so the two stay 1:1.
/// The remote object is coerced via `serde_json::from_value`. All fields are plain scalars/enums, so they deserialize cleanly from both formats (no custom tolerant deser needed). Unset fields stay `None` here.
/// The wire fn applies the built-in defaults once auto mode is enabled (current model, `low` effort if the model supports it, `just_command` prompt). Precedence: local config > remote > those built-in defaults.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct AutoModeConfig {
    /// The Auto-mode gate.
    /// Lowest-precedence layer of the gate chain (env and local `[auto_mode] enabled` config win over this remote value).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// How much context the classifier prompt includes.
    /// `None` means the wire fn's built-in default (`just_command`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_type: Option<xai_grok_workspace::permission::ClassifierPromptType>,
    /// Routing slug for a dedicated classifier model.
    /// `None` inherits the session model.
    /// Resolved via `resolve_aux_model_sampling_config`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier_model: Option<String>,
    /// Classifier side-query duration in milliseconds; resolved with bounded defaults.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classify_timeout_ms: Option<u64>,
    /// Classifier reasoning effort. Applies on BOTH the routed-model path and the inherited session-model path.
    /// `None` means the wire fn's built-in default (`low` if the effective model supports reasoning effort, else unset).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
}
/// Rollout timing overrides for OpenAI Responses WebSocket v2 (`[responses_ws]`).
/// Transport activation is gated separately by `[features] responses_websocket_v2` (default off).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct ResponsesWsRolloutConfig {
    /// Opt-in `generate=false` prewarm before Turn 1 (default `false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prewarm_enabled: Option<bool>,
    /// WebSocket connect + handshake timeout in milliseconds (default `15_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout_ms: Option<u64>,
    /// Turn 1 connect wait budget before falling back to HTTP SSE (default `1_500`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_connect_wait_ms: Option<u64>,
    /// Idle socket close timeout between turns in milliseconds (default `180_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_close_ms: Option<u64>,
    /// Idle socket close timeout while waiting on local tools in milliseconds (default `600_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_wait_idle_close_ms: Option<u64>,
    /// Keepalive ping interval during active turns or tool waits in milliseconds (default `30_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ping_interval_ms: Option<u64>,
    /// Pre-output transport failure ceiling before disabling WS for the session (default `2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_transport_failures: Option<u32>,
    /// Maximum WS `response.create` frames per turn including warmup and reconnects (default `2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ws_creates_per_turn: Option<u32>,
}

/// Optional settings for opt-in Layer 4A agent teams (`[agent_teams]`).
/// Team activation is gated separately by `[features] agent_teams` (default off).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct AgentTeamsConfig {
    /// Communication topology mode: `"hub_and_spoke"` (default) or `"peer_mesh"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology_mode: Option<String>,
    /// Maximum resident team workers per root session before LRU disk-park (default `4`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_resident_workers: Option<usize>,
    /// Minimum non-zero `wait_agent` timeout in milliseconds (default `10_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_wait_timeout_ms: Option<u64>,
    /// Maximum `wait_agent` timeout in milliseconds (default `3_600_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wait_timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct Features {
    /// when set, the agent may ask permission for tool executions
    #[serde(default)]
    pub support_permission: bool,
    /// `None` defers to remote settings / default (off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TelemetryMode>,
    /// Codebase graph indexing for go-to-definition/references.
    /// Accepts: true | false | ["glob", "!negative-glob", ...]
    /// Default: true (index any git repo). Patterns can explicitly match non-git directories.
    #[serde(default)]
    pub codebase_indexing: CodebaseIndexingSetting,
    /// Show a blocking warning when Grok starts outside a Git repository. Default: false. Used as the local fallback when the `non_git_warning` remote settings flag in `grok_build_settings` is absent.
    /// When the remote flag is present it takes precedence: `Some(false)` from remote settings overrides `true` here.
    #[serde(default)]
    pub non_git_warning: bool,
    /// Managed config fetching (managed_config.toml and requirements.toml).
    /// `None` defers to env / default (true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_config: Option<bool>,
    /// Early-session auto-title refresh. `None` defers to `resolve_title_refresh`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_refresh: Option<bool>,
    /// `image_gen` / `/imagine`. `None` defers to env / remote / default (`true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_gen: Option<bool>,
    /// Video tools / `/imagine-video`. `None` defers to env / remote / default (`true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_gen: Option<bool>,
    /// `image_gen` Imagine model override.
    /// `None`/empty defers to remote settings (`image_gen_model_override`) / env / default (`grok-imagine-image-quality`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_gen_model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_edit_model_override: Option<String>,
    /// `summary` | `transcript` | `segments` (default).
    /// `None` defers to CLI / env (`GROK_COMPACTION_MODE`).
    /// Parsed via `CompactionMode::parse`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_mode: Option<String>,
    /// `none` | `minimal` | `balanced` | `verbose` (default).
    /// `None` defers to env (`GROK_COMPACTION_DETAIL`).
    /// The `segments` verbatim detail level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_tool_choice: Option<String>,
    /// Per-`Ready`-client transport-liveness pollers and the session-actor `StatusDispatcher`. When `true` (default), each successfully-handshaken MCP client gets a poller.
    /// The poller detects rmcp service-loop termination and pushes `x.ai/mcp/server_status` updates to the client.
    /// When `false`, neither watchers nor the dispatcher are spawned, useful as an emergency kill switch for the rollout. `None` defers to env / default (true). Not read through this struct: the live resolver re-reads the `[features]` key out-of-band from raw TOML in `util::config::resolve::mcp`. Declared so `serde_ignored` does not report it as an unrecognized key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_liveness_watchers: Option<bool>,
    /// Bounded stdio auto-restart task. When `true`, the session-actor `StatusDispatcher` reacts to `TransportClosed` / `HandshakeFailed` events on stdio MCP servers.
    /// It schedules up to 3 respawn attempts with `[1s, 4s, 16s]` backoff. HTTP / HttpAuth servers are NOT auto-restarted (their existing `reset_transport` path covers the recovery).
    /// Not read through this struct: the live resolver re-reads the `[features]` key out-of-band from raw TOML in `util::config::resolve::mcp`. Declared so `serde_ignored` does not report it as an unrecognized key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_auto_restart: Option<bool>,
    /// Transient turn-retry kill switch (`None` means on).
    /// The resolver reads raw TOML; declared only so `serde_ignored` allows the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_transient_retry: Option<bool>,
    /// Pager-side subscription to the `x.ai/mcp/server_status` push. Not read through this struct. The pager-side gate (`acp_handler::push_server_status_enabled`) uses an **env-only** OnceLock cache.
    /// The `[features]` key itself is honoured out-of-band, re-read from raw TOML in `util::config::resolve::mcp`. This field is declared so `serde_ignored` does not report the key as unrecognized.
    /// Practical consequence: setting `[features] mcp_push_server_status = false` in `~/.grok/config.toml` will NOT disable the pager's subscription on a freshly-launched process. To disable the pager subscription, set `GROK_MCP_PUSH_SERVER_STATUS=0` in the env before launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_push_server_status: Option<bool>,
    /// Whether the leader's `ConfigFileWatcher` adds the two narrow non-recursive watches for `<cwd>/` and `<cwd>/.grok/`. The only way to pick up a project-config edit is then the user-triggered refresh button.
    /// The watches are **always non-recursive**; the name follows the convention for the rollout-gate flag. The name is a documented misnomer: it gates the existence of the **cwd** watches, NOT their recursion mode.
    /// Not read through this struct: the live resolver re-reads the `[features]` key out-of-band from raw TOML in `util::config::resolve::mcp`. Declared so `serde_ignored` does not report it as an unrecognized key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_recursive_config_watch: Option<bool>,
    /// Every remaining `[features]` key, typed.
    /// Private: a registry key must be read through [`Config::feature`], which resolves the other tiers too.
    #[serde(flatten)]
    entries: FeatureEntries,
}
/// The `[features]` entries no field claims. Those are the registry rows, the keys the raw-layer resolvers read, and whatever a typo or a later release leaves behind.
/// Typing them here is what checks a key before anyone thinks to list it, which is the whole point. A quoted `remote_fetch` once read as absent and left an egress gate open.
/// Deserialized by hand for two reasons serde cannot cover. First, to name the key, which serde's message for a bad map value omits. Second, to fail only on a value that reads as a boolean. A key holding a later release's typed value is then ignored rather than fatal to a build that predates the field.
#[derive(Clone, Debug, Default)]
struct FeatureEntries {
    flags: BTreeMap<String, bool>,
    /// Keys holding neither a boolean nor a mistaken one, kept so the operator still hears about them.
    ignored: std::collections::BTreeSet<String>,
}

/// The `[features]` table is an open map of feature-name booleans (the `ignored`
/// key set is a diagnostic artifact, never serialized), so the schema is the
/// `flags` shape.
impl schemars::JsonSchema for FeatureEntries {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "FeatureEntries".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        generator.subschema_for::<BTreeMap<String, bool>>()
    }
}
impl Serialize for FeatureEntries {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.flags.serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for FeatureEntries {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntriesVisitor;
        impl<'de> serde::de::Visitor<'de> for EntriesVisitor {
            type Value = FeatureEntries;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a table of `[features]` booleans")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut flags = BTreeMap::new();
                let mut ignored = std::collections::BTreeSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    let value: toml::Value = map.next_value()?;
                    match value.as_bool() {
                        Some(flag) => {
                            flags.insert(key, flag);
                        }
                        None if reads_as_a_boolean(&value) => {
                            return Err(serde::de::Error::custom(non_boolean_feature_error(
                                &format!("features.{key}"),
                                &value,
                            )));
                        }
                        None => {
                            ignored.insert(key);
                        }
                    }
                }
                Ok(FeatureEntries { flags, ignored })
            }
        }
        deserializer.deserialize_map(EntriesVisitor)
    }
}
/// Resolved credentials for a model session.
pub(crate) struct ResolvedCredentials {
    pub route: Option<Arc<ModelBinding>>,
    pub api_backend: ApiBackend,
    pub api_key: Option<String>,
    pub base_url: String,
    pub auth_type: xai_chat_state::AuthType,
    pub auth_scheme: AuthScheme,
}
/// First usable BYOK credential: a non-empty (trimmed) api_key, else the first set, non-empty env_key value.
/// Single source of truth for has_own_credentials, resolve_credentials, and the JWT-reload path.
pub(crate) fn first_own_credential(
    api_key: Option<&str>,
    env_key: Option<&EnvKeys>,
) -> Option<String> {
    api_key
        .filter(|k| !k.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| env_key.and_then(EnvKeys::resolve_value))
}
impl ModelInfo {
    pub(crate) fn bind(&self, url: &str, method: ProviderAuth) -> Arc<ModelBinding> {
        let provider = ProviderConfig::resolve(
            &self.provider,
            url,
            self.model_family,
            method,
            self.auth_scheme,
        );
        let mut wire = self.wire_capabilities.clone().unwrap_or_default();
        if !provider.admits_lite(url) {
            wire.responses_framing = xai_grok_sampling_types::ResponsesFraming::Standard;
        }
        if self.api_backend == ApiBackend::Responses && provider.admits_openai(url) {
            if self.id.iter().chain(std::iter::once(&self.model))
                .any(|name| xai_grok_sampling_types::gpt_at_least(name, 6, 2))
            {
                wire.prompt_profile = xai_grok_sampling_types::PromptProfile::Developer;
            }
            if self.wire_capabilities.is_none() {
                wire.custom_tools = xai_grok_sampling_types::CustomTools::ResponsesCustomGrammar;
            }
        }
        wire.context_window = Some(self.context_window);
        wire.max_request_bytes = Some(
            self.max_request_bytes
                .unwrap_or_else(|| self.api_backend.default_max_request_bytes()),
        );
        let feed_cap = self
            .feed_max_output_tokens
            .and_then(|v| u32::try_from(v).ok())
            .and_then(std::num::NonZeroU32::new);
        wire.max_output_tokens = [wire.max_output_tokens, feed_cap]
            .into_iter()
            .flatten()
            .min();
        wire.tool_search = self.tool_search;
        wire.hosted_tools.backend_search = self.supports_backend_search
            && self
                .wire_capabilities
                .as_ref()
                .is_none_or(|w| w.hosted_tools.backend_search);
        wire.multi_agent.supports_subagent_headers &= provider.quirks.sends_x_grok_headers
            || provider.profile == xai_grok_config::RouteProfile::OpenAiPublicApi;
        if self.api_backend != ApiBackend::Messages {
            wire.anthropic_betas.clear();
            wire.context_management = Default::default();
        }
        Arc::new(ModelBinding {
            provider,
            helper_scope: None,
            wire_capabilities: wire,
            model_family: self.model_family,
            compression: self.provider.compression,
            strict_responses_input: self.strict_responses_input,
            normalize_content_types: self.normalize_content_types,
        })
    }
}

/// Older restored sessions have no transient policy. Resolve it once from
/// the current row and the actual captured destination.
pub(crate) fn captured_route(
    credentials: &xai_chat_state::Credentials,
    cfg: &xai_grok_sampling_types::SamplingConfig,
    models: &IndexMap<String, ModelEntry>,
) -> Arc<ModelBinding> {
    if let Some(route) = &credentials.route {
        return route.clone();
    }
    let method =
        if credentials.api_key.is_none() && !crate::util::is_xai_api_bearer_url(&cfg.base_url) {
            ProviderAuth::Anonymous
        } else if credentials.auth_type == xai_chat_state::AuthType::SessionToken {
            ProviderAuth::SessionToken
        } else {
            ProviderAuth::ApiKey
        };
    if let Some(entry) = find_model_by_id(models, &cfg.model) {
        return entry.info.bind(&cfg.base_url, method);
    }
    let mut info = ModelInfo::fallback(&cfg.model);
    info.api_backend = cfg.api_backend.clone();
    info.context_window = cfg.context_window;
    info.max_request_bytes = cfg.max_request_bytes;
    info.bind(&cfg.base_url, method)
}

fn plan_binding(model: &ModelEntry) -> Option<Arc<ModelBinding>> {
    use xai_grok_config::RouteProfile;
    let info = model.info();
    if !matches!(
        info.provider.profile,
        Some(RouteProfile::ChatGptPlan | RouteProfile::CopilotPlan)
    ) {
        return None;
    }
    let mut route = info.bind(&info.base_url, ProviderAuth::LeasedCredential);
    if route.provider.admits_openai(&info.base_url)
        && let Some(issuer) = model.effective_auth_provider()
        && issuer.permits(&info.model, &info.base_url)
    {
        Arc::make_mut(&mut route).helper_scope = issuer.scope();
    }
    Some(route)
}

/// Plans use a dedicated live resolver. Ordinary routes prefer model keys,
/// then a cached helper token, session token and finally XAI_API_KEY.
pub(crate) fn resolve_credentials(
    model: &ModelEntry,
    session_key: Option<&str>,
) -> ResolvedCredentials {
    let info = model.info();
    if let Some(route) = plan_binding(model) {
        return ResolvedCredentials {
            route: Some(route),
            api_backend: info.api_backend.clone(),
            api_key: None,
            base_url: info.base_url.clone(),
            auth_type: xai_chat_state::AuthType::ApiKey,
            auth_scheme: info.auth_scheme,
        };
    }
    let own = model.own_credential();
    let helper = model
        .auth_provider
        .as_ref()
        .filter(|provider| own.is_none() && provider.permits(&info.model, &info.base_url));
    let (api_key, base_url, auth_type) = if let Some(key) = own {
        (
            Some(key),
            info.base_url.clone(),
            xai_chat_state::AuthType::ApiKey,
        )
    } else if model.auth_provider.is_some() {
        (
            helper.and_then(|provider| provider.cached_token()),
            info.base_url.clone(),
            xai_chat_state::AuthType::ApiKey,
        )
    } else if let Some(key) = session_key
        && model.env_key.as_ref().is_none_or(EnvKeys::is_empty)
        && info
            .bind(&info.base_url, ProviderAuth::SessionToken)
            .provider
            .allows_session(&info.base_url)
        && xai_grok_login::backend::AuthBackend::may_receive_session(
            &xai_grok_login::backend::ActiveAuthBackend::default(),
            &info.base_url,
        )
    {
        (
            Some(key.to_owned()),
            info.base_url.clone(),
            xai_chat_state::AuthType::SessionToken,
        )
    } else if model.env_key.as_ref().is_none_or(EnvKeys::is_empty)
        && info
            .bind(
                model.api_base_url.as_deref().unwrap_or(&info.base_url),
                ProviderAuth::ApiKey,
            )
            .provider
            .session_token_allowed
        && let Ok(key) = crate::agent::auth_method::read_xai_api_key_env()
    {
        let url = model
            .api_base_url
            .clone()
            .unwrap_or_else(|| info.base_url.clone());
        (Some(key), url, xai_chat_state::AuthType::ApiKey)
    } else {
        if let Some(ref env_keys) = model.env_key
            && !env_keys.is_empty()
        {
            tracing::warn!(
                model = %info.model,
                env_key = %env_keys,
                "model has env_key configured but none of the environment variables are set — \
                 requests will have no API key",
            );
        }
        (
            None,
            info.base_url.clone(),
            xai_chat_state::AuthType::ApiKey,
        )
    };
    let auth_scheme = info.auth_scheme;
    tracing::debug!(
        model = %info.model,
        auth_type = ?auth_type,
        "resolved credentials"
    );
    let method = if auth_type == xai_chat_state::AuthType::SessionToken {
        ProviderAuth::SessionToken
    } else if helper.is_some() {
        ProviderAuth::ExecCommand
    } else if api_key.is_some() {
        ProviderAuth::ApiKey
    } else {
        ProviderAuth::Anonymous
    };
    let mut route = info.bind(&base_url, method);
    if let Some(provider) = helper {
        Arc::make_mut(&mut route).helper_scope = provider.scope();
    }
    ResolvedCredentials {
        route: Some(route),
        api_backend: info.api_backend.clone(),
        api_key,
        base_url,
        auth_type,
        auth_scheme,
    }
}
/// Fail-closed credential guard (spec P1 ruling 6): a model that routes to a custom
/// (non-xAI) endpoint with no resolvable credential — no per-model `api_key`/`env_key`,
/// no endpoint `default_env_key`, no auth provider — is a hard configuration error
/// naming the model and both fixes. First-party xAI routes keep the ambient
/// `XAI_API_KEY` last resort (stock behavior), never custom-endpoint models.
pub(crate) fn custom_endpoint_credential_error(model: &ModelEntry) -> Option<String> {
    if let Some(route) = plan_binding(model) {
        return route.helper_scope.is_none().then(|| format!(
            "plan model '{}' requires a verified auth_provider and its pinned HTTPS bearer endpoint",
            model.info.model
        ));
    }
    if model.own_credential().is_some()
        || model
            .auth_provider
            .as_ref()
            .is_some_and(|helper| helper.permits(&model.info.model, &model.info.base_url))
    {
        return None;
    }
    let key_url = model
        .api_base_url
        .clone()
        .unwrap_or_else(|| model.info().base_url.clone());
    if model.auth_provider.is_none()
        && model.env_key.as_ref().is_none_or(EnvKeys::is_empty)
        && model
            .info
            .bind(&key_url, ProviderAuth::ApiKey)
            .provider
            .session_token_allowed
    {
        return None;
    }
    let slug = model.info().model.clone();
    let env_hint = model
        .env_key
        .as_ref()
        .map(|keys| format!(" (env_key '{keys}' is set but none of its variables are)"))
        .unwrap_or_default();
    Some(format!(
        "model '{slug}' routes to '{key_url}' but has no API key{env_hint}: \
         set [model.{slug}] env_key or api_key, or [endpoints] default_env_key"
    ))
}
/// `disable_api_key_auth` at the credential seam: swap a first-party xAI API key for the IdP session.
/// When no session is available the request fails and forces a login.
/// BYOK (non-xAI `base_url`) is untouched; no-op when the switch is off.
pub(crate) fn enforce_disable_api_key_auth(
    creds: &mut ResolvedCredentials,
    disable_api_key_auth: bool,
    session_key: Option<&str>,
) {
    if disable_api_key_auth
        && !creds
            .route
            .as_ref()
            .is_some_and(|route| route.provider.is_leased())
        && creds.auth_type == xai_chat_state::AuthType::ApiKey
        && crate::util::is_xai_api_url(&creds.base_url)
    {
        creds.auth_type = xai_chat_state::AuthType::SessionToken;
        let allowed = creds.auth_scheme == AuthScheme::Bearer
            && crate::util::is_xai_api_bearer_url(&creds.base_url)
            && creds.route.as_ref().is_none_or(|r| {
                r.provider.session_token_allowed
                    && r.provider.matches_endpoint(&creds.base_url)
                    && !matches!(
                        r.provider.auth_method,
                        ProviderAuth::ExecCommand | ProviderAuth::Anonymous
                    )
            });
        creds.api_key = session_key.filter(|_| allowed).map(str::to_owned);
        if let Some(route) = creds.route.as_mut() {
            let binding = Arc::make_mut(route);
            binding.helper_scope = None;
            let provider = &mut binding.provider;
            provider.auth_method = if allowed {
                ProviderAuth::SessionToken
            } else {
                ProviderAuth::Anonymous
            };
            provider.quirks.sends_proxy_auth_headers = allowed
                && provider.deployment == xai_grok_shell_base::provider::Deployment::ManagedProxy;
        }
        xai_grok_telemetry::unified_log::debug(
            "auth: kill switch blocked a first-party API key at the credential seam",
            None,
            Some(serde_json::json!({
                "replaced_with_session": creds.api_key.is_some(),
                "base_url": creds.base_url,
            })),
        );
    }
}
/// Resolve credentials for an auxiliary sampling path (web search, image description) with the first-party API-key kill switch applied.
/// These paths then honor `disable_api_key_auth` exactly like the main chat path.
pub(crate) fn resolve_credentials_enforced(
    entry: &ModelEntry,
    session_key: Option<&str>,
    disable_api_key_auth: bool,
) -> ResolvedCredentials {
    let mut credentials = resolve_credentials(entry, session_key);
    enforce_disable_api_key_auth(&mut credentials, disable_api_key_auth, session_key);
    credentials
}
pub use xai_grok_telemetry::config::deployment_id_from_key;
/// Try to resolve credentials for a model by loading the effective config.
/// Returns `None` (with a warning) if config loading, parsing, or model lookup fails.
/// `session_key` should only be passed when `auth_type` is `SessionToken`; callers must guard this.
pub(crate) fn try_resolve_model_credentials(
    model_id: &str,
    session_key: Option<&str>,
) -> Option<ResolvedCredentials> {
    resolve_routed_model(model_id, session_key, None)
        .ok()
        .flatten()
        .map(|(_, credentials)| credentials)
}

/// Distinguish an absent route from an unreadable or invalid effective config.
pub(crate) fn resolve_routed_model(
    model_id: &str,
    session_key: Option<&str>,
    live: Option<&IndexMap<String, ModelEntry>>,
) -> Result<Option<(ModelEntry, ResolvedCredentials)>, ()> {
    let raw = xai_grok_config::LoadedConfig::load().map_err(|e| {
        tracing::warn!(error = %e, "config load failed for credential resolution");
    })?;
    let cfg = Config::from_loaded_config(&raw).map_err(|e| {
        tracing::warn!(error = %e, "config parse failed for credential resolution");
    })?;
    let models = resolve_model_list(&cfg, None);
    let Some(entry) = find_model_by_id(&models, model_id)
        .or_else(|| live.and_then(|rows| find_model_by_id(rows, model_id)))
    else {
        return Ok(None);
    };
    let mut credentials = resolve_credentials(entry, session_key);
    enforce_disable_api_key_auth(
        &mut credentials,
        cfg.grok_com_config.api_key_auth_disabled(),
        session_key,
    );
    Ok(Some((entry.clone(), credentials)))
}
/// Per-model auth facts (BYOK status and auth scheme) from one effective-config load, memoized by the session actor.
#[derive(Clone, Copy)]
pub(crate) struct ModelAuthFacts {
    pub byok: ModelByok,
    pub auth_scheme: AuthScheme,
}
/// Resolve `model_id` to its auth facts and auth-provider reference from one effective-config load. Both ride the same memo (see `SessionActor::model_auth_memo`).
/// A load/parse failure yields `byok = Unknown`. A model absent from this config-only
/// catalog (built with `prefetched = None`) yields `NotByok` on a first-party endpoint
/// (stock built-in session models), but `Unknown` on a custom (non-first-party) endpoint:
/// hydrated catalog entries are invisible here, and a definite `NotByok` would activate
/// the session-token refresh and overwrite the env_key credential the endpoint-default
/// fill installed (spec P1 test #6 ladder: entry env_key beats the session token).
/// An empty `model_id` (no sampling config yet) yields `Unknown`, not `NotByok`, so the gate isn't activated for an unidentified model.
pub(crate) fn resolve_model_auth_facts_and_provider(
    model_id: &str,
) -> (ModelAuthFacts, Option<xai_grok_login::AuthProviderRef>) {
    if model_id.is_empty() {
        return (
            ModelAuthFacts {
                byok: ModelByok::Unknown,
                auth_scheme: AuthScheme::default(),
            },
            None,
        );
    }
    with_resolved_model(model_id, |lookup, custom_endpoint| {
        let facts = ModelAuthFacts {
            byok: byok_from_lookup(&lookup, custom_endpoint),
            auth_scheme: match lookup {
                ModelLookup::Loaded(Some(e)) => e.info().auth_scheme,
                _ => AuthScheme::default(),
            },
        };
        let provider = match lookup {
            ModelLookup::Loaded(Some(e)) => e.effective_auth_provider().cloned(),
            _ => None,
        };
        (facts, provider)
    })
}
/// `Loaded(None)` on a custom endpoint means the model exists only in the live
/// (prefetched) catalog: its BYOK status is not knowable from config alone, so it is
/// `Unknown` — the session-token gate stays inactive against the non-first-party host,
/// preserving the endpoint-default env_key credential. First-party misses stay
/// `NotByok` (stock behavior for built-in xAI session models).
fn byok_from_lookup(lookup: &ModelLookup, custom_endpoint: bool) -> ModelByok {
    match lookup {
        ModelLookup::ConfigUnavailable => ModelByok::Unknown,
        ModelLookup::Loaded(Some(e)) if e.has_own_credentials() => ModelByok::Byok,
        ModelLookup::Loaded(None) if custom_endpoint => ModelByok::Unknown,
        ModelLookup::Loaded(_) => ModelByok::NotByok,
    }
}
enum ModelLookup<'a> {
    /// `None` if `model_id` is absent from the catalog.
    Loaded(Option<&'a ModelEntry>),
    ConfigUnavailable,
}
/// Load and parse the effective config and hand the `model_id` lookup to `f`,
/// plus whether the config routes through a custom (non-first-party) endpoint.
/// Keeps "config unavailable" distinct from "model absent" so callers can stay conservative on a transient config failure.
fn with_resolved_model<T>(model_id: &str, f: impl FnOnce(ModelLookup, bool) -> T) -> T {
    let Some(raw) = xai_grok_config::LoadedConfig::load()
        .map_err(|e| tracing::warn!(error = %e, "config load failed for model auth lookup"))
        .ok()
    else {
        return f(ModelLookup::ConfigUnavailable, false);
    };
    let Some(cfg) = Config::from_loaded_config(&raw)
        .map_err(|e| tracing::warn!(error = %e, "config parse failed for model auth lookup"))
        .ok()
    else {
        return f(ModelLookup::ConfigUnavailable, false);
    };
    let models = resolve_model_list(&cfg, None);
    f(
        ModelLookup::Loaded(find_model_by_id(&models, model_id)),
        cfg.endpoints.has_custom_endpoint(),
    )
}
/// Resolve a standalone `SamplerConfig` for an auxiliary model slug (image description, session summary, ...).
/// Resolved through the catalog so a `[model.*]` override redirects it to its own endpoint, credentials, and routing `model`.
/// On `None` the caller falls back to the active session's model.
pub(crate) fn resolve_aux_model_sampling_config(
    model_id: &str,
    models: &IndexMap<String, ModelEntry>,
    endpoints: &EndpointsConfig,
    session_key: Option<&str>,
    disable_api_key_auth: bool,
    alpha_test_key: Option<String>,
    client_version: Option<String>,
) -> Option<SamplerConfig> {
    let catalog_entry = find_model_by_id(models, model_id).cloned();
    if let Some(entry) = &catalog_entry {
        let credentials = resolve_credentials_enforced(entry, session_key, disable_api_key_auth);
        let sampler = sampling_config_for_model(
            entry,
            credentials,
            alpha_test_key.clone(),
            client_version.clone(),
            None,
            None,
        );
        if sampler.api_key.is_some() {
            return Some(sampler);
        }
        if entry.effective_auth_provider().is_some() {
            tracing::warn!(
                model = %model_id,
                "aux model uses an auth provider with no cached token; the caller falls back to its session default"
            );
            return None;
        }
    }
    if !crate::util::is_xai_api_bearer_url(&endpoints.resolve_inference_base_url()) {
        return None;
    }
    let xai_bearer = session_key
        .map(|s| s.to_owned())
        .or_else(|| crate::agent::auth_method::read_xai_api_key_env().ok())
        .or_else(|| endpoints.deployment_key.clone());
    if let Some(bearer) = xai_bearer {
        let entry = ModelEntry {
            info: ModelInfo {
                provider: Default::default(),
                user_selectable: false,
                id: None,
                model_family: None,
                multi_agent_v2: None,
                strict_responses_input: false,
                supports_search_tool: false,
                tool_search: ToolSearchMode::Off,
                tool_search_variants: None,
                deferred_tools: Vec::new(),
                wire_capabilities: None,
                model: catalog_entry
                    .map(|e| e.info.model)
                    .unwrap_or_else(|| model_id.to_owned()),
                base_url: endpoints.resolve_inference_base_url(),
                name: None,
                description: None,
                notice: None,
                max_completion_tokens: None,
                temperature: None,
                top_p: None,
                api_backend: ApiBackend::Responses,
                auth_scheme: Default::default(),
                extra_headers: IndexMap::new(),
                query_params: IndexMap::new(),
                env_http_headers: IndexMap::new(),
                context_window: NonZeroU64::new(200_000).unwrap(),
                feed_max_input_tokens: None,
                feed_max_output_tokens: None,
                feed_api_backend: None,
                feed_strict_responses_input: None,
                context_windows: Vec::new(),
                max_request_bytes: None,
                auto_compact_threshold_percent: None,
                system_prompt_label: None,
                use_concise: false,
                agent_type: default_agent_type(),
                inference_idle_timeout_secs: None,
                max_retries: None,
                rate_limit_retry_threshold: None,
                subagent_rate_limit_max_attempts: None,
                hidden: true,
                supported_in_api: true,
                reasoning_effort: None,
                reasoning_summary: None,
                supports_reasoning_effort: false,
                reasoning_efforts: Vec::new(),
                reasoning_effort_server_default: false,
                variants: Vec::new(),
                supports_backend_search: false,
                normalize_content_types: false,
                compactions_remaining: None,
                compaction_at_tokens: None,
                show_model_fingerprint: false,
                stream_tool_calls: None,
                laziness_detector: LazinessDetectorPerModelConfig::default(),
                cache_ttl: None,
                thinking_replay: None,
                top_k: None,
                stop_sequences: None,
                disable_parallel_tool_use: None,
                tools_cache_breakpoint: None,
                server_tools: None,
                mcp_servers: None,
                mcp_toolset_server: None,
            },
            mtls_cert_dir: None,
            api_key: session_key.is_none().then_some(bearer),
            env_key: None,
            auth_provider: None,
            api_base_url: None,
        };
        let credentials = resolve_credentials_enforced(&entry, session_key, disable_api_key_auth);
        let sampler = sampling_config_for_model(
            &entry,
            credentials,
            alpha_test_key,
            client_version,
            None,
            None,
        );
        return Some(sampler);
    }
    tracing::warn!(
        aux_model = %model_id,
        "no credentials for auxiliary model; falling back to active model",
    );
    None
}
/// Stamp the session-local identity, attribution, bearer resolver, and retries from the active session onto a routed aux `SamplerConfig`. A helper model then keeps the session's auth/attribution.
/// Shared by image-describe and the auto-mode classifier so the two can't drift. The resolver gate is host-based, stricter than `session_token_auth_gate`.
/// A session-token deployment on a custom `models_base_url` loses aux-sampler refresh, rather than risk the session bearer on a third-party endpoint.
pub(crate) fn stamp_session_local_sampler_fields(
    cfg: &mut SamplerConfig,
    active_session_config: &SamplerConfig,
    client_identifier: Option<String>,
    max_retries: Option<u32>,
) {
    cfg.client_identifier = client_identifier;
    cfg.inherit_session_betas(active_session_config);
    cfg.conversation_group_id = active_session_config.conversation_group_id.clone();
    cfg.attribution_callback = active_session_config.attribution_callback.clone();
    cfg.bearer_resolver = match (&cfg.route, &active_session_config.route) {
        (Some(aux), Some(active))
            if aux.provider == active.provider
                && aux.helper_scope == active.helper_scope
                && aux.provider.allows_session(&cfg.base_url)
                && active
                    .provider
                    .allows_session(&active_session_config.base_url) =>
        {
            active_session_config.bearer_resolver.clone()
        }
        _ => None,
    };
    cfg.max_retries = max_retries;
}
/// Finalize the image-describe model and sampler config for user attachments. Shared so the aux resolve happy path and the `None` fallback cannot diverge between those entry points.
/// On aux resolve `Some`, stamp session-local fields onto the helper config. On `None`, fall back to the active session model and full config.
/// That avoids forcing `image_description_model` onto the agent endpoint, which 404s on BYOK / non-proxy routes for internal slugs like `grok-build`.
pub(crate) fn finalize_image_describe_sampler_config(
    resolved_aux: Option<SamplerConfig>,
    active_session_config: &SamplerConfig,
    client_identifier: Option<String>,
    max_retries: Option<u32>,
) -> (String, SamplerConfig) {
    match resolved_aux {
        Some(mut describe_cfg) => {
            stamp_session_local_sampler_fields(
                &mut describe_cfg,
                active_session_config,
                client_identifier,
                max_retries,
            );
            let model = describe_cfg.model.clone();
            (model, describe_cfg)
        }
        None => {
            let model = active_session_config.model.clone();
            (model, active_session_config.clone())
        }
    }
}
/// Re-derive `auth_type` from the model's own credentials so BYOK env-key models stay on `ApiKey` even when a session token is present.
/// Falls back to `fallback` when the model isn't in the on-disk catalog.
pub(crate) fn resolve_chat_state_auth_type(
    model_id: &str,
    session_key: Option<&str>,
    fallback: xai_chat_state::AuthType,
) -> xai_chat_state::AuthType {
    try_resolve_model_credentials(model_id, session_key)
        .map(|r| r.auth_type)
        .unwrap_or(fallback)
}
/// Selects xAI-only Responses extensions for trusted backend-search routes.
/// Third-party Responses providers reject `no_inline_citations`.
/// So it must stay on a trusted first-party route and apply only to models with backend search.
pub(crate) fn response_include_extensions(
    route: &ModelBinding,
    api_backend: &ApiBackend,
    base_url: &str,
) -> Vec<String> {
    if route.wire_capabilities.hosted_tools.backend_search
        && route.provider.quirks.supports_no_inline_citations
        && route.provider.matches_endpoint(base_url)
        && api_backend == &ApiBackend::Responses
        && crate::util::is_trusted_xai_https_url(base_url)
    {
        vec![NO_INLINE_CITATIONS_RESPONSE_INCLUDE.to_owned()]
    } else {
        Vec::new()
    }
}
/// MGW F1 (apex-ayl.115): the family→dated default map (binding, SDD §3.4).
/// Family names resolve to their dated default; a token that is not a
/// family name passes through as a dated slug only if it is a canonical
/// `ToolServer` type string (the ST `server_tool_from_type` map is the
/// single source of truth for the whitelist — the docs' undated
/// `tool_search_tool_bm25`/`tool_search_tool_regex` aliases are
/// intentionally NOT canonical and soft-skip, FIX-PASS 2 R7).
const SERVER_TOOL_FAMILY_DEFAULTS: &[(&str, &str)] = &[
    ("bash", "bash_20250124"),
    ("code_execution", "code_execution_20250825"),
    ("browser", "browser_toolset_20260801"),
    ("computer", "computer_toolset_20260801"),
    ("memory", "memory_20250818"),
    ("text_editor", "text_editor_20250728"),
    ("web_search", "web_search_20250305"),
    ("web_fetch", "web_fetch_20250910"),
    ("tool_search", "tool_search_tool_bm25_20251119"),
    ("mcp_toolset", "mcp_toolset"),
];

/// Canonical-slug resolution for one `server_tools` token (no side
/// effects — the warning-free form shared by the config-load pairing
/// check and the resolver).
fn canonical_server_tool_slug<'a>(token: &'a str) -> Option<&'a str> {
    let canonical: &'a str = SERVER_TOOL_FAMILY_DEFAULTS
        .iter()
        .find(|(family, _)| *family == token)
        .map(|(_, dated)| *dated)
        .unwrap_or(token);
    if xai_grok_sampling_types::messages::server_tool_from_type(canonical).is_some() {
        Some(canonical)
    } else {
        None
    }
}

/// Resolve hosted-tool members in the configured backend's vocabulary.
/// Gemini uses undated names; Messages retains its canonical dated slugs.
/// Unsupported members warn and skip. Order and whitespace handling are unchanged.
fn resolve_server_tool_slugs(model_name: &str, raw: &str, backend: &ApiBackend) -> Vec<String> {
    raw.split(',')
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .filter_map(|token| {
            let canonical = match backend {
                ApiBackend::GenerateContent => (token == "code_execution").then_some(token),
                ApiBackend::Interactions => {
                    matches!(token, "code_execution" | "google_search" | "url_context")
                        .then_some(token)
                }
                ApiBackend::Messages | ApiBackend::Responses | ApiBackend::ChatCompletions => {
                    canonical_server_tool_slug(token)
                }
            };
            match canonical {
                Some(canonical) => Some(canonical.to_owned()),
                None => {
                    tracing::warn!(
                        model = %model_name,
                        server_tool = token,
                        ?backend,
                        "unsupported server_tools member for configured backend; skipping member"
                    );
                    None
                }
            }
        })
        .collect()
}

/// MGW F1 (apex-ayl.115): the row-level pairing validation behind the
/// config-load HARD refusal (SDD §3.4, FIX-PASS R4 — a structurally
/// invalid request must not degrade silently):
/// (1) a selected "mcp_toolset" member (family or dated spelling) without
/// `mcp_toolset_server` → Err naming the member;
/// (2) `mcp_toolset_server` naming an undeclared `mcp_servers` entry →
/// Err naming the value.
/// Unknown slugs are NOT rejected here (the resolver soft-refuses them);
/// an empty/whitespace `mcp_toolset_server` is unset (the F2
/// stop_sequences precedent).
/// Messages `client` is a hard error at config load. An unset `tool_search`
/// never errors: `supports_search_tool = true` maps to server on Messages.
/// The effective wire is the override's `api_backend`, else the baked row's.
fn validate_tool_search_mode(model_id: &str, model: &ConfigModelOverride) -> Result<(), String> {
    let Some(mode) = model.tool_search else {
        return Ok(());
    };
    let backend = model
        .api_backend
        .clone()
        .or_else(|| baked_api_backend(model_id));
    match backend {
        Some(backend) => mode.reject_unsupported(model_id, backend),
        None => Ok(()),
    }
}

/// `tool_search_variants` selects the native search declarations of a
/// Messages `tool_search = "server"` row, and only that row reads it
/// (`build_messages_request`). Any other row (off, client, no search, or a
/// `server` row on another wire such as Responses) cannot carry the list:
/// config load fails and names the row rather than silently ignoring it.
fn tool_search_variants_error(
    model_id: &str,
    backend: &ApiBackend,
    mode: ToolSearchMode,
) -> Option<String> {
    if *backend == ApiBackend::Messages && mode == ToolSearchMode::Server {
        return None;
    }
    let mode = match mode {
        ToolSearchMode::Off => "off",
        ToolSearchMode::Server => "server",
        ToolSearchMode::Client => "client",
    };
    let wire = match backend {
        ApiBackend::Messages => "messages",
        ApiBackend::Responses => "responses",
        ApiBackend::ChatCompletions => "chat_completions",
        ApiBackend::GenerateContent => "generate_content",
        ApiBackend::Interactions => "interactions",
    };
    Some(format!(
        "model.{model_id}.tool_search_variants requires api_backend = \"messages\" with \
         tool_search = \"server\" (the row resolves to api_backend = \"{wire}\", \
         tool_search = \"{mode}\"); variants apply only to Messages server search rows"
    ))
}

/// Override-row check. The effective wire and mode mirror
/// `ConfigModelOverride::apply_to_entry`: an explicit `api_backend` and
/// `tool_search` win; else `supports_search_tool` or `api_backend` re-derive the
/// mode from the legacy flag; else the baked row's (absent row: chat_completions, off).
fn validate_tool_search_variants_row(
    model_id: &str,
    model: &ConfigModelOverride,
) -> Result<(), String> {
    if model.tool_search_variants.is_none() {
        return Ok(());
    }
    let baked = crate::models::default_model_rows()
        .iter()
        .find(|row| row.id.as_deref().unwrap_or(row.model.as_str()) == model_id);
    let baked_backend = baked
        .and_then(|row| row.api_backend.clone())
        .unwrap_or_default();
    let backend = model.api_backend.clone().unwrap_or(baked_backend.clone());
    let baked_mode = baked
        .map(|row| row.resolved_tool_search())
        .unwrap_or(ToolSearchMode::Off);
    let mode = match model.tool_search {
        Some(mode) => mode,
        None if model.supports_search_tool.is_some() || model.api_backend.is_some() => {
            let flag = model
                .supports_search_tool
                .unwrap_or_else(|| baked_mode.legacy_admission_bit(baked_backend));
            ToolSearchMode::from_legacy_flag(flag, backend.clone())
        }
        None => baked_mode,
    };
    match tool_search_variants_error(model_id, &backend, mode) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn baked_api_backend(model_id: &str) -> Option<ApiBackend> {
    crate::models::default_model_rows().iter().find_map(|row| {
        let key = row.id.as_deref().unwrap_or(row.model.as_str());
        (key == model_id).then(|| row.api_backend.clone()).flatten()
    })
}

/// Baked rows are checked at load too, so a catalogue `client` on Messages
/// fails with the same message as a TOML override. Unset rows resolve to
/// `off` or Messages `server` and do not error.
fn validate_baked_tool_search() -> Result<(), String> {
    validate_baked_rows_tool_search(crate::models::default_model_rows())
}

/// The baked-row check over an explicit row set, so tests can prove it fires.
/// A baked row carrying `tool_search_variants` must be a Messages `server` row.
pub(crate) fn validate_baked_rows_tool_search(
    rows: &[crate::models::DefaultModelEntry],
) -> Result<(), String> {
    for row in rows {
        let id = row.id.clone().unwrap_or_else(|| row.model.clone());
        let backend = row.api_backend.clone().unwrap_or_default();
        let mode = row.resolved_tool_search();
        mode.reject_unsupported(&id, backend.clone())?;
        if row.tool_search_variants.is_some()
            && let Some(error) = tool_search_variants_error(&id, &backend, mode)
        {
            return Err(error);
        }
    }
    Ok(())
}

fn validate_server_tool_pairing(model_id: &str, model: &ConfigModelOverride) -> Result<(), String> {
    let selects_mcp_toolset = model.server_tools.as_deref().is_some_and(|raw| {
        raw.split(',')
            .any(|part| canonical_server_tool_slug(part.trim()) == Some("mcp_toolset"))
    });
    if selects_mcp_toolset && model.mcp_toolset_server.is_none() {
        return Err(format!(
            "model.{model_id}.server_tools selects \"mcp_toolset\" but mcp_toolset_server \
             is not set (the mcp_toolset member requires the pairing key)"
        ));
    }
    if let Some(name) = model
        .mcp_toolset_server
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let declared = model
            .mcp_servers
            .as_deref()
            .is_some_and(|decls| decls.iter().any(|d| d.name == name));
        if !declared {
            return Err(format!(
                "model.{model_id}.mcp_toolset_server names \"{name}\" which is not a \
                 declared mcp_servers entry"
            ));
        }
    }
    Ok(())
}
pub(crate) fn sampling_config_for_model(
    model: &ModelEntry,
    credentials: ResolvedCredentials,
    alpha_test_key: Option<String>,
    client_version: Option<String>,
    deployment_id: Option<String>,
    user_id: Option<String>,
) -> SamplerConfig {
    let info = model.info();
    let model_name = info.model.clone();
    let max_completion_tokens = info.max_completion_tokens;
    let temperature = info.temperature;
    let top_p = info.top_p;
    let mut extra_headers = info.extra_headers.clone();
    // UNPIN-TOGGLE-WIRE-1 (apex-ayl.126.5): the operator's unpin toggle is an
    // EMPTY-valued pin header on the merged row. The sampler client
    // normalizes it to `None` for its `enc_affinity_pin` gate field at
    // construction, but its verbatim wire loop still sends the empty value,
    // and the deployed proxy rejects it (401: `tags=['']`, TAGPROBE-2). This
    // is the single site where the merged row's extra_headers feed
    // `SamplerConfig`, so drop the empty pin entry here and let the wire and
    // the gate field agree. Conservative: only the pin header, and only when
    // empty — every other extra header rides verbatim as before.
    if extra_headers
        .get(xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER)
        .is_some_and(|value| value.is_empty())
    {
        extra_headers.shift_remove(xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER);
    }
    let _ = alpha_test_key;
    let route = if credentials.auth_type == xai_chat_state::AuthType::SessionToken
        && credentials
            .route
            .as_ref()
            .is_none_or(|r| r.provider.auth_method == ProviderAuth::Anonymous)
        && model.env_key.as_ref().is_none_or(EnvKeys::is_empty)
    {
        info.bind(&credentials.base_url, ProviderAuth::SessionToken)
    } else {
        credentials
            .route
            .unwrap_or_else(|| info.bind(&credentials.base_url, ProviderAuth::ApiKey))
    };
    inject_route_headers(&mut extra_headers, &route.provider, &credentials.base_url);
    let api_backend = info.api_backend.clone();
    // ANTHROPIC-WIRE-1 (cut 3): only "5m"/"1h" are wire tiers; any other
    // value is a config typo — refuse it (warn) and fall back to the 5m
    // default (None = no ttl field on the wire).
    let cache_ttl = match info.cache_ttl.as_deref() {
        Some("5m") | Some("1h") => info.cache_ttl.clone(),
        Some(other) => {
            tracing::warn!(
                model = %model_name,
                cache_ttl = other,
                "unrecognized cache_ttl (expected \"5m\" or \"1h\"); using the 5m (no-ttl) default"
            );
            None
        }
        None => None,
    };
    // MSGW-THINKREPLAY-1 (apex-ayl.108.1): the closed value set
    // {None, "off"}; any other value is a config typo — refuse it (warn)
    // and fall back to the default (None = replay ON). NOT a parse error;
    // precedent = the cache_ttl match above.
    let thinking_replay = match info.thinking_replay.as_deref() {
        Some("off") => info.thinking_replay.clone(),
        Some(other) => {
            tracing::warn!(
                model = %model_name,
                thinking_replay = other,
                "unrecognized thinking_replay (expected \"off\"); using the default (replay ON)"
            );
            None
        }
        None => None,
    };
    // MGW F2 (apex-ayl.113): the `stop_sequences` row key is a
    // comma-separated string (scalar-safe for config_patch); split + trim +
    // drop-empty → Vec<String>; empty/whitespace-only → None (absent on the
    // wire).
    let stop_sequences = match info.stop_sequences.as_deref() {
        Some(raw) => {
            let split: Vec<String> = raw
                .split(',')
                .map(|part| part.trim().to_owned())
                .filter(|part| !part.is_empty())
                .collect();
            if split.is_empty() { None } else { Some(split) }
        }
        None => None,
    };
    // MGW F5 (apex-ayl.114): the PLURAL `tools_cache_breakpoint` row key
    // (string) resolves to Option<ToolCacheBreakpoint>; `off`/absent ⇒ None;
    // an unknown value is SOFT-refused (tracing::warn! + fall back to Off —
    // NOT a parse error; precedent = the cache_ttl match above).
    let tool_cache_breakpoint = match info.tools_cache_breakpoint.as_deref() {
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "off" => None,
            "last" => Some(ToolCacheBreakpoint::Last),
            other => {
                tracing::warn!(
                    model = %model_name,
                    tools_cache_breakpoint = other,
                    "unrecognized tools_cache_breakpoint (expected \"off\" or \"last\"); using off (no tool marker)"
                );
                None
            }
        },
        None => None,
    };
    let extra_response_includes =
        response_include_extensions(&route, &api_backend, &credentials.base_url);
    // The scalar row key resolves to backend-specific members.
    // An empty or unsupported-only selection stays absent on the wire.
    let server_tools = match info.server_tools.as_deref() {
        Some(raw) => {
            let slugs = resolve_server_tool_slugs(&model_name, raw, &api_backend);
            if slugs.is_empty() { None } else { Some(slugs) }
        }
        None => None,
    };
    // `mcp_toolset_server`: trim; empty/whitespace → unset (None).
    let mcp_toolset_server = info
        .mcp_toolset_server
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let request_compression =
        crate::util::config::resolve_compression(&route, &credentials.base_url);
    let session = credentials.auth_type == xai_chat_state::AuthType::SessionToken;
    let allowed = route.provider.allows_session(&credentials.base_url);
    let bearer_resolver = model
        .auth_provider
        .as_ref()
        .and_then(|issuer| issuer.plan_resolver(&route, &model_name, &credentials.base_url));
    SamplerConfig {
        session_betas: Default::default(),
        codex_child: None,
        route: Some(route),
        api_key: credentials.api_key.filter(|_| !session || allowed),
        model: model_name,
        base_url: credentials.base_url,
        mtls_cert_dir: model.mtls_cert_dir.clone(),
        max_completion_tokens,
        temperature,
        top_p,
        top_k: info.top_k,
        api_backend,
        cache_ttl,
        thinking_replay,
        stop_sequences,
        disable_parallel_tool_use: info.disable_parallel_tool_use,
        tool_cache_breakpoint,
        tool_search_variants: info.tool_search_variants.clone(),
        server_tools,
        mcp_servers: info.mcp_servers.clone(),
        mcp_toolset_server,
        auth_scheme: credentials.auth_scheme,
        uses_session_token: session && allowed,
        request_compression,
        extra_headers,
        extra_response_includes,
        query_params: info.query_params.clone(),
        env_http_headers: info.env_http_headers.clone(),
        context_window: info.context_window.get(),
        max_request_bytes: Some(
            info.max_request_bytes
                .unwrap_or_else(|| info.api_backend.default_max_request_bytes()),
        ),
        client_version,
        reasoning_effort: info.reasoning_effort,
        reasoning_summary: info.reasoning_summary,
        force_http1: false,
        max_retries: info.max_retries,
        rate_limit_retry_threshold: info.rate_limit_retry_threshold,
        stream_tool_calls: info.stream_tool_calls.unwrap_or(false),
        idle_timeout_secs: info.inference_idle_timeout_secs,
        client_identifier: None,
        deployment_id,
        user_id,
        conversation_group_id: None,
        origin_client: None,
        attribution_callback: None,
        bearer_resolver,
        supports_backend_search: info.supports_backend_search,
        normalize_content_types: info.normalize_content_types,
        ultra_wire_effort: None,
        compactions_remaining: info.compactions_remaining,
        compaction_at_tokens: info.compaction_at_tokens,
        doom_loop_recovery: None,
        header_injector: None,
        model_family: info.model_family,
        strict_responses_input: info.strict_responses_input,
        ws_config: crate::util::config::resolve_responses_ws_config(),
    }
}
pub(crate) fn inject_route_headers(
    headers: &mut IndexMap<String, String>,
    provider: &ProviderConfig,
    base_url: &str,
) {
    headers.retain(|name, _| provider.permits_header(name, base_url));
    let mut insert = |name: &str, value: &str| {
        if !headers.keys().any(|key| key.eq_ignore_ascii_case(name)) {
            headers.insert(name.to_owned(), value.to_owned());
        }
    };
    if provider.permits_header("x-xai-token-auth", base_url) {
        insert("X-XAI-Token-Auth", "xai-grok-cli");
        insert("x-authenticateresponse", "authenticate-response");
    }
    if provider.permits_header(crate::http::CLIENT_MODE_HEADER, base_url) {
        insert(
            crate::http::CLIENT_MODE_HEADER,
            crate::http::process_client_mode(),
        );
    }
}
fn resolve_hidden_default_web_search_sampling_config(
    model_id: &str,
    session_key: Option<&str>,
    disable_api_key_auth: bool,
    alpha_test_key: Option<String>,
    client_version: Option<String>,
    endpoints: &EndpointsConfig,
) -> SamplerConfig {
    let entry = ModelEntry {
        info: ModelInfo {
            provider: Default::default(),
            id: None,
            model_family: None,
            multi_agent_v2: None,
            strict_responses_input: false,
            supports_search_tool: false,
            tool_search: ToolSearchMode::Off,
            tool_search_variants: None,
            deferred_tools: Vec::new(),
            wire_capabilities: None,
            model: model_id.to_owned(),
            base_url: endpoints.resolve_inference_base_url(),
            name: None,
            description: None,
            notice: None,
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            api_backend: if model_id.to_ascii_lowercase().starts_with("gemini") {
                ApiBackend::Interactions
            } else {
                ApiBackend::Responses
            },
            auth_scheme: Default::default(),
            extra_headers: IndexMap::new(),
            query_params: IndexMap::new(),
            env_http_headers: IndexMap::new(),
            context_window: NonZeroU64::new(200_000).unwrap(),
            feed_max_input_tokens: None,
            feed_max_output_tokens: None,
            feed_api_backend: None,
            feed_strict_responses_input: None,
            context_windows: Vec::new(),
            max_request_bytes: None,
            auto_compact_threshold_percent: None,
            system_prompt_label: None,
            use_concise: false,
            agent_type: default_agent_type(),
            inference_idle_timeout_secs: None,
            max_retries: None,
            rate_limit_retry_threshold: None,
            subagent_rate_limit_max_attempts: None,
            hidden: true,
            user_selectable: false,
            supported_in_api: true,
            reasoning_effort: None,
            supports_reasoning_effort: false,
            reasoning_efforts: Vec::new(),
            reasoning_effort_server_default: false,
            variants: Vec::new(),
            supports_backend_search: false,
            normalize_content_types: false,
            compactions_remaining: None,
            compaction_at_tokens: None,
            show_model_fingerprint: false,
            stream_tool_calls: None,
            reasoning_summary: None,
            laziness_detector: LazinessDetectorPerModelConfig::default(),
            cache_ttl: None,
            thinking_replay: None,
            top_k: None,
            stop_sequences: None,
            disable_parallel_tool_use: None,
            tools_cache_breakpoint: None,
            server_tools: None,
            mcp_servers: None,
            mcp_toolset_server: None,
        },
        mtls_cert_dir: None,
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
    };
    let credentials = resolve_credentials_enforced(&entry, session_key, disable_api_key_auth);
    sampling_config_for_model(
        &entry,
        credentials,
        alpha_test_key,
        client_version,
        None,
        None,
    )
}
/// Fail-closed credential guard for utility tools (`web_search`, `web_fetch`, `B2`):
/// returns `false` if the catalog row routes to a non-xAI endpoint without its own
/// credentials (`custom_endpoint_credential_error`) OR uses a non-`Bearer` auth scheme
/// (`XGoogApiKey`/`XApiKey`) without its own credentials, preventing ambient `XAI_API_KEY`
/// or an xAI `session_key` from ever leaking onto unconfigured baked Google/BYOK rows.
fn utility_entry_has_valid_credentials(entry: &ModelEntry) -> bool {
    if custom_endpoint_credential_error(entry).is_some() {
        return false;
    }
    if entry.info.auth_scheme != xai_grok_sampling_types::AuthScheme::Bearer
        && !entry.has_own_credentials()
    {
        return false;
    }
    true
}
pub(crate) fn resolve_web_search_sampling_config(
    model_id: &str,
    models: &IndexMap<String, ModelEntry>,
    session_key: Option<&str>,
    disable_api_key_auth: bool,
    alpha_test_key: Option<String>,
    client_version: Option<String>,
    endpoints: &EndpointsConfig,
) -> Option<SamplerConfig> {
    let resolved = if let Some(entry) = find_model_by_id(models, model_id).cloned() {
        if !utility_entry_has_valid_credentials(&entry) {
            tracing::warn!(
                web_search_model = %model_id,
                "web search model routes to a custom or non-Bearer endpoint with no own credentials; disabling web search"
            );
            return None;
        }
        let credentials = resolve_credentials_enforced(&entry, session_key, disable_api_key_auth);
        if credentials.api_key.is_none() && entry.effective_auth_provider().is_some() {
            tracing::warn!(
                web_search_model = %model_id,
                "web search model uses an auth provider with no cached token; disabling web search"
            );
            return None;
        }
        Some(sampling_config_for_model(
            &entry,
            credentials,
            alpha_test_key,
            client_version,
            None,
            None,
        ))
    } else if model_id == crate::models::default_web_search_model() {
        Some(resolve_hidden_default_web_search_sampling_config(
            model_id,
            session_key,
            disable_api_key_auth,
            alpha_test_key,
            client_version,
            endpoints,
        ))
    } else {
        None
    };
    if resolved.is_none() {
        tracing::warn!(
            web_search_model = %model_id,
            "configured web_search model not found; disabling web search"
        );
    }
    resolved.map(crate::tools::config::web_search_sampling_config)
}
/// Convert a shell [`ApiBackend`] to the decoupled `xai-grok-tools` [`UtilityApiBackend`].
pub(crate) fn to_utility_api_backend(
    backend: &ApiBackend,
) -> xai_grok_tools::implementations::web_search::UtilityApiBackend {
    use xai_grok_tools::implementations::web_search::UtilityApiBackend;
    match backend {
        ApiBackend::ChatCompletions => UtilityApiBackend::ChatCompletions,
        ApiBackend::Responses => UtilityApiBackend::Responses,
        ApiBackend::Messages => UtilityApiBackend::Messages,
        ApiBackend::GenerateContent => UtilityApiBackend::GenerateContent,
        ApiBackend::Interactions => UtilityApiBackend::Interactions,
    }
}
/// Convert a shell [`xai_grok_sampling_types::AuthScheme`] to the decoupled `xai-grok-tools`
/// [`UtilityAuthScheme`].
pub(crate) fn to_utility_auth_scheme(
    scheme: xai_grok_sampling_types::AuthScheme,
) -> xai_grok_tools::implementations::web_search::UtilityAuthScheme {
    use xai_grok_tools::implementations::web_search::UtilityAuthScheme;
    match scheme {
        xai_grok_sampling_types::AuthScheme::Bearer => UtilityAuthScheme::Bearer,
        xai_grok_sampling_types::AuthScheme::XApiKey => UtilityAuthScheme::XApiKey,
        xai_grok_sampling_types::AuthScheme::XGoogApiKey => UtilityAuthScheme::XGoogApiKey,
    }
}
/// Resolve an optional Google `url_context` [`SamplerConfig`] for `web_fetch`.
///
/// Unlike [`resolve_web_search_sampling_config`], this has NO hidden `ApiBackend::Responses`
/// fallback: if the model pin is absent, not found in `models`, not a Gemini model, not on a
/// native Gemini backend (`Interactions` or `GenerateContent`), or lacks credentials, it returns
/// `None` so `web_fetch` cleanly selects the local `reqwest`+`htmd` path.
pub(crate) fn resolve_web_fetch_sampling_config(
    model_id: Option<&str>,
    models: &IndexMap<String, ModelEntry>,
    session_key: Option<&str>,
    disable_api_key_auth: bool,
    alpha_test_key: Option<String>,
    client_version: Option<String>,
) -> Option<SamplerConfig> {
    let model_id = model_id?.trim();
    if model_id.is_empty() || model_id.eq_ignore_ascii_case("local") {
        return None;
    }
    let entry = find_model_by_id(models, model_id)?.clone();
    if !entry.info.model.to_ascii_lowercase().starts_with("gemini") {
        return None;
    }
    if !entry.info.api_backend.is_gemini_native() {
        return None;
    }
    if !utility_entry_has_valid_credentials(&entry) {
        return None;
    }
    let credentials = resolve_credentials_enforced(&entry, session_key, disable_api_key_auth);
    credentials.api_key.as_ref()?;
    Some(sampling_config_for_model(
        &entry,
        credentials,
        alpha_test_key,
        client_version,
        None,
        None,
    ))
}
pub(crate) fn to_acp_model_info(
    models: &IndexMap<String, ModelEntry>,
) -> IndexMap<acp::ModelId, acp::ModelInfo> {
    models
        .iter()
        .map(|(key, model)| {
            let info = model.info();
            let model_id = acp::ModelId::new(Arc::from(key.clone()));
            (
                model_id.clone(),
                acp::ModelInfo::new(
                    model_id,
                    info.name.clone().unwrap_or_else(|| info.model.clone()),
                )
                .description(info.description.clone())
                .meta(acp_model_meta(info)),
            )
        })
        .collect()
}
/// Build meta JSON: include non-null fields only.
fn acp_model_meta(info: &ModelInfo) -> serde_json::Map<String, serde_json::Value> {
    let total_context_tokens = info.context_window.get();
    let mut map = serde_json::Map::new();
    map.insert(
        "totalContextTokens".to_string(),
        serde_json::Value::Number(total_context_tokens.into()),
    );
    map.insert(
        "agentType".to_string(),
        serde_json::Value::String(info.agent_type.clone()),
    );
    if info.supports_reasoning_effort {
        map.insert(
            "supportsReasoningEffort".to_string(),
            serde_json::Value::Bool(true),
        );
        if let Some(effort) = info.reasoning_effort {
            map.insert(
                REASONING_EFFORT_META_KEY.to_string(),
                reasoning_effort_meta_value(effort),
            );
        }
    }
    if !info.reasoning_efforts.is_empty() {
        map.insert(
            REASONING_EFFORTS_META_KEY.to_string(),
            reasoning_efforts_meta_value(&info.reasoning_efforts),
        );
    }
    if info.context_windows.len() > 1 {
        map.insert(
            CONTEXT_WINDOWS_META_KEY.to_string(),
            context_windows_meta_value(&info.context_windows),
        );
    }
    if let Some(notice) = &info.notice {
        map.insert(MODEL_NOTICE_META_KEY.to_owned(), notice.to_meta_value());
    }
    map
}
pub const MODEL_SWITCH_INCOMPATIBLE_AGENT: &str = "MODEL_SWITCH_INCOMPATIBLE_AGENT";
/// Error code for model switch failure during the zero-turn full harness rebuild path.
/// Emitted when `RebuildAgentForDefinition` fails.
/// That covers a definition that could not be resolved at handler time, an `AgentBuilder::build()` error, or a turn racing the rebuild.
pub const MODEL_SWITCH_REBUILD_FAILED: &str = "MODEL_SWITCH_REBUILD_FAILED";
/// Structured error payload for model switch rejection due to agent type incompatibility.
/// Serialized into `acp::Error.data` by the shell and deserialized by the TUI for user-friendly error rendering.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelSwitchIncompatibleAgentError {
    /// Stable machine-readable error code (always `MODEL_SWITCH_INCOMPATIBLE_AGENT`).
    pub code: String,
    pub active_agent_type: String,
    /// The agent type required by the target model.
    pub required_agent_type: String,
    pub model_id: String,
    /// Remediation hint for the client.
    pub suggestion: String,
}
impl ModelSwitchIncompatibleAgentError {
    /// Build an `acp::Error` with this structured payload.
    pub(crate) fn into_acp_error(self) -> acp::Error {
        let message = format!(
            "Cannot switch to model '{}': it requires agent '{}' but the active agent is '{}'. \
             Start a new session to use this model.",
            self.model_id, self.required_agent_type, self.active_agent_type,
        );
        acp::Error::new(acp::ErrorCode::InvalidRequest.into(), message)
            .data(serde_json::to_value(&self).ok())
    }
    /// Try to parse from an `acp::Error.data` field.
    pub fn from_acp_error(err: &acp::Error) -> Option<Self> {
        let data = err.data.as_ref()?;
        let code = data.get("code")?.as_str()?;
        if code != MODEL_SWITCH_INCOMPATIBLE_AGENT {
            return None;
        }
        serde_json::from_value(data.clone()).ok()
    }
    /// Render a user-friendly error message for the TUI.
    pub fn user_message(&self) -> String {
        format!(
            "Cannot switch to '{}' — it requires agent '{}' but the active agent is '{}'. \
             Start /new to use this model.",
            self.model_id, self.required_agent_type, self.active_agent_type,
        )
    }
}
#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;

// AUTHORITY-47B-1 (apex-72c): the 47b BundledRow-tier tests live in a
// dedicated file declared via `#[path]` here (33z config_schema_tests
// precedent) so the test file stays inside this file's pathspec.
#[cfg(test)]
#[path = "authority_47b_tests.rs"]
mod authority_47b_tests;

// UNPIN-TOGGLE-WIRE-1 (apex-ayl.126.5): wire tests for the operator unpin
// toggle live in a dedicated file declared via `#[path]` here (the
// authority_47b_tests precedent) so the test file stays inside this file's
// pathspec.
#[cfg(test)]
#[path = "unpin_toggle_tests.rs"]
mod unpin_toggle_tests;
