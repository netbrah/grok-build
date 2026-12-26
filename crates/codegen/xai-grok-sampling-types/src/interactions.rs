//! Wire types for the Google Gemini Interactions API (`/v1beta/interactions`),
//! post-2026-06-08 `Step[]` stateless replay schema.
//!
//! Stateless replay invariants enforced here:
//! - `InteractionsRequest` always serializes `store: false` and has no
//!   `previous_interaction_id` field.
//! - `FunctionCall` and `FunctionResult` steps carry optional `signature` fields.
//! - `InteractionUsage` deserializes primary `total_*` counters with legacy
//!   fallback fields.
//! - HTTP and SSE errors match `{"error": {"message": "...", "code": "..."}}`.

use serde::{Deserialize, Serialize};

use crate::conversation::TokenUsage;

fn is_false(b: &bool) -> bool {
    !*b
}

/// Top-level request body for `POST /v1beta/interactions`.
///
/// Intentionally omits `previous_interaction_id` and pins `store` to `false`
/// so every call uses stateless `Step[]` replay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InteractionsRequest {
    pub model: String,
    pub input: Vec<Step>,
    /// Always `false` in stateless replay mode.
    pub store: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_instruction: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<InteractionTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_config: Option<InteractionGenerationConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<serde_json::Value>,
}

impl Default for InteractionsRequest {
    fn default() -> Self {
        Self {
            model: String::new(),
            input: Vec::new(),
            store: false,
            stream: false,
            system_instruction: None,
            tools: Vec::new(),
            generation_config: None,
            response_format: None,
        }
    }
}

impl InteractionsRequest {
    /// Approximate serialized JSON size in bytes for request-budget checks.
    pub fn body_len_estimate(&self) -> usize {
        serde_json::to_vec(self).map_or(0, |bytes| bytes.len())
    }
}

/// Interactions API `generation_config` block.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InteractionGenerationConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop_sequences: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<InteractionsThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_summaries: Option<ThinkingSummaries>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<InteractionToolChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_function_call_arguments: Option<bool>,
}

impl InteractionGenerationConfig {
    pub fn is_empty(&self) -> bool {
        self.temperature.is_none()
            && self.top_p.is_none()
            && self.max_output_tokens.is_none()
            && self.stop_sequences.is_empty()
            && self.thinking_level.is_none()
            && self.thinking_summaries.is_none()
            && self.tool_choice.is_none()
            && self.stream_function_call_arguments.is_none()
    }
}

/// Thinking level enum on `/v1beta/interactions` (`snake_case` wire values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionsThinkingLevel {
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

/// Thought summary verbosity on `/v1beta/interactions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingSummaries {
    Auto,
    None,
}

/// Simple string `tool_choice` mode on `/v1beta/interactions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionToolChoiceMode {
    Auto,
    Any,
    None,
    Validated,
}

/// Structured `allowed_tools` selector inside `generation_config.tool_choice`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedToolsConfig {
    pub mode: InteractionToolChoiceMode,
    pub tools: Vec<String>,
}

/// `generation_config.tool_choice`: either a string mode or an `allowed_tools` object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InteractionToolChoice {
    Mode(InteractionToolChoiceMode),
    AllowedTools { allowed_tools: AllowedToolsConfig },
}

impl InteractionToolChoice {
    pub fn auto() -> Self {
        Self::Mode(InteractionToolChoiceMode::Auto)
    }

    pub fn any() -> Self {
        Self::Mode(InteractionToolChoiceMode::Any)
    }

    pub fn none() -> Self {
        Self::Mode(InteractionToolChoiceMode::None)
    }

    pub fn validated() -> Self {
        Self::Mode(InteractionToolChoiceMode::Validated)
    }

    pub fn allowed_function(name: String) -> Self {
        Self::AllowedTools {
            allowed_tools: AllowedToolsConfig {
                mode: InteractionToolChoiceMode::Any,
                tools: vec![name],
            },
        }
    }
}

/// Tool declaration entries in `InteractionsRequest::tools`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionTool {
    Function {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parameters: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        defer_loading: Option<bool>,
    },
    CodeExecution,
    GoogleSearch,
    UrlContext,
    ToolSearch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parameters: Option<serde_json::Value>,
    },
}

