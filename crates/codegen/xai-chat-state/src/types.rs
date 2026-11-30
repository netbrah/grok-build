//! Shared domain types for the chat state actor.

use std::collections::BTreeSet;
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};
use xai_grok_sampling_types::{ConversationItem, SamplingConfig};

/// Canonical marker for an injected memory-context block. Shared by emitter and upsert/detection.
/// A drift would silently break dedup and let blocks accumulate in the prompt prefix.
/// Assumes the literal never appears in a system prompt except as an injected block.
pub const MEMORY_CONTEXT_OPEN_TAG: &str = "<memory-context>";

/// Closing tag paired with [`MEMORY_CONTEXT_OPEN_TAG`].
pub const MEMORY_CONTEXT_CLOSE_TAG: &str = "</memory-context>";

/// Configuration for the ChatStateActor at spawn time.
#[derive(Debug, Clone)]
pub struct ChatStateConfig {
    /// Initial conversation items to populate the state with.
    pub initial_conversation: Vec<ConversationItem>,
    /// Sampling configuration (model, context window, etc.).
    pub sampling_config: SamplingConfig,
}

/// Immutable snapshot of the actor's state (for forking, rewind).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatStateSnapshot {
    /// The full conversation history.
    pub conversation: Vec<ConversationItem>,
    /// Current sampling configuration.
    pub sampling_config: SamplingConfig,
    /// Current prompt index (incremented per user turn).
    pub prompt_index: usize,
    /// Accumulated token usage.
    pub total_tokens: u64,
    /// Bytes/4 estimate of the conversation as of the last `record_token_usage`.
    /// `0` means unknown (pre-field snapshot); restore re-estimates instead.
    #[serde(default)]
    pub estimate_at_last_response: u64,
    /// File paths the agent has edited.
    pub agent_edited_paths: BTreeSet<String>,
    /// Cached prompt texts for rewind preview.
    pub prompt_texts: Vec<String>,
    /// Timestamp when the current stream started (epoch ms).
    pub stream_start_ms: Option<i64>,
    /// Timestamp when the current turn started (epoch ms).
    pub turn_start_ms: Option<i64>,
    /// Prompt index at which the last compaction occurred.
    pub last_compaction_prompt_index: Option<usize>,
    /// Opaque credential secrets (API key, optional extra auth, client version).
    #[serde(default)]
    pub credentials: Credentials,
}

/// Metadata for session notifications (timing info).
#[derive(Debug, Clone)]
pub struct NotificationMeta {
    /// Timestamp when the current stream started (epoch ms).
    pub stream_start_ms: Option<i64>,
    /// Timestamp when the current turn started (epoch ms).
    pub turn_start_ms: Option<i64>,
}

/// Configuration for tool-result pruning.
/// Soft trim keeps head + tail; hard clear replaces entirely.
#[derive(Debug, Clone)]
pub struct PruningConfig {
    /// Whether pruning is enabled.
    pub enabled: bool,
    /// Number of recent turns whose tool results are never pruned.
    pub keep_last_n_turns: usize,
    /// Character threshold above which old tool results are soft-trimmed.
    pub soft_trim_threshold: usize,
    /// Characters to keep from the start of a soft-trimmed result.
    pub soft_trim_head: usize,
    /// Characters to keep from the end of a soft-trimmed result.
    pub soft_trim_tail: usize,
    /// Turn age after which tool results are hard-cleared (replaced with placeholder).
    pub hard_clear_age_turns: usize,
}

impl Default for PruningConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            keep_last_n_turns: 3,
            soft_trim_threshold: 4000,
            soft_trim_head: 1500,
            soft_trim_tail: 1500,
            hard_clear_age_turns: 10,
        }
    }
}

/// Where the session's current api_key came from.
/// Determines whether the key can be refreshed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthType {
    /// From AuthManager (grok login, OIDC, external binary). Refreshable.
    #[default]
    SessionToken,
    /// From user config ([model.*] api_key, env_key, XAI_API_KEY). Not refreshable.
    ApiKey,
}

/// Credential/secret fields that the actor stores opaquely.
/// Not part of secret-free `SamplingConfig`. The actor stores and returns them — it never interprets them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Credentials {
    /// API key for authentication.
    pub api_key: Option<String>,
    /// Whether this is a session token (refreshable) or user-provided api key.
    #[serde(default)]
    pub auth_type: AuthType,
    /// Optional extra auth material forwarded with requests when present.
    pub alpha_test_key: Option<String>,
    /// Client version string.
    pub client_version: Option<String>,
}

/// The messages captured during a single conversation turn.
///
/// Produced by `TakeTurnMessages` after a `BeginTurnCapture`/message-push cycle.
#[derive(Debug, Clone)]
pub struct TurnCapture {
    /// The ordered sequence of messages appended during this turn.
    pub messages: Vec<ConversationItem>,
    /// Whether compaction (conversation replacement) occurred mid-turn.
    pub compaction_occurred: bool,
}

