//! Protocol facts declared by a model. A route can narrow them at binding time.

use std::collections::BTreeSet;
use std::num::{NonZeroU32, NonZeroU64};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{ApiBackend, ToolSearchMode};

/// Explicit model dialect. Missing family and an unrecognized family have
/// different replay semantics, so callers keep an absent value as `None`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ModelFamily {
    Xai,
    Codex,
    OpenAi,
    Anthropic,
    Google,
    #[default]
    Other,
}

impl ModelFamily {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Xai => "xai",
            Self::Codex => "codex",
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Google => "google",
            Self::Other => "other",
        }
    }
}

impl From<&str> for ModelFamily {
    fn from(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "xai" => Self::Xai,
            "codex" => Self::Codex,
            "openai" => Self::OpenAi,
            "anthropic" => Self::Anthropic,
            "google" => Self::Google,
            _ => Self::Other,
        }
    }
}

impl From<String> for ModelFamily {
    fn from(value: String) -> Self {
        Self::from(value.as_str())
    }
}

impl std::fmt::Display for ModelFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResponsesFraming {
    #[default]
    Standard,
    Lite,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CustomTools {
    #[default]
    None,
    ResponsesCustomGrammar,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StructuredOutput {
    NativeJsonSchema,
    JsonObjectMode,
    #[default]
    PromptGuidedJson,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Embeddings {
    #[default]
    None,
    OpenAiCompatible,
    GoogleEmbedContent,
    VertexPredict,
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum InputModality {
    Text,
    Image,
    Pdf,
    Audio,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PromptProfile {
    #[default]
    Default,
    Developer,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MultiAgentMode {
    #[default]
    ClientOrchestrated,
    XaiModelHosted,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MultiAgentCapabilities {
    pub mode: MultiAgentMode,
    pub supports_subagent_headers: bool,
    pub supports_multi_agent_mode_tag: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ContextManagementCapabilities {
    pub clear_thinking_20251015: bool,
    pub clear_tool_uses_20250919: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct HostedTools {
    pub backend_search: bool,
    pub code_execution: bool,
}

// The JSON schema, header parser and request writer use exactly the same tokens.
macro_rules! anthropic_betas {
    ($($variant:ident => $token:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema, strum::EnumString)]
        pub enum AnthropicBeta {
            $(#[serde(rename = $token)] #[strum(serialize = $token)] $variant,)+
        }

        impl AnthropicBeta {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $token,)+ }
            }
        }
    };
}

anthropic_betas! {
    ClaudeCode => "claude-code-20250219",
    InterleavedThinking => "interleaved-thinking-2025-05-14",
    ThinkingTokenCount => "thinking-token-count-2026-05-13",
    ContextManagement => "context-management-2025-06-27",
    PromptCachingScope => "prompt-caching-scope-2026-01-05",
    MidConversationSystem => "mid-conversation-system-2026-04-07",
    MidConversationToolChanges => "mid-conversation-tool-changes-2026-07-01",
    AdvisorTool => "advisor-tool-2026-03-01",
    Effort => "effort-2025-11-24",
    FallbackCredit => "fallback-credit-2026-06-01",
}

/// Thin config rows can declare a subset. The model build gate requires every
/// serialized field for curated rows. Limits come from the effective row and
/// endpoint, so a capability declaration cannot raise them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct WireCapabilities {
    pub responses_framing: ResponsesFraming,
    pub custom_tools: CustomTools,
    pub thinking: bool,
    pub structured_output: StructuredOutput,
    pub embeddings: Embeddings,
    /// Relative to the bound endpoint. OpenAI-compatible routes default to /embeddings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding_path: Option<String>,
    /// Only a route declaring support receives the optional dimensions parameter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding_supports_dimensions: Option<bool>,
    pub tool_search: ToolSearchMode,
    pub hosted_tools: HostedTools,
    pub input_modalities: BTreeSet<InputModality>,
    pub context_management: ContextManagementCapabilities,
    pub prompt_profile: PromptProfile,
    pub anthropic_betas: Vec<AnthropicBeta>,
    pub supports_phase: bool,
    pub supports_service_tier: bool,
    pub supports_verbosity: bool,
    pub supports_prompt_cache_options: bool,
    pub supports_remote_compaction: bool,
    pub multi_agent: MultiAgentCapabilities,
    #[serde(skip)]
    pub max_request_bytes: Option<NonZeroU64>,
    #[serde(skip)]
    pub context_window: Option<NonZeroU64>,
    #[serde(skip)]
    pub max_output_tokens: Option<NonZeroU32>,
}

impl Default for WireCapabilities {
    fn default() -> Self {
        Self {
            responses_framing: ResponsesFraming::Standard,
            custom_tools: CustomTools::None,
            thinking: false,
            structured_output: StructuredOutput::PromptGuidedJson,
            embeddings: Embeddings::None,
            embedding_path: None,
            embedding_supports_dimensions: None,
            tool_search: ToolSearchMode::Off,
            hosted_tools: HostedTools::default(),
            input_modalities: BTreeSet::from([InputModality::Text]),
            context_management: ContextManagementCapabilities::default(),
            prompt_profile: PromptProfile::Default,
            anthropic_betas: Vec::new(),
            supports_phase: false,
            supports_service_tier: false,
            supports_verbosity: false,
            supports_prompt_cache_options: false,
            supports_remote_compaction: false,
            multi_agent: MultiAgentCapabilities::default(),
            max_request_bytes: None,
            context_window: None,
            max_output_tokens: None,
        }
    }
}

impl WireCapabilities {
    pub fn validate(&self, backend: &ApiBackend) -> Result<(), &'static str> {
        if !self.input_modalities.contains(&InputModality::Text) {
            return Err("input_modalities must include text");
        }
        if self
            .tool_search
            .reject_unsupported("capabilities", backend.clone())
            .is_err()
        {
            return Err("tool_search is unsupported on this api_backend");
        }
        if !self.anthropic_betas.is_empty() && *backend != ApiBackend::Messages {
            return Err("anthropic_betas requires messages");
        }
        if self.anthropic_betas.iter().collect::<BTreeSet<_>>().len() != self.anthropic_betas.len()
        {
            return Err("anthropic_betas contains a duplicate");
        }
        if self.context_management != ContextManagementCapabilities::default()
            && !self
                .anthropic_betas
                .contains(&AnthropicBeta::ContextManagement)
        {
            return Err("context_management requires the context-management beta");
        }
        if self.context_management.clear_thinking_20251015 && !self.thinking {
            return Err("context_management.clear_thinking_20251015 requires thinking");
        }
        if self.structured_output == StructuredOutput::NativeJsonSchema
            && !backend.supports_native_schema()
        {
            return Err("structured_output does not support native_json_schema with tools");
        }
        if *backend != ApiBackend::Responses {
            if self.responses_framing != ResponsesFraming::Standard {
                return Err("responses_framing lite requires responses");
            }
            if self.custom_tools != CustomTools::None {
                return Err("custom_tools requires responses");
            }
            if self.prompt_profile == PromptProfile::Developer {
                return Err("prompt_profile developer requires responses");
            }
            if self.supports_phase
                || self.supports_service_tier
                || self.supports_verbosity
                || self.supports_prompt_cache_options
                || self.supports_remote_compaction
            {
                return Err("Responses options require the responses api_backend");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn family_ingress_distinguishes_unknown_and_absent() {
        assert_eq!(ModelFamily::from("OPENAI"), ModelFamily::OpenAi);
        assert_eq!(ModelFamily::from("proxy-specific"), ModelFamily::Other);
        assert!(serde_json::from_value::<ModelFamily>(json!("proxy-specific")).is_err());
        for family in [
            ModelFamily::Xai,
            ModelFamily::Codex,
            ModelFamily::OpenAi,
            ModelFamily::Anthropic,
            ModelFamily::Google,
            ModelFamily::Other,
        ] {
            assert_eq!(serde_json::to_value(family).unwrap(), family.as_str());
        }
    }

    #[test]
    fn thin_rows_are_text_only_and_cannot_set_resolved_limits() {
        let caps: WireCapabilities = serde_json::from_value(json!({"thinking":true})).unwrap();
        assert_eq!(caps.input_modalities, BTreeSet::from([InputModality::Text]));
        assert!(caps.validate(&ApiBackend::Messages).is_ok());
        for key in [
            "max_output_tokens",
            "context_window",
            "max_request_bytes",
            "unknown",
        ] {
            assert!(serde_json::from_value::<WireCapabilities>(json!({key: 42})).is_err());
        }
    }

    #[test]
    fn ordered_betas_must_be_unique_and_applicable() {
        let mut caps: WireCapabilities = serde_json::from_value(json!({
            "anthropic_betas":["effort-2025-11-24","claude-code-20250219"]
        }))
        .unwrap();
        assert_eq!(
            caps.anthropic_betas,
            [AnthropicBeta::Effort, AnthropicBeta::ClaudeCode]
        );
        assert!(caps.validate(&ApiBackend::Messages).is_ok());
        assert!(caps.validate(&ApiBackend::Responses).is_err());
        caps.anthropic_betas.push(AnthropicBeta::Effort);
        assert!(caps.validate(&ApiBackend::Messages).is_err());
        assert!("unknown".parse::<AnthropicBeta>().is_err());
        assert_eq!(
            "effort-2025-11-24".parse::<AnthropicBeta>(),
            Ok(AnthropicBeta::Effort)
        );
    }
}