/// Annotation attached to a `model_output` text block (e.g. `url_citation`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionAnnotation {
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_index: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_index: Option<u64>,
}

/// Content item inside `user_input`, `system_input`, `model_output`, `thought.summary`, etc.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionContent {
    Text {
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        annotations: Vec<InteractionAnnotation>,
    },
    Image {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    #[serde(other)]
    Other,
}

impl InteractionContent {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            annotations: Vec::new(),
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text, .. } => Some(text.as_str()),
            _ => None,
        }
    }
}

/// Coarse discriminator for `Step` kinds used by pure stream-decision kernels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    UserInput,
    SystemInput,
    ModelOutput,
    Thought,
    FunctionCall,
    FunctionResult,
    CodeExecutionCall,
    CodeExecutionResult,
    GoogleSearchCall,
    GoogleSearchResult,
    UrlContextCall,
    UrlContextResult,
    Other,
}

/// Post-2026-06-08 Interactions `Step` union.
///
/// `FunctionCall` and `FunctionResult` explicitly carry optional `signature`
/// fields (accepted by the `/v1beta/interactions` wire parser).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Step {
    UserInput {
        #[serde(default)]
        content: Vec<InteractionContent>,
    },
    SystemInput {
        #[serde(default)]
        content: Vec<InteractionContent>,
    },
    ModelOutput {
        #[serde(default)]
        content: Vec<InteractionContent>,
    },
    Thought {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        summary: Vec<InteractionContent>,
    },
    FunctionCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default)]
        name: String,
        #[serde(default)]
        arguments: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    FunctionResult {
        #[serde(default)]
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default)]
        result: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    CodeExecutionCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default)]
        arguments: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    CodeExecutionResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(default)]
        result: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    GoogleSearchCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default)]
        arguments: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        search_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    GoogleSearchResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(default)]
        result: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    UrlContextCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default)]
        arguments: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    UrlContextResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(default)]
        result: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    #[serde(other)]
    Other,
}

impl Step {
    pub fn kind(&self) -> StepKind {
        match self {
            Self::UserInput { .. } => StepKind::UserInput,
            Self::SystemInput { .. } => StepKind::SystemInput,
            Self::ModelOutput { .. } => StepKind::ModelOutput,
            Self::Thought { .. } => StepKind::Thought,
            Self::FunctionCall { .. } => StepKind::FunctionCall,
            Self::FunctionResult { .. } => StepKind::FunctionResult,
            Self::CodeExecutionCall { .. } => StepKind::CodeExecutionCall,
            Self::CodeExecutionResult { .. } => StepKind::CodeExecutionResult,
            Self::GoogleSearchCall { .. } => StepKind::GoogleSearchCall,
            Self::GoogleSearchResult { .. } => StepKind::GoogleSearchResult,
            Self::UrlContextCall { .. } => StepKind::UrlContextCall,
            Self::UrlContextResult { .. } => StepKind::UrlContextResult,
            Self::Other => StepKind::Other,
        }
    }

    pub fn is_server_tool_step(&self) -> bool {
        matches!(
            self,
            Self::CodeExecutionCall { .. }
                | Self::CodeExecutionResult { .. }
                | Self::GoogleSearchCall { .. }
                | Self::GoogleSearchResult { .. }
                | Self::UrlContextCall { .. }
                | Self::UrlContextResult { .. }
        )
    }

    /// Return a clone with `signature` stripped (used when `ServerToolReplayRegime::StripSig` is active).
    pub fn without_signature(&self) -> Self {
        let mut cloned = self.clone();
        if let Some(signature) = cloned.signature_mut() {
            *signature = None;
        }
        cloned
    }

    pub(crate) fn signature_mut(&mut self) -> Option<&mut Option<String>> {
        match self {
            Self::Thought { signature, .. }
            | Self::FunctionCall { signature, .. }
            | Self::FunctionResult { signature, .. }
            | Self::CodeExecutionCall { signature, .. }
            | Self::CodeExecutionResult { signature, .. }
            | Self::GoogleSearchCall { signature, .. }
            | Self::GoogleSearchResult { signature, .. }
            | Self::UrlContextCall { signature, .. }
            | Self::UrlContextResult { signature, .. } => Some(signature),
            Self::UserInput { .. }
            | Self::SystemInput { .. }
            | Self::ModelOutput { .. }
            | Self::Other => None,
        }
    }