/// Item counts for a conversation, broken down by role.
/// Avoids cloning the conversation when only role counts and total length are needed.
#[derive(Debug, Clone, Default)]
pub struct ConversationCounts {
    /// Total number of items in the conversation.
    pub total: usize,
    /// Number of `User` items.
    pub user: usize,
    /// Number of `Assistant` items.
    pub assistant: usize,
    /// Number of `ToolResult` items.
    pub tool_result: usize,
    /// Number of `Discovery` items — `tool_search_call` / `tool_search_output`
    /// halves, counted separately (a complete pair is 2).
    ///
    /// This one is deliberately surfaced where `System` / `BackendToolCall` /
    /// `Reasoning` are not: the pair is the provider's own record of which tools it
    /// has loaded for this session (A-26), so an operator debugging a
    /// "the model claims a tool it was never given" desync needs to see whether the
    /// history still carries it.
    pub discovery: usize,
}

#[derive(Clone)]
pub struct RequestTransportBinding {
    pub config: SamplingConfig,
    pub credentials: Credentials,
}

impl std::fmt::Debug for RequestTransportBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestTransportBinding")
            .field("model", &self.config.model)
            .field("base_url", &self.config.base_url)
            .field("api_backend", &self.config.api_backend)
            .finish_non_exhaustive()
    }
}

/// Memory-only owner capability backed by an actor-issued seal.
#[derive(Clone, PartialEq, Eq)]
pub struct NativeHistoryOwnerToken {
    seal: xai_grok_sampling_types::conversation::native_search_history::NativeHistoryIssuedSeal,
}

impl NativeHistoryOwnerToken {
    pub(crate) fn new(
        seal: xai_grok_sampling_types::conversation::native_search_history::NativeHistoryIssuedSeal,
    ) -> Self {
        Self { seal }
    }
    pub(crate) fn seal(
        &self,
    ) -> &xai_grok_sampling_types::conversation::native_search_history::NativeHistoryIssuedSeal
    {
        &self.seal
    }
    pub(crate) fn actor_instance(&self) -> u64 {
        self.seal.actor_nonce()
    }
    pub(crate) fn lineage(&self) -> &str {
        self.seal.lineage()
    }
    pub(crate) fn run(&self) -> u64 {
        self.seal.run()
    }
}

impl std::fmt::Debug for NativeHistoryOwnerToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeHistoryOwnerToken")
            .field("seal", &self.seal)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct NativeHistoryOwnerGuard {
    token: NativeHistoryOwnerToken,
}

impl NativeHistoryOwnerGuard {
    pub(crate) fn new(token: NativeHistoryOwnerToken) -> Self {
        Self { token }
    }
    pub fn token(&self) -> NativeHistoryOwnerToken {
        self.token.clone()
    }
}

impl Drop for NativeHistoryOwnerGuard {
    fn drop(&mut self) {
        self.token.seal.finish();
    }
}

/// Why the caller is building: send-only, owning primary, or switch-store.
///
/// `SendOnly` carries no token because it grants no durable write authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeHistoryEntryIntent {
    SendOnly,
    OwningPrimary(NativeHistoryOwnerToken),
    SwitchStore(NativeHistoryOwnerToken),
}

/// The explicitly captured requirement/intent a bound build must carry.
///
/// Host-only and never serialized. Presence is a captured decision; absence on
/// the candidates means *uncaptured transport input*, which is not Inactive.
#[derive(Clone, PartialEq, Eq)]
pub struct NativeHistoryEntry {
    requirement:
        xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement,
    intent: NativeHistoryEntryIntent,
}

impl NativeHistoryEntry {
    pub fn captured(
        requirement: xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement,
        intent: NativeHistoryEntryIntent,
    ) -> Self {
        Self {
            requirement,
            intent,
        }
    }

    pub fn requirement(
        &self,
    ) -> xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement
    {
        self.requirement
    }

    pub fn intent(&self) -> &NativeHistoryEntryIntent {
        &self.intent
    }

    pub fn send_only(
        requirement: xai_grok_sampling_types::conversation::native_search_history::NativeHistoryRequirement,
    ) -> Self {
        Self::captured(requirement, NativeHistoryEntryIntent::SendOnly)
    }
}

impl std::fmt::Debug for NativeHistoryEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeHistoryEntry")
            .field("requirement", &self.requirement)
            .field("intent", &self.intent)
            .finish()
    }
}

#[derive(Debug, Clone, Default)]
pub struct SamplingFieldPatch {
    pub context_window: Option<NonZeroU64>,
    pub max_completion_tokens: Option<Option<u32>>,
    pub model: Option<String>,
    pub reasoning_effort: Option<Option<xai_grok_sampling_types::ReasoningEffort>>,
    pub ultra_wire_effort: Option<Option<xai_grok_sampling_types::ReasoningEffort>>,
    pub supports_search_tool: Option<bool>,
}