    /// Brief human-readable preview for summaries and token estimation.
    pub fn text_preview(&self) -> String {
        match self {
            Self::CodeExecutionCall { arguments, .. } => {
                let code = arguments
                    .get("code")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                format!("[interactions code_execution] {code}")
            }
            Self::CodeExecutionResult { result, .. } => {
                format!("[interactions code_execution_result] {result}")
            }
            Self::GoogleSearchCall { arguments, .. } => {
                let queries = arguments
                    .get("queries")
                    .and_then(serde_json::Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(serde_json::Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                format!("[interactions google_search] {queries}")
            }
            Self::GoogleSearchResult { result, .. } => {
                format!("[interactions google_search_result] {result}")
            }
            Self::UrlContextCall { arguments, .. } => {
                let urls = arguments
                    .get("urls")
                    .and_then(serde_json::Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(serde_json::Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                format!("[interactions url_context] {urls}")
            }
            Self::UrlContextResult { result, .. } => {
                format!("[interactions url_context_result] {result}")
            }
            Self::ModelOutput { content }
            | Self::UserInput { content }
            | Self::SystemInput { content } => content
                .iter()
                .filter_map(InteractionContent::as_text)
                .collect::<Vec<_>>()
                .join("\n"),
            Self::Thought { summary, .. } => summary
                .iter()
                .filter_map(InteractionContent::as_text)
                .collect::<Vec<_>>()
                .join("\n"),
            Self::FunctionCall { name, .. } => format!("[interactions function_call] {name}"),
            Self::FunctionResult { name, call_id, .. } => {
                format!(
                    "[interactions function_result] {}",
                    name.as_deref().unwrap_or(call_id.as_str())
                )
            }
            Self::Other => String::new(),
        }
    }
}

/// Interaction lifecycle status.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionStatus {
    #[default]
    InProgress,
    Completed,
    RequiresAction,
    Failed,
    Cancelled,
    Incomplete,
    #[serde(other)]
    Unknown,
}

/// Per-modality token breakdown returned inside `InteractionUsage`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModalityTokenCount {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
}

/// Token usage counters on `/v1beta/interactions`.
///
/// Primary field names follow the OpenAPI reference and live wire responses (`total_*`,
/// plus `*_by_modality` breakdowns); fallback fields accept legacy names (`input_tokens`,
/// `output_tokens`, `thoughts_tokens`, `tool_use_input_tokens`, `cached_tokens`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionUsage {
    #[serde(default)]
    pub total_input_tokens: Option<u64>,
    #[serde(default)]
    pub initial_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_tokens_by_modality: Vec<ModalityTokenCount>,
    #[serde(default)]
    pub total_cached_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cached_tokens_by_modality: Vec<ModalityTokenCount>,
    #[serde(default)]
    pub total_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_tokens_by_modality: Vec<ModalityTokenCount>,
    #[serde(default)]
    pub total_tool_use_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_use_tokens_by_modality: Vec<ModalityTokenCount>,
    #[serde(default)]
    pub total_thought_tokens: Option<u64>,
    #[serde(default)]
    pub total_tokens: Option<u64>,
    #[serde(default)]
    pub grounding_tool_count: Option<u64>,
    // Fallback names seen in legacy docs.
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub cached_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub tool_use_input_tokens: Option<u64>,
    #[serde(default)]
    pub thoughts_tokens: Option<u64>,
}

impl InteractionUsage {
    /// Convert to provider-agnostic [`TokenUsage`], preferring `total_*` fields
    /// and falling back to legacy field names when primary fields are absent.
    pub fn to_token_usage(&self) -> TokenUsage {
        let base_input = self
            .total_input_tokens
            .or(self.initial_input_tokens)
            .or(self.input_tokens)
            .unwrap_or(0);
        let tool_use = self
            .total_tool_use_tokens
            .or(self.tool_use_input_tokens)
            .unwrap_or(0);
        let reasoning = self
            .total_thought_tokens
            .or(self.thoughts_tokens)
            .unwrap_or(0);
        let output = self
            .total_output_tokens
            .or(self.output_tokens)
            .unwrap_or(0);
        let completion = output.saturating_add(reasoning);
        // Live wire responses report `total_tool_use_tokens` separately from
        // `total_input_tokens` (total_tokens = total_input_tokens + total_tool_use_tokens
        // + total_output_tokens + total_thought_tokens).
        let prompt = base_input.saturating_add(tool_use);
        let total = self
            .total_tokens
            .unwrap_or_else(|| prompt.saturating_add(completion));
        let cached = self
            .total_cached_tokens
            .or(self.cached_tokens)
            .unwrap_or(0)
            .min(prompt);
        TokenUsage {
            prompt_tokens: u32::try_from(prompt).unwrap_or(u32::MAX),
            completion_tokens: u32::try_from(completion).unwrap_or(u32::MAX),
            total_tokens: u32::try_from(total).unwrap_or(u32::MAX),
            reasoning_tokens: u32::try_from(reasoning).unwrap_or(u32::MAX),
            cached_prompt_tokens: u32::try_from(cached).unwrap_or(u32::MAX),
            cache_creation_prompt_tokens: 0,
            cache_creation_5m_input_tokens: 0,
            cache_creation_1h_input_tokens: 0,
        }
    }
}

/// First-party `/v1beta/interactions` error detail (`{"code": "<snake_case>", "message": "..."}`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionErrorDetail {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

/// Non-streaming HTTP error envelope (`{"error": {"message": "...", "code": "..."}}`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionErrorBody {
    pub error: InteractionErrorDetail,
}