/// Info returned when auto-compact threshold is exceeded.
#[derive(Debug, Clone)]
pub struct AutoCompactTrigger {
    /// Current total token count.
    pub total_tokens: u64,
    /// Model's context window size.
    pub context_window: NonZeroU64,
    /// Current utilization as a percentage (0–100).
    pub utilization_percent: u8,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_round_trips_through_serde_json() {
        let snapshot = ChatStateSnapshot {
            conversation: vec![],
            sampling_config: SamplingConfig {
                base_url: "https://api.example.com".to_string(),
                mtls_cert_dir: None,
                model: "test-model".to_string(),
                max_completion_tokens: None,
                temperature: None,
                top_p: None,
                max_retries: Some(6),
                rate_limit_retry_threshold: Some(4),
                api_backend: Default::default(),
                extra_headers: Default::default(),
                conversation_group_id: None,
                query_params: Default::default(),
                env_http_headers: Default::default(),
                context_window: NonZeroU64::new(128_000).unwrap(),
                reasoning_effort: None,
                ultra_wire_effort: None,
                stream_tool_calls: None,
                cache_ttl: None,
                thinking_replay: None,
                top_k: None,
                stop_sequences: None,
                disable_parallel_tool_use: None,
                tool_cache_breakpoint: None,
                supports_search_tool: false,
                provably_non_xai: true,
                server_tools: None,
                mcp_servers: None,
                mcp_toolset_server: None,
            },
            prompt_index: 0,
            total_tokens: 0,
            estimate_at_last_response: 0,
            agent_edited_paths: BTreeSet::new(),
            prompt_texts: vec![],
            stream_start_ms: None,
            turn_start_ms: None,
            last_compaction_prompt_index: None,
            credentials: Credentials::default(),
        };

        let json = serde_json::to_string(&snapshot).expect("serialize");
        let deserialized: ChatStateSnapshot = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(deserialized.prompt_index, 0);
        assert_eq!(deserialized.total_tokens, 0);
        assert!(deserialized.conversation.is_empty());
        assert!(deserialized.agent_edited_paths.is_empty());
        assert!(deserialized.last_compaction_prompt_index.is_none());
        assert_eq!(deserialized.sampling_config.max_retries, Some(6));
        assert_eq!(
            deserialized.sampling_config.rate_limit_retry_threshold,
            Some(4)
        );
    }

    #[test]
    fn snapshot_round_trips_with_data() {
        use xai_grok_sampling_types::ConversationItem;

        let snapshot = ChatStateSnapshot {
            conversation: vec![
                ConversationItem::system("You are a helpful assistant."),
                ConversationItem::user("Hello!"),
                ConversationItem::assistant("Hi there!"),
            ],
            sampling_config: SamplingConfig {
                base_url: "https://api.example.com".to_string(),
                mtls_cert_dir: None,
                model: "grok-3".to_string(),
                max_completion_tokens: Some(4096),
                temperature: Some(0.7),
                top_p: None,
                max_retries: None,
                rate_limit_retry_threshold: None,
                api_backend: Default::default(),
                extra_headers: Default::default(),
                conversation_group_id: None,
                query_params: Default::default(),
                env_http_headers: Default::default(),
                context_window: NonZeroU64::new(128_000).unwrap(),
                reasoning_effort: None,
                ultra_wire_effort: None,
                stream_tool_calls: None,
                cache_ttl: None,
                thinking_replay: None,
                top_k: None,
                stop_sequences: None,
                disable_parallel_tool_use: None,
                tool_cache_breakpoint: None,
                supports_search_tool: false,
                provably_non_xai: true,
                server_tools: None,
                mcp_servers: None,
                mcp_toolset_server: None,
            },
            prompt_index: 5,
            total_tokens: 1234,
            estimate_at_last_response: 900,
            agent_edited_paths: BTreeSet::from([
                "src/main.rs".to_string(),
                "src/lib.rs".to_string(),
            ]),
            prompt_texts: vec!["first prompt".to_string(), "second prompt".to_string()],
            stream_start_ms: Some(1234567890),
            turn_start_ms: Some(1234567800),
            last_compaction_prompt_index: Some(2),
            credentials: Credentials::default(),
        };

        let json = serde_json::to_string(&snapshot).expect("serialize");
        let deserialized: ChatStateSnapshot = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(deserialized.prompt_index, 5);
        assert_eq!(deserialized.total_tokens, 1234);
        assert_eq!(deserialized.conversation.len(), 3);
        assert_eq!(deserialized.agent_edited_paths.len(), 2);
        assert_eq!(deserialized.prompt_texts.len(), 2);
        assert_eq!(deserialized.stream_start_ms, Some(1234567890));
        assert_eq!(deserialized.turn_start_ms, Some(1234567800));
        assert_eq!(deserialized.last_compaction_prompt_index, Some(2));
    }
}