/// Unary `Interaction` object (also embedded inside `interaction.created` / `interaction.completed`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InteractionResponse {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub status: Option<InteractionStatus>,
    #[serde(default)]
    pub steps: Vec<Step>,
    #[serde(default)]
    pub usage: Option<InteractionUsage>,
    #[serde(default)]
    pub error: Option<InteractionErrorDetail>,
}

/// Incremental `delta` payload inside SSE `step.delta` events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StepDelta {
    Text {
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        annotations: Vec<InteractionAnnotation>,
    },
    ThoughtSummary {
        #[serde(default)]
        content: Option<InteractionContent>,
        #[serde(default)]
        text: Option<String>,
    },
    ThoughtSignature {
        #[serde(default)]
        signature: String,
    },
    ArgumentsDelta {
        #[serde(default)]
        arguments: String,
    },
    CodeExecutionCall {
        #[serde(default)]
        arguments: Option<serde_json::Value>,
        #[serde(default)]
        signature: Option<String>,
    },
    CodeExecutionResult {
        #[serde(default)]
        result: Option<serde_json::Value>,
        #[serde(default)]
        is_error: Option<bool>,
        #[serde(default)]
        signature: Option<String>,
    },
    GoogleSearchCall {
        #[serde(default)]
        arguments: Option<serde_json::Value>,
        #[serde(default)]
        signature: Option<String>,
    },
    GoogleSearchResult {
        #[serde(default)]
        result: Option<serde_json::Value>,
        #[serde(default)]
        is_error: Option<bool>,
        #[serde(default)]
        signature: Option<String>,
    },
    UrlContextCall {
        #[serde(default)]
        arguments: Option<serde_json::Value>,
        #[serde(default)]
        signature: Option<String>,
    },
    UrlContextResult {
        #[serde(default)]
        result: Option<serde_json::Value>,
        #[serde(default)]
        is_error: Option<bool>,
        #[serde(default)]
        signature: Option<String>,
    },
    #[serde(other)]
    Other,
}

/// Post-2026-06-08 Interactions SSE event envelope.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InteractionsSseEvent {
    #[serde(default)]
    pub event_type: String,
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub index: Option<usize>,
    #[serde(default)]
    pub step: Option<Step>,
    #[serde(default)]
    pub delta: Option<StepDelta>,
    #[serde(default)]
    pub interaction: Option<InteractionResponse>,
    #[serde(default)]
    pub status: Option<InteractionStatus>,
    #[serde(default)]
    pub usage: Option<InteractionUsage>,
    #[serde(default)]
    pub step_usage: Option<InteractionUsage>,
    #[serde(default)]
    pub error: Option<InteractionErrorDetail>,
}
