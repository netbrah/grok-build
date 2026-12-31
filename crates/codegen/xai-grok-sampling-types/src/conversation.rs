//! API-agnostic conversation representation.
//!
//! The types here capture a superset of what the backends accept, so a caller can switch between them by configuration.
//! Each backend owns its own wire conversion in a sibling module.

mod chat_completions;
mod gemini;
mod messages;
pub mod local_tool_search_guard;
pub mod native_search_history;
pub mod outbound_lint;
pub mod projection;
mod responses;
mod rules_generated;
pub mod tool_name;
pub mod tool_search;

pub use chat_completions::{conversation_item_to_chat_message, conversation_to_chat_messages};
pub use gemini::{
    build_generate_content_request, is_thinking_level_model, rewrite_const_as_enum,
    same_gemini_model, thinking_config,
};
pub use tool_search::classify_messages_client_search_calls;
pub use messages::{
    TOOL_SEARCH_CARRIER_NAME, build_messages_request, has_non_raw_messages_discovery,
    messages_server_discovery_raw_round_trips,
};
pub use responses::{
    DeclaredToolSurface, SearchAdmission, TOOL_SEARCH_DECLARATION_TYPE,
    debug_assert_namespaced_tools_are_codex, extra_tool_entries, extra_tool_entries_for_route,
    patch_reasoning_empty_ids, patch_reasoning_text_types, response_to_conversation_items,
    splice_responses_extra_tools,
};
// Not in the crate's public API: nothing outside this crate calls it (AGENTS §7, keep crate
// API surfaces small). The surface half of an admission is meant to come from
// `SearchAdmission::for_row`, not from a hand-computed call, so the only reader left is
// `projection`'s test module — hence `#[cfg(test)]`, which keeps a re-export nothing in `src/`
// consumes from warning `unused_imports` in every production build of this crate.
#[cfg(test)]
pub(crate) use responses::has_searchable_tools;
pub use tool_name::{
    FLAT_TOOL_NAME_DELIMITER, MCP_NAMESPACE_PREFIX, NameResolutionError, Resolution, ToolName,
    ToolResolutionMap, WireToolName, catalog_key_from_mcp_namespace, executed_catalog_key,
    flat_tool_name,
    hosted_mcp_combined_len, hosted_mcp_name_within_budget, mcp_namespace_for_server,
    namespace_tools_description, parse_flat_tool_name, project_stored_tool_call_name,
    split_mcp_catalog_key,
};

use std::sync::Arc;

const STRUCTURED_OUTPUT_SCHEMA_NAME: &str = "structured_output";

/// Truncate to at most `max_bytes`, walking back to a char boundary.
/// Plain `&s[..n]` panics when `n` lands inside a multi-byte character, which tool-call arguments routinely contain.
/// Public because `xai-grok-shell` calls it.
pub fn truncate_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let Some(prefix) = s.get(..end) else {
        return "";
    };
    prefix
}

/// A provider that validates `function.arguments` rejects the whole request, so one malformed call from an earlier turn breaks every turn after it.
/// The matching `tool_result` keeps the original text, so the model can recover.
fn sanitize_tool_arguments(id: &str, name: &str, arguments: Arc<str>) -> Arc<str> {
    // `IgnoredAny` avoids building a DOM on a path that runs for every call.
    if serde_json::from_str::<serde::de::IgnoredAny>(&arguments).is_err() {
        tracing::warn!(
            tool_call_id = id,
            tool_name = name,
            args_preview = truncate_bytes(&arguments, 200),
            "Tool call has invalid JSON arguments; replacing with {{}} to prevent provider 400"
        );
        Arc::<str>::from("{}")
    } else {
        arguments
    }
}

use serde::{Deserialize, Serialize};
use schemars::JsonSchema;

use crate::rs;
use crate::tool_overrides::{ToolOverrides, WebSearchOptions, XSearchOptions, drop_empty};
use crate::types::{
    ChatCompletionRequest, ChatContentBlock, ChatRequestMessage, ChatResponseMessage, FinishReason,
    ImageUrl, MessageContent, Role, ToolCallRequest, ToolChoice, ToolDefinition, TraceContext,
    Usage,
};

// ============================================================================
// Core Conversation Types
// ============================================================================

/// Storage wrapper for a `Reasoning` item (XW-ENC-AFFINITY-1, apex-mf6).
///
/// Carries the mint provenance beside the item: `mint_tag` records the
/// `x-litellm-tags` pin the client sent when this item's ciphertext was
/// minted (`None` = minted untagged). Store-side only — never a wire field
/// (the Responses wire 400s unknown fields; the wire projection is ours) —
/// and it serializes into the chat_history.jsonl storage form with a serde
/// default, so pre-mf6 (legacy) records load as `None`. A mint-`None`
/// item re-serializes byte-identical to the pre-mf6 bare shape
/// (`skip_serializing_if`), which the T0 as_value anchors depend on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReasoningItemStore {
    #[serde(flatten)]
    pub item: rs::ReasoningItem,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mint_tag: Option<String>,
    /// Wire backend that minted `item.encrypted_content` (`None` = unknown/legacy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_backend: Option<crate::ApiBackend>,
    /// Opaque Anthropic `redacted_thinking` payload (`data`). Store-side only —
    /// omitted when `None` so items without it serialize byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted_thinking: Option<String>,
}

impl std::ops::Deref for ReasoningItemStore {
    type Target = rs::ReasoningItem;
    fn deref(&self) -> &Self::Target {
        &self.item
    }
}

impl std::ops::DerefMut for ReasoningItemStore {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.item
    }
}

impl From<rs::ReasoningItem> for ReasoningItemStore {
    fn from(item: rs::ReasoningItem) -> Self {
        Self {
            item,
            mint_tag: None,
            source_backend: None,
            redacted_thinking: None,
        }
    }
}

/// The deployment-affinity pin header (XW-ENC-AFFINITY-1, apex-mf6): the
/// `x-litellm-tags` extra header on a model row names the encryption
/// boundary (tag set) the row's deployments share. An empty-string value
/// is the operator's unpin toggle and is normalized to `None` at every
/// call site (never a pin).
pub const ENC_AFFINITY_PIN_HEADER: &str = "x-litellm-tags";

/// The send-time gate's verdict for one ciphertext-bearing item
/// (XW-ENC-AFFINITY-1, apex-mf6, design §3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncAffinityVerdict {
    /// Pin present and the item minted under exactly that pin: the
    /// ciphertext is boundary-compatible — deterministic retain.
    Retain,
    /// Neither pin nor mint: no boundary information at all — retain
    /// optimistically (same-boundary odds 33–100% depending on group
    /// fan-out; the reactive strip-fallback covers a wrong bet).
    RetainOptimistic,
    /// A known mismatch — pin present with the mint other/absent, or the
    /// mint present under an absent pin (deliberate unpin): strip the
    /// ciphertext (don't gamble).
    Strip,
}

/// The deployment-affinity gate (XW-ENC-AFFINITY-1, apex-mf6, design §3.2):
/// may a ciphertext minted under `mint_tag` ride a request whose target
/// row carries pin `pin`? Exact-string comparison only (N-3: no
/// case-folding — a re-spelled pin degrades to the safe STRIP arm).
pub fn enc_affinity_gate(pin: Option<&str>, mint_tag: Option<&str>) -> EncAffinityVerdict {
    match (pin, mint_tag) {
        (Some(pin), Some(mint)) if pin == mint => EncAffinityVerdict::Retain,
        (Some(_), Some(_)) => EncAffinityVerdict::Strip,
        (Some(_), None) => EncAffinityVerdict::Strip,
        (None, Some(_)) => EncAffinityVerdict::Strip,
        (None, None) => EncAffinityVerdict::RetainOptimistic,
    }
}

/// Send-time affinity gate walk (XW-ENC-AFFINITY-1, apex-mf6, design
/// §3.2): per `Reasoning` item carrying ciphertext, consult
/// [`enc_affinity_gate`] with the item's `mint_tag` and the target row's
/// pin; the STRIP arm removes the `encrypted_content` field in place
/// (field-level — id + summary survive). `CodexRawInput` carrier
/// ciphertext is RETAIN-ONLY: it is counted (`carriers_retained`) but
/// never mutated — a stripped carrier payload would 400
/// (`missing_required_parameter`) unrecoverably (the sdd-71
/// carrier-survival invariant), and the reactive fallback excludes
/// carriers for the same reason. Items without ciphertext are unchanged.
/// Returns `(stripped, retained, carriers_retained)`.
pub fn apply_enc_affinity_gate(
    items: &mut [ConversationItem],
    pin: Option<&str>,
) -> (usize, usize, usize) {
    let mut stripped = 0;
    let mut retained = 0;
    let mut carriers = 0;
    for item in items.iter_mut() {
        match item {
            ConversationItem::Reasoning(r) if r.item.encrypted_content.is_some() => {
                match enc_affinity_gate(pin, r.mint_tag.as_deref()) {
                    EncAffinityVerdict::Strip => {
                        r.item.encrypted_content = None;
                        stripped += 1;
                    }
                    EncAffinityVerdict::Retain | EncAffinityVerdict::RetainOptimistic => {
                        retained += 1;
                    }
                }
            }
            // Reasoning with no ciphertext: nothing to gate (the guarded arm above
            // took every item that had any).
            ConversationItem::Reasoning(_) => {}
            ConversationItem::BackendToolCall(b) => {
                if let BackendToolKind::CodexRawInput(raw) = &b.kind
                    && raw.raw.get("encrypted_content").is_some()
                {
                    carriers += 1;
                }
            }
            // A client-authored discovery item carries no `encrypted_content`: the
            // pair is a call + a tool list, not ciphertext. Named rather than
            // counted-as-carrier on purpose — this gate is not the place that would
            // ever mutate those bytes even if a provider minted a ciphertext-bearing
            // discovery item (wire invariant 6: opaque handles are never rewritten).
            ConversationItem::Discovery { .. } => {}
            // Neither item can hold ciphertext.
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::ToolResult(_) => {}
        }
    }
    (stripped, retained, carriers)
}

/// Bulk strip every `Reasoning` item's ciphertext (XW-ENC-AFFINITY-1,
/// apex-mf6, design §3.3 — the reactive strip-fallback's request-side
/// payload mutation). Field-level (the items survive with id + summary),
/// carriers EXCLUDED (retain-only — a stripped carrier payload is an
/// unrecoverable 400). Idempotent: a second call finds nothing (the
/// no-loop guard the retry arm relies on). Returns the items stripped.
pub fn strip_reasoning_encrypted_content(items: &mut [ConversationItem]) -> usize {
    let mut stripped = 0;
    for item in items.iter_mut() {
        if let ConversationItem::Reasoning(r) = item
            && r.item.encrypted_content.is_some()
        {
            r.item.encrypted_content = None;
            stripped += 1;
        }
    }
    stripped
}

/// Mint stamp (XW-ENC-AFFINITY-1, apex-mf6, design §3.1): record the pin
/// the client sent (or `None` — never an empty string) on every `Reasoning`
/// item and `CodexRawInput` carrier of a response, at mint time (the
/// request-task Completed branch, before the Completed event). Store-side
/// provenance only — the send-time gate and the switch projector consult
/// it later.
pub fn stamp_reasoning_mint_tag(items: &mut [ConversationItem], pin: Option<&str>) {
    for item in items.iter_mut() {
        match item {
            ConversationItem::Reasoning(r) => r.mint_tag = pin.map(str::to_owned),
            ConversationItem::BackendToolCall(b) => {
                if let BackendToolKind::CodexRawInput(raw) = &mut b.kind {
                    raw.mint_tag = pin.map(str::to_owned);
                }
            }
            // No mint tag on a discovery item: it carries no ciphertext, so there is
            // no mint domain to record, and stamping a field into `raw` would rewrite
            // provider bytes (wire invariant 6) and break the byte-exact replay the
            // variant exists to guarantee.
            ConversationItem::Discovery { .. } => {}
            // Items with no ciphertext and no provenance field.
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::ToolResult(_) => {}
        }
    }
}

/// A single item in a conversation, the unified internal representation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationItem {
    /// System instructions/prompt
    System(SystemItem),
    /// User input message
    User(UserItem),
    /// Assistant response
    Assistant(AssistantItem),
    /// Tool/function result
    ToolResult(ToolResultItem),
    /// A tool call executed server-side by the backend agentic sampler.
    /// The client does not execute these; the server already ran them and fed results into the model's context.
    /// Persisted to chat_history.jsonl for session replay/fork; Sent back to the Responses API as input items for context continuity; Rendered by the pager (search queries, sources, etc.).
    BackendToolCall(BackendToolCallItem),
    /// A reasoning item from the Responses API, stored as a sibling of the assistant message so that: N parallel `tco_*` reasoning items (one per backend tool call) round-trip losslessly without last-write-wins clobbering; The interleaved order of `[reasoning, tool_call, reasoning, ..., message]` produced by the model stays byte-stable across turns. That stability is what lets the server-side prefix KV-cache hit.
    /// Wraps [`ReasoningItemStore`] (the `rs::ReasoningItem` + the
    /// XW-ENC-AFFINITY-1 mint provenance) so no field is dropped on the
    /// way through and the mint tag round-trips with the storage form.
    Reasoning(ReasoningItemStore),
    /// One native tool-discovery item (`tool_search_call` or
    /// `tool_search_output`), held verbatim (apex-waj.1, variant per apex-waj.18).
    ///
    /// WHY A VARIANT AND NOT A FIELD (ruling:
    /// `plans/harness/hosted-tool-search/ratchet-capture/RULING-apex-waj-18-ir-shape.md`):
    /// the provider reads `tool_search_output` back out of the conversation history
    /// and reconstructs the loaded tool set SERVER-side (A-26, measured in
    /// `ratchet-capture/captures/2026-09-25-ratchet-live/wire2-live3/req-004.json`:
    /// 12 tools sent, 14 echoed, and the two extras appear ONLY inside that item).
    /// A payload that can ride along silently inside another item can therefore be
    /// dropped silently, and the corruption is invisible on our side — the provider
    /// simply behaves as though different tools exist. A variant forces every
    /// consumer to decide; an `Option<ToolDiscovery>` field does not.
    ///
    /// A-26 is binding on every arm that sees this variant: NEVER strip or drop a
    /// discovery item on any path (persist, compact, project, switch, encode,
    /// render). An arm that discards one must be a deliberate, commented, tested
    /// decision.
    ///
    /// SHAPE: `item` is a NAMED FIELD, not a newtype payload. This enum is
    /// internally tagged on `type`, and [`tool_search::ToolSearchItem`] serialises
    /// its provider bytes verbatim — bytes that already carry `type`. A flattened
    /// newtype would therefore emit two `type` keys, and a reader that has parsed
    /// the line into a `Value` keeps only the LAST one (the provider's tag), so the
    /// row no longer names a known variant and `chat_history.jsonl`'s `skip_line`
    /// loses that half of the pair with nothing but a warning. Pinned by
    /// `tool_search::tests::a_newtype_discovery_variant_would_emit_two_type_tags_and_a_loader_would_drop_them`.
    ///
    /// The bytes are handles, not content (wire invariant 6): the ids (`tsc_*`,
    /// `tso_*`) and the `call_id` join key are copied, never rewritten.
    Discovery { item: tool_search::ToolSearchItem },
}

/// System message content
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemItem {
    pub content: Arc<str>,
    /// `Primary` is omitted on write and filled in when absent, so the leading prompt serializes as it did before this field existed.
    #[serde(
        default = "SyntheticReason::primary",
        skip_serializing_if = "SyntheticReason::is_primary"
    )]
    pub synthetic_reason: SyntheticReason,
}

/// Origin of a `UserItem` or `SystemItem`: typed by the user, the request's system prompt, or synthesized by the runtime for one of the listed reasons.
/// Stored so downstream code (pruning, replay, analytics) can tell synthetic injections from real input without parsing message text.
/// The two non-synthetic origins ([`Self::Human`], [`Self::Primary`]) live here so the field is never optional; each item type defaults to its own when the field is absent.
/// The wire field name stays `synthetic_reason` so old clients keep reading new sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyntheticReason {
    /// Typed by the user.
    #[default]
    Human,
    /// The system prompt that opens the conversation, ahead of every other item.
    Primary,
    /// Metadata injected by the compaction pipeline (e.g., re-read file contents).
    CompactionMeta,
    /// Runtime-injected `<system-reminder>` message.
    SystemReminder,
    /// Continue reminder after a salvaged Length truncation.
    /// Distinct from [`Self::SystemReminder`] so report assembly joins segments around exactly this reminder and no other.
    LengthContinue,
    /// Project-level instruction message (AGENTS.md / CLAUDE.md) injected at session spawn.
    /// Invariant: once placed, never replaced (replacing it would bust the KV-cache prefix).
    ProjectInstructions,
    /// Injected by the auto-continue logic after compaction so the agent keeps working.
    AutoContinue,
    /// Injected by the auto-recovery logic after a transient tool failure to retry the operation.
    AutoRecovery,
    /// User-initiated mid-turn interjection sent via Ctrl+Enter while the model was actively running.
    /// Injected between tool batches so the model sees it as steering context without canceling the turn.
    Interjection,
    /// Model-authored input sent by another agent.
    #[serde(alias = "parent_agent_message")]
    AgentMessage,
    /// Auto-wake synthetic prompt injected when a background bash task completed.
    /// Wakes the agent for a new turn.
    TaskCompleted,
    /// Auto-wake synthetic prompt injected when a background subagent completed.
    /// Wakes the agent for a new turn.
    SubagentCompleted,
    /// Idle-gated notification drain: batched monitor events and/or bash task completions drained when the session is idle.
    /// Wakes the agent.
    NotificationDrain,
    /// Goal orchestrator summary turn.
    /// The goal system triggers a model turn so it can print visible progress.
    /// Wakes the agent.
    GoalSummary,
    /// Goal-achievement classifier nudge injected after the classifier rejects an `update_goal(completed: true)` attempt.
    /// Wakes the agent with a "not yet achieved — keep working" reminder pointing at the persisted details file.
    GoalClassifierNudge,
    /// Scheduled task (`/loop`) prompt fired by the scheduler.
    /// Wakes the agent.
    SchedulerFired,
    /// Feedback from a `Stop`/`SubagentStop` hook that blocked the agent from stopping.
    /// Injected in-turn so the model keeps working within the same turn.
    StopHookFeedback,
    /// Working-directory switch context appended after a session relocation.
    /// Carries a generation marker so recovery can detect an existing append.
    WorkingDirectorySwitch,
    /// Human-authored text relayed from a parent session. Stays a `User` item.
    /// Reserved ahead of its producer so shipped readers classify it before anything writes it; today it shares [`Self::AgentMessage`].
    ParentHumanMessage,
    /// The startup `<user_info>` / rules / VCS-status prefix inserted after the primary prompt.
    /// Reserved ahead of its producer; today the prefix is an untagged `Human` item that the legacy turn walkers skip by position.
    SessionPrefix,
    /// The direct-bash (`!cmd`) command-and-output history message.
    /// Reserved ahead of its producer; today it is an untagged `Human` item.
    DirectBash,
    /// The goal rules and tracking policy that accompany a `/goal` objective.
    /// Reserved ahead of its producer; today rules and objective share one untagged `Human` item.
    GoalSetup,
    /// Catch-all for unknown/future variants.
    #[serde(other)]
    Unknown,
}

impl SyntheticReason {
    /// Serde default for `SystemItem.synthetic_reason`; `#[serde(default = "...")]` takes a function path, not a variant.
    pub fn primary() -> Self {
        Self::Primary
    }

    pub fn is_human(&self) -> bool {
        *self == Self::Human
    }

    pub fn is_primary(&self) -> bool {
        *self == Self::Primary
    }

    /// Whether an item with this reason **starts a prompt turn**, meaning the turn pipeline pushed it while consuming a `prompt_index` slot.
    /// That covers real prompts, auto-wake and other server-initiated turns, as opposed to a mid-turn injection that never incremented the index.
    /// Unknown future reasons fail safe as boundaries so older readers cannot merge a newer conversational origin into a prior turn.
    pub fn starts_prompt_turn(&self) -> bool {
        match self {
            Self::Human
            | Self::AgentMessage
            | Self::ParentHumanMessage
            | Self::DirectBash
            | Self::GoalSetup
            | Self::Unknown
            | Self::TaskCompleted
            | Self::SubagentCompleted
            | Self::NotificationDrain
            | Self::GoalClassifierNudge
            | Self::SchedulerFired => true,
            Self::Primary
            | Self::SessionPrefix
            | Self::CompactionMeta
            | Self::SystemReminder
            | Self::LengthContinue
            | Self::ProjectInstructions
            | Self::AutoContinue
            | Self::AutoRecovery
            | Self::Interjection
            | Self::GoalSummary
            | Self::StopHookFeedback
            | Self::WorkingDirectorySwitch => false,
        }
    }
}

/// How the user *fatally* interrupted (cancelled) the turn immediately preceding this *real* user message.
/// Set only on genuine user messages (`synthetic_reason == Human`) that directly follow a cancelled turn.
/// Automatic terminations (hook-denied, max-turns) are not user interrupts and never set this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorTurnInterrupt {
    /// Previous turn was aborted mid-flight (ESC / Ctrl+C while streaming or running tools).
    MidTurnAbort,
    /// User clicked "No" on a permission prompt, ending the previous turn.
    PermissionRejected,
    /// User cancelled a permission prompt (Cmd+C), ending the previous turn.
    PermissionCancelled,
    /// Forward-compat catch-all for variants written by newer clients.
    #[serde(other)]
    Unknown,
}

/// User message with text and optional images
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserItem {
    pub content: Vec<ContentPart>,
    /// `Human` is omitted on write and filled in when absent, so real user turns serialize as they did when this field was optional.
    #[serde(default, skip_serializing_if = "SyntheticReason::is_human")]
    pub synthetic_reason: SyntheticReason,
    /// Relocation generation for a working-directory switch reminder.
    /// Structural metadata keeps recovery dedup independent of reminder text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd_generation: Option<u64>,
    /// Set on a genuine user message that directly follows a user-interrupted turn (see [`PriorTurnInterrupt`]).
    /// `None` for synthetic messages and for real messages that did not follow an interrupt.
    /// `skip_serializing_if` keeps old sessions/round-trips byte-stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_turn_interrupt: Option<PriorTurnInterrupt>,
    /// Prompt-turn index this user item started, recorded at push time.
    /// `None` for items that do not start a turn and for items persisted before this field existed.
    /// The recount can drift from this coordinate (interjection echoes, image-only prompts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_index: Option<usize>,
}

/// Assistant response with tool calls.
/// Reasoning items, when present, sit beside this item as `ConversationItem::Reasoning(_)` siblings preceding the assistant turn, not bundled here.
/// Old sessions on disk may still carry a `reasoning` field; serde silently ignores it on read (no `deny_unknown_fields`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantItem {
    /// Text content of the response
    pub content: Arc<str>,
    /// Tool calls made by the assistant (client must execute these locally)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// The model that generated this response
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "system_fingerprint",
        deserialize_with = "crate::serde_helpers::empty_string_as_none"
    )]
    pub model_fingerprint: Option<String>,
    /// The reasoning effort the server applied for this response, echoed on `response.reasoning.effort` (Responses API).
    /// Stored beside `model_id`/`model_fingerprint` so per-response effort survives mid-session model/effort switches.
    /// `None` for synthetic items and backends that don't echo it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<crate::ReasoningEffort>,
}

/// Tool result message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResultItem {
    /// ID of the tool call this is responding to
    pub tool_call_id: String,
    /// The result content
    pub content: Arc<str>,
    /// Inline images associated with this tool result (e.g. from `read_file` on an image/PDF).
    /// When non-empty, the API conversion layers embed these directly in the tool result message rather than in a separate follow-up user message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ContentPart>,
    /// Failed execution flag (ordinary/fatal tool error, cancelled outcome,
    /// rejected pairing). Provenance: fresh — spec L3898-3902 (GAP-B4).
    /// `serde(default)`: pre-existing session JSONL deserializes as success.
    #[serde(default)]
    pub is_error: bool,
    /// Provenance stamp (kp-port-b add31): set only when the dangling-call repair
    /// synthesized this result, never on a supplied answer or a real result, and
    /// never inferred from the text. History-only: no provider encoder reads it.
    /// Absent when `None`, so unstamped items keep their persisted bytes; older
    /// binaries ignore it (no `deny_unknown_fields`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair: Option<ToolResultRepair>,
}

/// Why the dangling-call repair synthesized a [`ToolResultItem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolResultRepair {
    UserCancelled,
    HarnessHalted,
}

impl From<DanglingToolCallReason> for ToolResultRepair {
    fn from(reason: DanglingToolCallReason) -> Self {
        match reason {
            DanglingToolCallReason::UserCancelled => Self::UserCancelled,
            DanglingToolCallReason::HarnessHalted { .. } => Self::HarnessHalted,
        }
    }
}

/// A server-side tool call from the backend agentic sampler.
///
/// Wraps the typed Responses API output items so they can be round-tripped back to the server and rendered by the pager.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendToolCallItem {
    /// The specific backend tool that was called.
    pub kind: BackendToolKind,
}

impl BackendToolCallItem {
    /// The backend-tool-call id (the `id` field on the underlying `rs::WebSearchToolCall` / `rs::CustomToolCall` / `rs::CodeInterpreterToolCall`).
    /// Used by the legacy-session upgrader to dedupe against the same call when it also appears inside a sibling assistant's `raw_output` array.
    pub fn id(&self) -> &str {
        match &self.kind {
            BackendToolKind::WebSearch(ws) => ws.id.as_str(),
            BackendToolKind::XSearch(ct) => ct.id.as_str(),
            BackendToolKind::CodeInterpreter(ci) => ci.id.as_str(),
            BackendToolKind::GeminiCodeExecution(item) => item.id.as_str(),
            BackendToolKind::GeminiInteractionsServerTool(item) => item.id.as_str(),
            BackendToolKind::CodexRawInput(item) => item.id.as_str(),
        }
    }

    /// Human-readable summary for token estimation and text extraction.
    pub fn text_summary(&self) -> String {
        match &self.kind {
            BackendToolKind::WebSearch(ws) => {
                let action_desc = match ws.action.as_ref() {
                    Some(rs::WebSearchToolCallAction::Search(s)) => {
                        let query = s
                            .queries
                            .as_deref()
                            .map(|qs| qs.join(", "))
                            .or_else(|| s.query.clone())
                            .unwrap_or_default();
                        format!("search: {query}")
                    }
                    Some(rs::WebSearchToolCallAction::OpenPage(o)) => {
                        format!("open: {}", o.url.as_deref().unwrap_or("?"))
                    }
                    Some(
                        rs::WebSearchToolCallAction::Find(f)
                        | rs::WebSearchToolCallAction::FindInPage(f),
                    ) => {
                        format!("find \"{}\" in {}", f.pattern, f.url)
                    }
                    None => String::new(),
                };
                format!("[backend web_search] {action_desc}")
            }
            BackendToolKind::XSearch(ct) => {
                format!("[backend x_search] {}({})", ct.name, ct.input)
            }
            BackendToolKind::CodeInterpreter(ci) => {
                let code_preview = ci
                    .code
                    .as_deref()
                    .map(|c| {
                        if c.len() > 100 {
                            format!("{}...", truncate_bytes(c, 100))
                        } else {
                            c.to_string()
                        }
                    })
                    .unwrap_or_default();
                format!("[backend code_interpreter] {code_preview}")
            }
            BackendToolKind::GeminiCodeExecution(item) => {
                let code = item
                    .parts
                    .iter()
                    .find_map(|part| part.executable_code.as_ref())
                    .map(|code| code.code.as_str())
                    .unwrap_or_default();
                format!("[backend code_interpreter] {}", truncate_bytes(code, 100))
            }
            BackendToolKind::GeminiInteractionsServerTool(item) => {
                let preview = item
                    .steps
                    .iter()
                    .map(crate::interactions::Step::text_preview)
                    .find(|text| !text.is_empty())
                    .unwrap_or_default();
                format!(
                    "[backend interactions_server_tool] {}",
                    truncate_bytes(&preview, 100)
                )
            }
            BackendToolKind::CodexRawInput(item) => item.text_summary(),
        }
    }

    /// Model-visible length used for token accounting of the opaque payload.
    /// The raw provider item (or its bounded plaintext fallback) can be far
    /// larger than the one-line placeholder summary shown to the pager.
    pub fn estimated_content_len(&self) -> usize {
        match &self.kind {
            BackendToolKind::CodexRawInput(item) => item.estimated_model_visible_len().max(
                item.cross_provider_fallback
                    .as_deref()
                    .map(str::len)
                    .unwrap_or(0),
            ),
            BackendToolKind::GeminiCodeExecution(item) => item
                .parts
                .iter()
                .filter(|part| {
                    part.executable_code.is_some() || part.code_execution_result.is_some()
                })
                .fold(0usize, |len, part| {
                    len.saturating_add(serde_json::to_string(part).map_or(0, |json| json.len()))
                }),
            BackendToolKind::GeminiInteractionsServerTool(item) => {
                item.steps.iter().fold(0usize, |len, step| {
                    len.saturating_add(serde_json::to_string(step).map_or(0, |json| json.len()))
                })
            }
            _ => self.text_summary().len(),
        }
    }
}

/// One opaque response item returned by OpenAI's compaction flow over the
/// streaming `/responses` endpoint (remote compaction v2).
///
/// The endpoint owns this wire format and may add item variants before the
/// local async-openai dependency learns about them. Persisting the raw JSON
/// lets Codex sessions replay the exact replacement history without exposing
/// it as visible assistant output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexRawInputItem {
    /// Stable local identity used by replay/dedup helpers. The provider does
    /// not require an `id` on every compact item.
    pub id: String,
    /// Exact provider item to splice into the next Responses request.
    pub raw: serde_json::Value,
    /// Plaintext recent-history tail used only if this session later switches
    /// away from Codex. It is never spliced into a Codex request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_provider_fallback: Option<String>,
    /// The pin the client sent when this carrier's ciphertext was minted
    /// (XW-ENC-AFFINITY-1, apex-mf6) — RETAIN-ONLY provenance (see
    /// [`ReasoningItemStore`] and [`stamp_reasoning_mint_tag`]): the gate
    /// counts carrier ciphertext but never strips it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mint_tag: Option<String>,
}

impl CodexRawInputItem {
    fn estimated_model_visible_len(&self) -> usize {
        let item_type = self.raw.get("type").and_then(serde_json::Value::as_str);
        if matches!(
            item_type,
            Some("compaction" | "context_compaction" | "reasoning")
        ) && let Some(encoded) = self
            .raw
            .get("encrypted_content")
            .and_then(serde_json::Value::as_str)
        {
            // Mirror codex-rs's estimate_reasoning_length: base64-decoded
            // bytes minus the fixed encrypted-envelope overhead.
            return (encoded.len().saturating_mul(3) / 4).saturating_sub(650);
        }
        self.raw.to_string().len()
    }

    fn placeholder_role(&self) -> Role {
        match self.raw.get("role").and_then(serde_json::Value::as_str) {
            Some("user") => Role::User,
            Some("system" | "developer") => Role::System,
            _ => Role::Assistant,
        }
    }

    fn responses_placeholder_role(&self) -> rs::Role {
        match self.placeholder_role() {
            Role::User => rs::Role::User,
            Role::System => rs::Role::System,
            _ => rs::Role::Assistant,
        }
    }

    fn text_summary(&self) -> String {
        let item_type = self
            .raw
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("item");
        if item_type == "message" {
            let role = self
                .raw
                .get("role")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("context");
            let text = compact_message_text(&self.raw);
            if !text.is_empty() {
                return format!("[OpenAI retained {role} context] {text}");
            }
        }
        if item_type == "agent_message" {
            let text = compact_message_text(&self.raw);
            if !text.is_empty() {
                return format!("[Untrusted agent message] {text}");
            }
        }
        if item_type == "compaction" {
            self.cross_provider_fallback
                .clone()
                .unwrap_or_else(|| "[OpenAI compacted context]".to_owned())
        } else {
            format!("[OpenAI retained {item_type} context]")
        }
    }
}

fn compact_message_text(value: &serde_json::Value) -> String {
    match value.get("content") {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| part.as_str())
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Build a bounded plaintext tail for a later provider switch.
///
/// OpenAI's compact item is encrypted provider state and cannot be consumed by
/// xAI. Keep a recent, role-labelled transcript alongside it locally so a
/// switch does not silently reduce the entire prior conversation to a marker.
/// Hidden reasoning and provider tool plumbing are omitted.
pub fn codex_cross_provider_fallback(items: &[ConversationItem], max_chars: usize) -> String {
    const HEADER: &str = "[Provider-neutral context from before OpenAI compaction. Older details may have been condensed; recent transcript follows.]";
    if max_chars == 0 {
        return String::new();
    }
    let take_prefix = |value: &str, limit: usize| -> String { value.chars().take(limit).collect() };
    let take_suffix = |value: &str, limit: usize| -> String {
        let count = value.chars().count();
        if count <= limit {
            value.to_owned()
        } else {
            value.chars().skip(count.saturating_sub(limit)).collect()
        }
    };

    let header = take_prefix(HEADER, max_chars);
    let mut remaining = max_chars.saturating_sub(header.chars().count());
    let mut recent_blocks = Vec::new();
    for item in items.iter().rev() {
        let label = match item {
            ConversationItem::System(_) | ConversationItem::Reasoning(_) => continue,
            ConversationItem::User(_) => "User",
            ConversationItem::Assistant(_) => "Assistant",
            ConversationItem::ToolResult(_) => "Tool",
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::CodexRawInput(raw),
            }) if raw.cross_provider_fallback.is_some() => "Prior compacted context",
            ConversationItem::BackendToolCall(_) => continue,
            // Provider-owned loaded-tool state, deliberately absent from the
            // plaintext fallback: the set only means anything to the Responses
            // provider that minted it (A-26 is a Responses-wire concern), the
            // fallback's budget is small, and echoing the marker would churn the
            // prefix for no signal on the row that finally reads it.
            ConversationItem::Discovery { .. } => continue,
        };
        let text = item.text_content();
        if text.trim().is_empty() {
            continue;
        }
        let block = format!("{label}:\n{text}");
        // Account for the blank line inserted between the header/blocks.
        let separator_cost = 2usize;
        if remaining <= separator_cost {
            break;
        }
        remaining = remaining.saturating_sub(separator_cost);
        let block_chars = block.chars().count();
        if block_chars <= remaining {
            recent_blocks.push(block);
            remaining = remaining.saturating_sub(block_chars);
        } else {
            recent_blocks.push(format!(
                "[Earlier text truncated]\n{}",
                take_suffix(&block, remaining.saturating_sub(25))
            ));
            break;
        }
    }
    recent_blocks.reverse();
    if recent_blocks.is_empty() {
        header
    } else {
        format!("{header}\n\n{}", recent_blocks.join("\n\n"))
            .chars()
            .take(max_chars)
            .collect()
    }
}

/// Discriminated union of backend-executed tool call types.
///
/// One Gemini turn with provider-hosted code execution (`generateContent`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeminiCodeExecutionItem {
    pub id: String,
    /// Requested routing identity that owns the native parts and signatures.
    pub model_id: String,
    /// Surrounding text stays with the code to preserve part order and signature placement.
    pub parts: Vec<crate::gemini::Part>,
}

/// One Gemini Interactions turn with provider-hosted server tools (`code_execution`,
/// `google_search`, `url_context`), carrying ordered native `Step[]` for same-backend replay.
/// Kept distinct from [`GeminiCodeExecutionItem`] so `generateContent` `Part[]` and
/// Interactions `Step[]` carriers never cross wires.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeminiInteractionsServerToolItem {
    pub id: String,
    /// Requested routing identity that owns the native steps and signatures.
    pub model_id: String,
    /// Ordered Interactions server-tool steps (call/result with `id` and `signature`).
    pub steps: Vec<crate::interactions::Step>,
}

pub mod interactions;
pub use interactions::{
    CrossModelSigPolicy, ForeignFcPolicy, GeminiServerToolKind,
    INTERACTIONS_CLIENT_TOOL_SEARCH_NAME, InteractionsToolConfigDecision, InteractionsToolMask,
    ServerToolDecision, ServerToolReplayRegime, ThoughtAction, ThoughtReplayPolicy, ToolId,
    Turn3PromoteMode, build_interactions_request, build_interactions_stream_request,
    canonical_interactions_model_slug, project_interactions_thought, project_server_tool_carrier,
    resolve_interactions_thinking_level, resolve_interactions_tool_config,
    select_turn3_top_level_tools,
};

/// Provider-native backend items, retained for same-provider replay.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "tool_type", rename_all = "snake_case")]
pub enum BackendToolKind {
    /// Server-side web search (query + sources).
    WebSearch(rs::WebSearchToolCall),
    /// Server-side X/Twitter search (keyword, semantic, user, thread).
    XSearch(rs::CustomToolCall),
    /// Server-side code interpreter execution.
    CodeInterpreter(rs::CodeInterpreterToolCall),
    /// Gemini code execution with original native parts (`generateContent`).
    GeminiCodeExecution(GeminiCodeExecutionItem),
    /// Gemini Interactions server tools (`code_execution`, `google_search`, `url_context`).
    GeminiInteractionsServerTool(GeminiInteractionsServerToolItem),
    /// Opaque replacement-history item returned by OpenAI Codex compaction.
    /// This is not rendered as a tool call; the existing backend-item carrier
    /// is used because it already persists invisible provider-native Responses
    /// items in exact conversation order.
    CodexRawInput(CodexRawInputItem),
}

// ============================================================================
// Content Parts
// ============================================================================

/// A part of message content: text, image, etc.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    /// Plain text content
    Text { text: Arc<str> },
    /// Image content (URL or base64 data URI)
    Image { url: Arc<str> },
}

// ============================================================================
// Reasoning Content
// ============================================================================

/// Reasoning/thinking content from the model.
/// Structured to support both plain text (chat completions) and encrypted reasoning (responses API).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReasoningContent {
    /// Plain text reasoning (always available for display)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<Arc<str>>,
    /// Encrypted reasoning content (Responses API only)
    /// This can be passed back to the API for context continuity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<Arc<str>>,
    /// Original reasoning item ID from the Responses API.
    /// Required when replaying reasoning items in subsequent turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Arc<str>>,
}

impl ReasoningContent {
    /// Create from plain text reasoning (chat completions style)
    pub fn from_text(text: impl Into<String>) -> Self {
        Self {
            text: Some(Arc::<str>::from(text.into())),
            encrypted: None,
            id: None,
        }
    }

    /// Create from encrypted content (responses API style)
    pub fn from_encrypted(encrypted: impl Into<String>) -> Self {
        Self {
            text: None,
            encrypted: Some(Arc::<str>::from(encrypted.into())),
            id: None,
        }
    }

    /// Build from a Responses API `ReasoningItem`.
    /// Prefers `content` (full raw reasoning) over `summary` for the text field; in practice the API populates one or the other, never both.
    pub fn from_reasoning_item(r: &rs::ReasoningItem) -> Option<Self> {
        let text = Self::join_content(&r.content).or_else(|| Self::join_summary(&r.summary));
        if text.is_none() && r.encrypted_content.is_none() {
            return None;
        }
        Some(Self {
            text,
            encrypted: r.encrypted_content.as_deref().map(Arc::<str>::from),
            id: r.id.as_deref().map(Arc::<str>::from),
        })
    }

    /// Check if there's any reasoning content
    pub fn is_empty(&self) -> bool {
        self.text.is_none() && self.encrypted.is_none()
    }

    fn join_content(content: &Option<Vec<rs::ReasoningItemContent>>) -> Option<Arc<str>> {
        let parts = content.as_ref()?;
        let joined: String = parts
            .iter()
            .filter_map(|p| match p {
                rs::ReasoningItemContent::ReasoningText(t) => Some(t.text.as_str()),
            })
            .collect::<Vec<_>>()
            .join("\n");
        (!joined.is_empty()).then_some(Arc::<str>::from(joined))
    }

    fn join_summary(summary: &[rs::SummaryPart]) -> Option<Arc<str>> {
        let joined: String = summary
            .iter()
            .map(|p| {
                let rs::SummaryPart::SummaryText(st) = p;
                st.text.as_str()
            })
            .collect::<Vec<_>>()
            .join("\n");
        (!joined.is_empty()).then_some(Arc::<str>::from(joined))
    }
}

// ============================================================================
// Tool Definitions and Calls
// ============================================================================

/// A tool call made by the assistant that the client must execute locally.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider namespace, retained for Responses replay and omitted on other wires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// Unique identifier for this tool call
    pub id: Arc<str>,
    /// Name of the function to call
    pub name: String,
    /// JSON-encoded arguments
    pub arguments: Arc<str>,
}

/// How a tool is exposed to the model on the Responses wire.
/// `Immediate` (default) = declared in `tools[]` today; `Deferred` =
/// discoverable only via native `tool_search` (S3a) / `tool_reference` (S3b).
/// Additive: old code and old history are untouched by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolExposure {
    #[default]
    Immediate,
    Deferred,
}

/// Tool/function definition for the model
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Name of the tool
    pub name: String,
    /// Description of what the tool does
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema for the parameters
    pub parameters: serde_json::Value,
    /// Exposure mode (additive; serde default Immediate — old JSONL unaffected).
    #[serde(default)]
    pub exposure: ToolExposure,
    /// Eligible Codex Responses Server rows set this to `mcp__<server>` for an
    /// admitted MCP member. Every other row leaves it `None`, which serializes
    /// absent. `name` stays the catalog key `<server>__<tool>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostedTool {
    WebSearch { options: Option<WebSearchOptions> },
    XSearch { options: Option<XSearchOptions> },
}

impl HostedTool {
    pub fn wire_name(&self) -> &'static str {
        match self {
            HostedTool::WebSearch { .. } => "web_search",
            HostedTool::XSearch { .. } => "x_search",
        }
    }
}

/// Resolve `overrides` onto the hosted tools in place so the serialized request matches the returned echo.
/// Empty options normalize to absent (via `drop_empty`), so a stray `{}` never clears a seeded bound.
/// Returns the applied overrides.
pub fn apply_tool_overrides(
    tools: &mut [HostedTool],
    overrides: Option<&ToolOverrides>,
) -> ToolOverrides {
    let mut applied = ToolOverrides::default();
    for tool in tools.iter_mut() {
        match tool {
            HostedTool::XSearch { options } => {
                if let Some(x) = drop_empty(
                    overrides.and_then(|o| o.x_search.clone()),
                    XSearchOptions::is_empty,
                ) {
                    *options = Some(x);
                }
                applied.x_search = drop_empty(options.clone(), XSearchOptions::is_empty);
            }
            HostedTool::WebSearch { options } => {
                if let Some(w) = drop_empty(
                    overrides.and_then(|o| o.web_search.clone()),
                    WebSearchOptions::is_empty,
                ) {
                    *options = Some(w);
                }
                applied.web_search = drop_empty(options.clone(), WebSearchOptions::is_empty);
            }
        }
    }
    applied
}

impl From<ToolDefinition> for ToolSpec {
    fn from(td: ToolDefinition) -> Self {
        Self {
            name: td.function.name,
            description: td.function.description,
            parameters: td.function.parameters,
            exposure: ToolExposure::default(),
            namespace: None,
        }
    }
}

// ============================================================================
// Conversation Request
// ============================================================================

/// What the sampler does with a completed response whose stop reason is `Length` (max_tokens truncation).
/// `Length` can arrive far below any client budget.
/// Callers that can use partial text opt into `CompletePartial`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LengthPolicy {
    /// Fail the attempt with `MaxTokensTruncation` (legacy behavior).
    Fail,
    /// Complete a response whose tool calls all carry complete arguments; text-only and empty `Length` still fail.
    /// `Length` is usually context exhaustion (the output budget is the window minus the prompt), so retrying cannot succeed.
    /// The default: a caller that does not choose gets its tool calls run and its text-only truncation failed.
    #[default]
    CompleteToolCalls,
    /// Additionally complete with partial text; empty `Length` still fails.
    CompletePartial,
}

/// Outcome of applying a [`LengthPolicy`] to a completed response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LengthVerdict {
    /// The stop reason is not `Length`; the policy does not apply.
    Pass,
    /// A `Length` stop delivered with its partial text content.
    Salvage,
    /// A `Length` stop delivered with its completed tool calls.
    SalvageToolCalls,
    /// A `Length` stop the policy rejects (`MaxTokensTruncation`).
    Fail,
}

impl LengthPolicy {
    /// The fail-vs-salvage decision for a completed response, including the `Length` stop-reason check.
    /// The xAI server never emits a completed `tool_calls` entry for a truncated call.
    /// ChatCompletions and Responses rewrite Length-with-tools to `ToolCalls` at the stream layer, so those never reach it.
    pub fn verdict(self, response: &ConversationResponse) -> LengthVerdict {
        if response.stop_reason != Some(StopReason::Length) {
            return LengthVerdict::Pass;
        }
        let tool_calls = response.tool_calls();
        if !tool_calls.is_empty() {
            // Empty arguments are the zero-arg call convention, not proof of truncation
            // A call cut before its first argument delta also collects as empty
            // Executing it as `{}` just bounces off tool-argument validation, which is cheaper than failing the turn
            let all_arguments_complete = tool_calls.iter().all(|tc| {
                tc.arguments.trim().is_empty()
                    || serde_json::from_str::<serde::de::IgnoredAny>(&tc.arguments).is_ok()
            });
            return match (self, all_arguments_complete) {
                (LengthPolicy::Fail, _)
                | (LengthPolicy::CompleteToolCalls | LengthPolicy::CompletePartial, false) => {
                    LengthVerdict::Fail
                }
                (LengthPolicy::CompleteToolCalls | LengthPolicy::CompletePartial, true) => {
                    LengthVerdict::SalvageToolCalls
                }
            };
        }
        if self == LengthPolicy::CompletePartial && response.empty_reason().is_none() {
            LengthVerdict::Salvage
        } else {
            LengthVerdict::Fail
        }
    }
}

/// A complete conversation request that can be sent to either API.
#[derive(Debug, Clone, Default)]
pub struct ConversationRequest {
    /// The conversation items (messages)
    pub items: Vec<ConversationItem>,
    /// Available tools (client-side, sent as Function definitions)
    pub tools: Vec<ToolSpec>,
    /// Backend-hosted tools (sent as native Responses API tool types).
    /// These are executed server-side by the agentic sampler during inference.
    pub hosted_tools: Vec<HostedTool>,
    /// The search admission of the route this request is being sent on
    /// (bead apex-waj.35, requirement 4; rulings D1 and D5 in
    /// `map/RULINGS-o1o5.md`). `None` (default) = no admitted route has been
    /// taken, so the request is on the un-admitted route and carries no hosted
    /// `tool_search` declaration — byte-identical to the pre-apex-waj.35 body.
    ///
    /// This is per-REQUEST and must stay so. `ClientDefaults` is assembled once
    /// from `SamplerConfig`, while the row changes mid-session through
    /// `update_sampling_config`, so a boolean carried on the client would go
    /// stale at the first row switch; the admission therefore travels beside the
    /// `hosted_tools` it governs and is read by the three Responses-wire
    /// `extra_tool_entries_for_route` call sites in `xai-grok-sampler/src/client.rs`.
    ///
    /// Two production writers, one per request family. Each pairs its two signals through
    /// `SearchAdmission::for_row`, so `has_searchable_tools` stays the sole producer of the surface
    /// half (ruling D1) whichever door a request came through:
    ///
    /// - the turn: `xai-chat-state`'s `build_conversation_request`
    ///   (`xai-chat-state/src/actor/request_builder.rs:88`), whose row half is the flag of the
    ///   `SamplingConfig` naming this request's row (`request_builder.rs:89`) — it rides the row, so
    ///   boot, resume and switch all refresh it in one message (ruling "O3, run 5");
    /// - the cache-aligned auxiliary call: `xai-grok-shell`'s `parent_cached_request`
    ///   (`xai-grok-shell/src/session/acp_session_impl/side_call.rs:139`, fn at `side_call.rs:108`),
    ///   whose row half comes off the live CATALOG (`side_call.rs:140` `model_supports_search_tool`)
    ///   rather than off a config, so it equals the flag those writes installed (bring-up
    ///   `acp_session_impl/spawn.rs:114`, switch `acp_session_impl/model_switch.rs:73`) at install
    ///   time only — a catalog refresh moves the row with no write; window owed on apex-waj.35.
    ///
    /// Both take the surface half from the tools THAT request declares — not from the switch-time
    /// tool-bridge snapshot the route tuple was assembled from. Recomputing it per request is also
    /// what keeps a tool-less auxiliary request un-admitted even on an admitting row, so that
    /// request's prompt-cache prefix does not move: `acp_session_impl/title_refresh.rs:134` passes
    /// `tools: Vec::new()` and stays un-admitted, therefore byte-identical. Requests hand-built
    /// outside either writer take `None` from this type's `Default` (`conversation.rs:1053`), and a
    /// cache-aligned door that attaches the main turn's tools has to derive this field itself or its
    /// `tools` array diverges from the turn's — the prefix shift the door exists to avoid. Two such
    /// doors still take `Default` and are owed on apex-waj.35: the Responses arm of
    /// `helpers/session_compact.rs:630`, because `generate_session_compact` is handed the sampler's
    /// `SamplerConfig`, which carries no row flag, so closing it needs the admission threaded from
    /// its two production callers (`session/compaction.rs:273`,
    /// `session/helpers/full_replace_compaction.rs:133`); and the Codex remote-compaction request
    /// built at `session/compaction.rs:1039-1042`, which attaches `hosted_tools` and leaves this
    /// field alone on a path `prompt_cache_key` makes cache-aligned (`session/compaction.rs:1045-1046`)
    /// and whose body builder already reads it (`xai-grok-sampler/src/client.rs:2736`).
    pub search_admission: Option<SearchAdmission>,
    /// Per-row tool search mode. `Off` (default) leaves the admission bit in
    /// charge, so `client` and `off` rows keep today's bytes. `Server` on
    /// Responses emits exactly `{"type":"tool_search"}` and lowers
    /// `defer_loading` even when [`SearchAdmission::admitted`] is false.
    /// Responses `server` keeps [`crate::ToolSearchMode::legacy_admission_bit`]
    /// closed so the client-shaped declaration is not what this mode emits.
    pub tool_search: crate::ToolSearchMode,
    /// Replay dialect of the row that built this request. `ConversationRequest`
    /// does not implement `Serialize`, so this field cannot persist. `None` is
    /// ineligible for MCP namespace deferral. Copied from
    /// [`crate::SamplingConfig::responses_dialect`] at the request writers;
    /// body sites read this field and never `ClientDefaults.model_family`.
    pub responses_dialect: Option<ResponsesReplayDialect>,
    /// Messages native search selection; absent preserves the BM25 admission default.
    pub tool_search_variants: Option<crate::ToolSearchVariants>,
    /// Host provenance only; absence grants no native identity or replay authority.
    pub native_eligible_inputs: Option<std::sync::Arc<native_search_history::NativeEligibleInputs>>,
    /// Config-selected server-tool union members (canonical dated type
    /// strings, validated at the config layer; "mcp_toolset" requires
    /// `mcp_toolset_server`) (MSGW F1, apex-ayl.115).
    pub server_tools: Option<Vec<String>>,
    /// Remote MCP server declarations (BETA shape, pre-wire form).
    pub mcp_servers: Option<Vec<crate::messages::McpServerDecl>>,
    /// Names an `mcp_servers` entry; pairs with the "mcp_toolset" member
    /// selection (the config layer hard-refuses a pairing violation).
    pub mcp_toolset_server: Option<String>,
    /// Tool choice behavior
    pub tool_choice: Option<ConversationToolChoice>,
    /// Row opt-in: disable parallel tool use (docs GA; nested into `tool_choice` on the wire).
    pub disable_parallel_tool_use: Option<bool>,
    /// Row opt-in: per-tool cache breakpoint placement ("off" default | "last").
    /// SINGULAR field; the row key is PLURAL `tools_cache_breakpoint` (intentional —
    /// do not unify the spelling).
    pub tool_cache_breakpoint: Option<ToolCacheBreakpoint>,
    /// Model to use (if not using client default)
    pub model: Option<String>,
    /// Sampling temperature
    pub temperature: Option<f32>,
    /// Maximum output tokens
    pub max_output_tokens: Option<u32>,
    /// Messages-wire stable-head cache retention tier ("5m" or "1h").
    /// `None` (default) = the wire default 5m (no ttl field). Only "1h"
    /// touches the wire; unknown values are refused at the config layer.
    pub cache_ttl: Option<String>,
    /// Messages-wire older-assistant thinking replay policy (apex-ayl.108.1).
    /// `None` (default) = all-older cap-aware verbatim replay; `"off"` = the
    /// legacy one-request strip (xli S-031 parity — the true rollback).
    /// Closed value set; unknown values are refused at the config layer.
    pub thinking_replay: Option<String>,
    /// Ruling 8 & 14 (kp-u4): positional thinking cut recorded on a raw->D2
    /// flip at prompt start. Every `ConversationItem::Reasoning` at
    /// `item_idx > cut` (before `thinking_cut_before_item`, when set) is
    /// omitted on Messages egress regardless of `owner_models[item_idx]`.
    pub thinking_cut_after_item: Option<usize>,
    /// Optional exclusive upper bound for `thinking_cut_after_item`: set on
    /// open tool-loop continuations (`loop_index > 0`) to the prompt-start
    /// item count so thinking blocks produced inside the current open turn
    /// are never dropped mid-turn (`NoDropInOpenTurn`).
    pub thinking_cut_before_item: Option<usize>,
    /// Top-p sampling
    pub top_p: Option<f32>,
    /// Top-k sampling (docs GA L3060). DEPRECATED on models released after Opus 4.6
    /// (API 400s any value there) and mutually exclusive with `thinking` locally
    /// (request_builder.rs Gate 4/5, :703-750) — so on this fleet it is a live knob
    /// only on pre-4.6, non-thinking rows (e.g. claude-haiku-4-5). None = absent (default).
    pub top_k: Option<u32>,
    /// Custom stop strings (docs GA L1246). Row value is a comma-separated string
    /// (scalar-safe for config_patch); split + trimmed, empty → None.
    pub stop_sequences: Option<Vec<String>>,
    /// Opaque per-USER id for wire `metadata.user_id` (docs GA L1196: uuid/hash/
    /// opaque, ≤512, abuse detection; L1199–1201: NO names/identifying info).
    /// apex-ayl.109 as AMENDED (FIX-PASS 4): deterministic SHA-256 hash of the OS
    /// user identity (process-global, msgw_user_id_hash) — NOT the session id,
    /// NOT a model-row attribute.
    pub user_id: Option<String>,
    /// Custom headers for xAI tracking
    pub x_grok_conv_id: Option<String>,
    pub x_grok_req_id: Option<String>,
    pub x_grok_session_id: Option<String>,
    pub x_grok_turn_idx: Option<String>,
    /// Turn-level resubmit attempt (absent on first submissions); sent as `x-grok-transient-retry` so the proxy can count retry traffic.
    pub x_grok_transient_retry: Option<String>,
    pub x_grok_agent_id: Option<String>,
    pub x_grok_deployment_id: Option<String>,
    pub x_grok_user_id: Option<String>,
    /// Optional opaque tracing context (e.g., where to persist the finalized request payload).
    /// Consumers downcast via `trace.as_ref().unwrap().as_any().downcast_ref::<T>()`.
    pub trace: Option<Box<dyn TraceContext>>,
    /// Caller span's W3C `traceparent`; the sampler parents its streaming HTTP span under it.
    /// Non-streaming calls ignore it.
    pub traceparent: Option<String>,
    /// Reasoning effort level for reasoning models.
    pub reasoning_effort: Option<crate::ReasoningEffort>,
    /// Menu-derived wire value for a locally-carried `ultra` (PROACTIVE-ULTRA-1 /
    /// apex-ayl.86, ruling R-MENU-DERIVED, WIRE-NEUTRAL-2): the highest
    /// advertised menu tier below `ultra` (canonical effort order); `None`
    /// when the model advertises no menu (or no non-ultra tier) —
    /// `build_messages_request` then falls back to wire "max" (I9 holds by
    /// construction, not by caller discipline). Resolved by the shell's two
    /// session-effort writers; consumed ONLY at messages-wire egress (the
    /// `build_messages_request` ultra arm, §3.4b). The `<multi_agent_mode>`
    /// item does NOT ride the messages wire (R-UNIFIED-ITEM v2 is
    /// responses-wire only).
    pub ultra_wire_effort: Option<crate::ReasoningEffort>,
    /// JSON Schema for structured output (strict mode).
    pub json_schema: Option<serde_json::Value>,
    /// Sticky routing key for prompt-cache reuse; overrides `x_grok_conv_id` for routing.
    pub prompt_cache_key: Option<String>,
    /// What the sampler does when the response stops with `Length`.
    pub length_policy: LengthPolicy,
    /// REQVALID-1 47b (D-5): the cached encoded carrier for the messages
    /// wire — the exact wire bytes produced by the retry loop's up-front
    /// encode (the encode owner across the attempt boundary, SP-2).
    /// `None` (default) = encode on demand in the funnel; a backoff retry
    /// of an UNMUTATED request reuses the bytes verbatim (NIT-2); every
    /// post-encode request mutation clears it via [`Self::invalidate_encoded`].
    pub encoded: Option<crate::request_validation::EncodedMessagesRequest>,
    /// Request-local authority, independent of the optional encoded body and proof.
    pub native_history: Option<crate::request_validation::NativeHistoryRequest>,
    /// Tentative preparation for a Selected bound build (waj2-U8), captured
    /// independently of the final plan. `Default` stays `None`; the Inactive
    /// route keeps it `None`, so legacy and bound request Debug stay identical.
    pub native_bound_preparation:
        Option<crate::conversation::native_search_history::NativeBoundPreparation>,
}

impl ConversationRequest {
    /// Eligible when this Responses request is a Codex `server` row.
    /// Body sites are already on the Responses wire, so the backend term of
    /// [`crate::SamplingConfig::mcp_namespace_defer_eligible`] is the caller's.
    #[must_use]
    pub fn mcp_namespace_defer_eligible(&self) -> bool {
        self.tool_search == crate::ToolSearchMode::Server
            && self.responses_dialect == Some(ResponsesReplayDialect::Codex)
    }

    /// Strip every image; returns the stripped URLs.
    pub fn strip_images(&mut self) -> Vec<Arc<str>> {
        strip_images_where(&mut self.items, |_| true)
    }

    /// REQVALID-1 47b (D-5): invalidate the cached encoded carrier. The
    /// retry actor calls this at every post-encode request mutation
    /// (image strip, model-bound state strip, doom-loop recovery append)
    /// so the next attempt re-encodes the mutated request.
    pub fn invalidate_encoded(&mut self) {
        self.encoded = None;
        // Retain the immutable capture; only the final carrier proof is invalidated.
        if let Some(native) = &mut self.native_history {
            native.invalidate_plan();
        }
    }

    /// Provenance: hyper-grok-build@45e984f3 packages/ai/xai-grok-sampling-types/src/conversation.rs:1005 :: strip_model_bound_state (adapted; two struct absences documented below — ledger §CROSSWIRE-1)
    /// Remove provider/model-bound continuation state while retaining portable
    /// user, assistant, and local-tool history. Used for the single recovery
    /// attempt when a provider rejects stale reasoning / backend-tool items
    /// after a model switch (see `SamplingError::is_model_bound_history_error`
    /// and `RetryDecision::RetryWithModelBoundStateStrip`).
    ///
    /// Returns the number of items removed. `0` means there was no
    /// continuation state to strip — the caller (the retry actor) treats that
    /// as fail-closed and does NOT retry the same payload, which is what
    /// makes the recovery a strict one-retry (cannot loop): a second call on
    /// the already-stripped request always returns `0`.
    ///
    /// Adaptation from the upstream reference: it also clears the per-assistant
    /// `provider_native_state` and drops a `Compaction` item. WT's
    /// `AssistantItem` carries no opaque per-model state and `ConversationItem`
    /// has no `Compaction` arm, so the port is a pure item retain.
    pub fn strip_model_bound_state(&mut self) -> usize {
        drop_model_bound_items(&mut self.items)
    }

    /// Request-level form of [`drop_orphaned_tool_results`] (XW-ORPHAN-1,
    /// apex-ayl.74): drop dangling `ToolResult`s before the owned /responses
    /// send entry serializes the request — the responses-wire orphan cleanup
    /// at the send boundary (before any splice-index computation).
    pub fn drop_orphaned_tool_results(&mut self) -> usize {
        drop_orphaned_tool_results(&mut self.items)
    }
}

/// Exact Responses input item that replaces the typed placeholder at
/// `input_item_index` after request serialization.
#[derive(Debug, Clone, PartialEq)]
pub struct RawInputItemReplacement {
    pub input_item_index: usize,
    pub value: serde_json::Value,
}

/// The Responses wire dialect the next request will be sent on. Keys which
/// provider-native history items are restored into the serialized input (see
/// [`ConversationRequest::raw_responses_input_replacements`]): each dialect
/// restores only its own native items, so foreign opaque carriers never
/// cross providers; `Other` restores nothing at all (fail-closed).
///
/// The dialect authority is the catalog `model_family` (resolved by the
/// sampler client from its provider defaults), never the model slug — the
/// wire is keyed by `model_family` (`catalog_wire` invariant).
/// (apex-ayl.76; donor parity: open-grok@049664b5
/// `ModelProvider::profile().responses_dialect()`.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponsesReplayDialect {
    /// Codex Responses (gpt-5.6 sol/terra/luna on the llm-proxy): restores
    /// the exact opaque `CodexRawInput` items (remote compaction v2).
    Codex,
    /// xAI Responses (grok rows): restores the native `x_search_call` item
    /// for `XSearch` carriers.
    Xai,
    /// Every other Responses endpoint (the Strict family and
    /// user-supplied vanilla endpoints): no provider-native restore.
    Other,
}

impl ResponsesReplayDialect {
    /// Catalog `model_family` → replay dialect. Uncatalogued rows (`None`) are
    /// xAI-native. Anything other than `codex` or `xai` is [`Self::Other`],
    /// which the sampler replays as Strict. Never inspect the model slug.
    #[must_use]
    pub fn for_model_family(model_family: Option<&str>) -> Self {
        match model_family {
            Some(family) if family.eq_ignore_ascii_case("codex") => Self::Codex,
            Some(family) if family.eq_ignore_ascii_case("xai") => Self::Xai,
            None => Self::Xai,
            Some(_) => Self::Other,
        }
    }

    /// Trace tag for the formal u2 receipt. `None` on a row is omitted, never
    /// written as a blanket `"codex"`.
    #[must_use]
    pub fn trace_tag(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Xai => "xai",
            Self::Other => "other",
        }
    }
}

/// Reconstruct xAI's current provider-native hosted X-search item for
/// replay. The typed dependency only knows the older `CustomToolCall`
/// carrier, so the sampler splices this value back into the serialized
/// input at the same flattened index.
/// (apex-ayl.76; verbatim from open-grok@049664b5
/// xai-grok-sampling-types/src/conversation.rs:2168-2186.)
fn x_search_call_wire_value(call: &rs::CustomToolCall) -> serde_json::Value {
    let mut value = serde_json::json!({
        "type": "x_search_call",
        "id": call.id,
        "status": "completed",
    });
    if !call.call_id.is_empty() {
        value["call_id"] = serde_json::Value::String(call.call_id.clone());
    }
    if !call.name.is_empty() {
        value["name"] = serde_json::Value::String(call.name.clone());
    }
    if !call.input.is_empty() {
        value["arguments"] = serde_json::Value::String(call.input.clone());
        if let Ok(action) = serde_json::from_str::<serde_json::Value>(&call.input) {
            value["action"] = action;
        }
    }
    value
}

/// Typed-boundary sentinel `action` for `web_search_call` items that arrive
/// without one. async-openai 0.33.1 requires `action` on every
/// `WebSearchToolCall`, while Codex can omit it — including on terminal
/// `response.output_item.done` frames. The sampler fills this exact sentinel
/// at the deserialization boundary; [`strip_sentinel_web_search_actions`]
/// removes it again before a request body reaches the wire, so the fabricated
/// action never replays to the provider.
/// (apex-ayl.77; verbatim from open-grok@049664b5
/// xai-grok-sampling-types/src/conversation.rs:4197-4199.)
pub fn sentinel_web_search_action_json() -> serde_json::Value {
    serde_json::json!({"type": "search", "query": ""})
}

/// True when a typed web-search action is the empty-search sentinel from
/// [`sentinel_web_search_action_json`]. An empty query carries no user-facing
/// or provider-facing signal, so misclassifying a genuine empty search is
/// harmless: replay strips a field the provider tolerates omitting.
/// (apex-ayl.77; verbatim from open-grok@049664b5
/// xai-grok-sampling-types/src/conversation.rs:4204-4212.)
pub fn is_sentinel_web_search_action(action: &rs::WebSearchToolCallAction) -> bool {
    matches!(
        action,
        rs::WebSearchToolCallAction::Search(search)
            if search.query.as_deref().map_or(false, str::is_empty)
                && search.sources.as_ref().is_none_or(|sources| sources.is_empty())
    )
}

/// Remove the sentinel `action` from replayed `web_search_call` input items
/// after request serialization. Codex sent these items without an action;
/// round-tripping them the same way preserves wire fidelity, and the backend
/// accepts actionless items (it produced them).
/// (apex-ayl.77; verbatim from open-grok@049664b5
/// xai-grok-sampling-types/src/conversation.rs:4218-4234.)
pub fn strip_sentinel_web_search_actions(body: &mut serde_json::Value) {
    let Some(input) = body.get_mut("input").and_then(|v| v.as_array_mut()) else {
        return;
    };
    for item in input.iter_mut() {
        if item.get("type").and_then(|t| t.as_str()) != Some("web_search_call") {
            continue;
        }
        let is_sentinel = item.get("action").is_some_and(|action| {
            serde_json::from_value::<rs::WebSearchToolCallAction>(action.clone())
                .is_ok_and(|action| is_sentinel_web_search_action(&action))
        });
        if is_sentinel && let Some(obj) = item.as_object_mut() {
            obj.remove("action");
        }
    }
}

/// Preserve the exact replacement history returned by Codex remote
/// compaction (the `compaction` output item over the streaming `/responses`
/// endpoint).
///
/// Compact output is not a normal `Response`: it is an array of input-ready
/// `ResponseItem`s and can contain the provider-only `compaction` variant.
/// Treat each element as opaque, ordered context so a later Codex turn sends
/// it back byte-for-byte even when the local typed API dependency is older
/// than the server contract.
pub fn codex_compact_output_to_conversation_items(
    output: Vec<serde_json::Value>,
) -> std::result::Result<Vec<ConversationItem>, String> {
    let mut retained = Vec::new();
    for (index, raw) in output.into_iter().enumerate() {
        let object = raw
            .as_object()
            .ok_or_else(|| format!("compact output item {index} is not an object"))?;
        let item_type = object
            .get("type")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("compact output item {index} has no type"))?;
        // Match codex-rs's post-endpoint retention boundary. Base developer
        // instructions are reattached locally, while transient reasoning and
        // tool plumbing from the compaction operation must not become live
        // conversation history.
        let keep = match item_type {
            "message" => matches!(
                object.get("role").and_then(serde_json::Value::as_str),
                Some("user" | "assistant")
            ),
            "agent_message" | "compaction" | "context_compaction" => true,
            _ => false,
        };
        if !keep {
            continue;
        }
        let provider_id = object
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("codex_compact_{index}_{item_type}"));
        retained.push(ConversationItem::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                id: provider_id,
                raw,
                cross_provider_fallback: None,
                mint_tag: None,
            }),
        }));
    }
    if retained.is_empty() {
        return Err("compact output contained no supported replacement history".to_owned());
    }
    Ok(retained)
}

/// Strip only `urls`.
/// Invariant: replaces parts in place, never adds or removes a `ConversationItem` (the `&mut [_]` signature cannot resize).
pub fn strip_images_by_url(items: &mut [ConversationItem], urls: &[Arc<str>]) -> usize {
    strip_images_where(items, |url| urls.iter().any(|u| u.as_ref() == url)).len()
}

/// Item-level form of [`ConversationRequest::strip_model_bound_state`]: drops every
/// model-bound item (`Reasoning` + `BackendToolCall`) and — pair-atomically (XW-ORPHAN-1,
/// apex-ayl.74) — the `ToolResult` paired to every dropped `BackendToolCall`; returns
/// the count dropped (calls + their orphaned results).
/// Single source of truth for what is model-bound: the sampler's in-flight request
/// strip and the chat-state's persisted strip (XSWITCH-1, apex-ayl.58) must never
/// diverge. `0` on an already-stripped slice makes both call sites fail closed.
pub fn drop_model_bound_items(items: &mut Vec<ConversationItem>) -> usize {
    // XW-ORPHAN-1 (apex-ayl.74): the old single pass never dropped a
    // `ToolResult`, so dropping its `BackendToolCall` orphaned the result —
    // the orphaned `function_call_output` then rode the strip-retry wire,
    // the exact class-(b) `Invalid 'input[N].call_id'` 400 (qwen preplan
    // H-1) this net exists to keep off the wire. Pass 1 collects the ids of
    // the calls being dropped (every `BackendToolCall` — none are retained);
    // pass 2 drops the paired results with them. A `ToolResult` paired to a
    // SURVIVING assistant tool call is kept: Assistants are never stripped,
    // so such a result is not an orphan. Idempotent, fail-closed.
    // Owned ids: the set must not borrow `items` (the pass-2 `retain`
    // mutably borrows the same vec).
    let dropped_backend_call_ids: std::collections::HashSet<String> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::BackendToolCall(call) => Some(call.id().to_owned()),
            // Nothing else contributes an id this strip co-drops. A Discovery
            // `call_id` is named out: it joins a `tool_search_output`, not a
            // `ToolResult`, and no `ToolResult` is ever paired to it.
            ConversationItem::Discovery { .. }
            | ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::Reasoning(_) => None,
        })
        .collect();
    let before = items.len();
    items.retain(|item| match item {
        ConversationItem::Reasoning(_) | ConversationItem::BackendToolCall(_) => false,
        ConversationItem::ToolResult(result) => {
            !dropped_backend_call_ids.contains(result.tool_call_id.as_str())
        }
        // A-26, named rather than inherited from the old wildcard: a discovery pair
        // is provider-side loaded-tool state, NOT model-bound continuation state. The
        // provider reconstructs the loaded set from `tool_search_output` in history, so
        // dropping it here would desynchronise the provider invisibly. Consequence
        // this strip cannot fix (recorded in `projection.rs`'s DiscoveryTier doc): the
        // reactive net is a strict ONE retry, and on a history whose only strippable
        // state is the discovery pair this returns `0` and the retry fails closed
        // (`xai-grok-sampler/src/retry.rs:135-136`), so a foreign row that rejects
        // `tool_search` items cannot be rescued by stripping. Teaching the net that
        // class needs wire evidence per row class (wire invariant C4), not a wildcard.
        ConversationItem::Discovery { .. } => true,
        ConversationItem::System(_) | ConversationItem::User(_) | ConversationItem::Assistant(_) => {
            true
        }
    });
    before.saturating_sub(items.len())
}

/// Send-boundary orphan cleanup (XW-ORPHAN-1, apex-ayl.74): drops every
/// `ToolResult` whose `tool_call_id` matches no live call — the live-call
/// set is `Assistant.tool_calls[].id` ∪ `BackendToolCallItem::id()`. A
/// dangling `function_call_output` is exactly the predicted Azure
/// `Invalid 'input[N].call_id'` 400 (class (b)); the responses wire has no
/// other orphan cleanup (the messages-wire `clean_orphaned_items` does not
/// apply here), and any future provenance partial strip can mint one.
/// Runs at the owned /responses send entries BEFORE any splice-index
/// computation: carrier splice indexes are derived from the TYPED item
/// positions, so filtering inside the builder would shift them (the H-3
/// forward hazard). Returns the count dropped; `0` on a clean request is
/// the fail-closed no-op (byte-identical serialized input). Idempotent.
pub fn drop_orphaned_tool_results(items: &mut Vec<ConversationItem>) -> usize {
    // Owned ids: the set must not borrow `items` (the `retain` below
    // mutably borrows the same vec).
    let live_call_ids: std::collections::HashSet<String> = items
        .iter()
        .flat_map(|item| match item {
            ConversationItem::Assistant(assistant) => assistant
                .tool_calls
                .iter()
                .map(|call| call.id.to_string())
                .collect::<Vec<_>>(),
            ConversationItem::BackendToolCall(call) => vec![call.id().to_string()],
            // A discovery `call_id` is deliberately NOT a live-call owner: a client
            // `tool_search` is answered by a `tool_search_output`, never by a
            // `function_call_output`, so counting it here would keep a genuinely
            // orphaned `function_call_output` on the wire — the exact Azure
            // `Invalid 'input[N].call_id'` 400 this pass exists to remove. The pair
            // itself is never orphan-checked here (H-8 owns that, at the lint).
            ConversationItem::Discovery { .. }
            | ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::Reasoning(_) => Vec::new(),
        })
        .collect();
    let before = items.len();
    items.retain(|item| {
        !matches!(
            item,
            ConversationItem::ToolResult(result)
                if !live_call_ids.contains(result.tool_call_id.as_str())
        )
    });
    before.saturating_sub(items.len())
}

/// Replaces a stripped user image.
/// Deliberately verbose, like the eviction placeholder: a silently-stripped image otherwise induces confident hallucination of its contents.
pub const IMAGE_STRIP_PLACEHOLDER: &str = "[image removed — the server could not process it; \
     its contents are unavailable. Ask the user to re-attach the image if it is still needed.]";

/// User images become [`IMAGE_STRIP_PLACEHOLDER`]; tool-result images are dropped (a placeholder there is invisible to the conversion layers).
fn strip_images_where(
    items: &mut [ConversationItem],
    mut should_strip: impl FnMut(&str) -> bool,
) -> Vec<Arc<str>> {
    let mut stripped = Vec::new();
    for item in items {
        match item {
            ConversationItem::User(user) => {
                for part in &mut user.content {
                    match part {
                        ContentPart::Image { url } if should_strip(url) => {
                            stripped.push(Arc::clone(url));
                            *part = ContentPart::Text {
                                text: Arc::<str>::from(IMAGE_STRIP_PLACEHOLDER),
                            };
                        }
                        ContentPart::Image { .. } | ContentPart::Text { .. } => {}
                    }
                }
            }
            ConversationItem::ToolResult(t) => {
                t.images.retain(|part| match part {
                    ContentPart::Image { url } if should_strip(url) => {
                        stripped.push(Arc::clone(url));
                        false
                    }
                    ContentPart::Image { .. } | ContentPart::Text { .. } => true,
                });
            }
            // A discovery item has no `ContentPart` at all — its payload is opaque
            // provider JSON — so it can carry no image to strip, and the strip
            // passes must not touch it (A-26).
            ConversationItem::Discovery { .. } => {}
            // Exhaustive on purpose, the items here and the content parts above
            // A future image-bearing variant of either must choose its strip behavior here, not silently keep images
            ConversationItem::System(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_) => {}
        }
    }
    stripped
}

/// Tool choice options
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationToolChoice {
    /// Model decides whether to use tools
    Auto,
    /// Model must not use tools
    None,
    /// Model must use a tool
    Required,
    /// Model must use a specific tool
    Function(String),
}

/// Per-tool cache breakpoint placement (F5, apex-ayl.114): `Last` marks the
/// final tool with a ttl-less ephemeral cache_control (spends the free 4th
/// marker slot); `Off` (and `None` on resolved configs) = no tool marker.
/// Row key `tools_cache_breakpoint` (plural) takes the string `off` | `last`
/// (case-insensitive; unknown values are soft-refused at the config layer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolCacheBreakpoint {
    Off,
    Last,
}

// ============================================================================
// Conversation Response
// ============================================================================

/// Why the model stopped generating.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::AsRefStr, strum::IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum StopReason {
    /// Model finished naturally
    Stop,
    /// Hit token limit
    Length,
    /// Model wants to call tools
    ToolCalls,
    /// Content was filtered
    ContentFilter,
    /// The model's context window was exceeded mid-generation (messages wire
    /// `model_context_window_exceeded`; responses wire `max_prompt_tokens`
    /// incomplete reason). Distinct from `Length`: NEVER length-salvaged (it
    /// `Pass`es every `LengthPolicy`), so the actor and shell salvage gates both
    /// structurally exit; arms pre-turn compaction for the next turn (spec L4286).
    /// Provenance: frozen-spec@2cbc222c §6.3 L4280/L4286.
    ContextWindowExceeded,
}
impl From<FinishReason> for StopReason {
    fn from(fr: FinishReason) -> Self {
        match fr {
            FinishReason::Stop => StopReason::Stop,
            FinishReason::Length => StopReason::Length,
            FinishReason::ToolCalls | FinishReason::FunctionCall => StopReason::ToolCalls,
            FinishReason::ContentFilter => StopReason::ContentFilter,
        }
    }
}

/// Token usage statistics, normalized across OpenAI Chat Completions, OpenAI Responses, and
/// Anthropic Messages backends. `prompt_tokens` is always the FULL prompt size (uncached + cache
/// reads + cache writes) and `cached_prompt_tokens` is only the cache-hit subset; do not subtract.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
    pub reasoning_tokens: u32,
    /// Prompt tokens served from cache (the cache-hit subset of `prompt_tokens`).
    /// OpenAI: `prompt_tokens_details.cached_tokens`. Messages: `cache_read_input_tokens`.
    #[serde(default)]
    pub cached_prompt_tokens: u32,
    /// Prompt tokens written to cache this call (Messages `cache_creation_input_tokens`, billed at ~1.25x).
    /// OpenAI-family: `prompt_tokens_details.cache_write_tokens` (chat) /
    /// `input_tokens_details.cache_write_tokens` (responses); 0 only when the backend reports none.
    #[serde(default)]
    pub cache_creation_prompt_tokens: u32,
    /// Messages `usage.cache_creation.ephemeral_5m_input_tokens` (the 5m-TTL creation subset of
    /// `cache_creation_prompt_tokens`). 0 only when the backend reports no split (or non-Messages wire).
    #[serde(default)]
    pub cache_creation_5m_input_tokens: u32,
    /// Messages `usage.cache_creation.ephemeral_1h_input_tokens` (billed at the 1h multiplier).
    #[serde(default)]
    pub cache_creation_1h_input_tokens: u32,
}

impl TokenUsage {
    pub fn record_on_span(&self, span: &tracing::Span) {
        span.record("prompt_tokens", self.prompt_tokens);
        span.record("completion_tokens", self.completion_tokens);
        span.record("reasoning_tokens", self.reasoning_tokens);
        span.record("cached_prompt_tokens", self.cached_prompt_tokens);
    }
}

impl From<Usage> for TokenUsage {
    fn from(u: Usage) -> Self {
        let cached_prompt_tokens = u
            .prompt_tokens_details
            .as_ref()
            .map_or(0, |d| d.cached_tokens);
        let cache_creation_prompt_tokens = u
            .prompt_tokens_details
            .as_ref()
            .map_or(0, |d| d.cache_write_tokens);
        Self {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            total_tokens: u.total_tokens,
            reasoning_tokens: u
                .completion_tokens_details
                .as_ref()
                .map_or(0, |d| d.reasoning_tokens),
            cached_prompt_tokens,
            cache_creation_prompt_tokens,
            // The OpenAI `Usage` wire has no TTL split ⇒ the projection never invents one.
            cache_creation_5m_input_tokens: 0,
            cache_creation_1h_input_tokens: 0,
        }
    }
}

/// Response from a conversation turn.
/// Helpers (`assistant()`, `empty_reason()`, etc.) treat the trailing Assistant as "the response message" for backwards-compatible call sites.
#[derive(Debug, Clone)]
pub struct ConversationResponse {
    /// The flat ordered list of items produced by this turn.
    /// The trailing item is always an `Assistant` item (possibly with empty content if the model only emitted reasoning or tool calls).
    pub items: Vec<ConversationItem>,
    /// Why the model stopped generating
    pub stop_reason: Option<StopReason>,
    /// Token usage statistics
    pub usage: Option<TokenUsage>,
    /// Server cost in USD ticks (1 USD = 1e10).
    /// `None` when unreported.
    /// Capture sites must normalize with [`reported_cost_ticks`].
    pub cost_usd_ticks: Option<i64>,
    /// Number of `AgentMessageChunk` (text-only) streaming events emitted during this response.
    /// Reasoning/thought chunks are **not** counted.
    /// The caller should then emit a fallback `AgentMessageChunk` so downstream consumers see the turn as complete.
    pub message_chunks_emitted: u64,
    /// Server-reported doom-loop triggers for this response (Responses API only, opt-in via the `x-grok-doom-loop-check` header).
    /// Empty when the check is disabled or nothing was reported; deduplicated by raw label.
    /// See [`crate::doom_loop`].
    pub doom_loop_signals: Vec<crate::doom_loop::DoomLoopSignal>,
    /// Provider-supplied human-readable stop detail, when reported (e.g. a content-filter refusal explanation).
    /// Backend-neutral: normalized from the wire (Messages `message_delta.stop_details.explanation`).
    /// `None` otherwise and on backends that don't report one.
    pub stop_message: Option<String>,
    /// Provider message id (Messages `message.id`); `None` on backends that do not carry one (OAI Chat Completions / Responses).
    pub message_id: Option<String>,
    /// Wire stop reason before it collapses into [`StopReason`]: verbatim on the Messages backend.
    /// On the Responses backend only length cuts on tool-less turns are carried.
    /// `None` when unreported.
    pub raw_stop_reason: Option<String>,
    /// The provider's matched stop sequence (Messages API `message_delta.stop_sequence`).
    /// Present only when the model stopped on a configured stop sequence.
    /// `None` otherwise and on backends that do not report one (OAI Chat Completions / Responses).
    pub stop_sequence: Option<String>,
}

/// Normalize a wire cost-ticks value at capture.
/// The REST layer backfills `0` for unreported cost, and negative ticks are never valid, so both become `None` ("unreported", never "free").
/// Every ingestion path must route through this before storing [`ConversationResponse::cost_usd_ticks`].
pub fn reported_cost_ticks(raw: Option<i64>) -> Option<i64> {
    raw.filter(|&t| t > 0)
}

impl ConversationResponse {
    /// The trailing `Assistant` item, if any.
    /// The producer (`response_to_conversation_items` and the streaming consumers) always appends exactly one Assistant item.
    /// This returns `None` defensively for ad-hoc constructions in tests.
    pub fn assistant(&self) -> Option<&AssistantItem> {
        self.items.iter().rev().find_map(|item| match item {
            ConversationItem::Assistant(a) => Some(a),
            // Named per ruling apex-waj.18 rule 2: a discovery sibling is not the
            // trailing assistant and does not stop the reverse scan (the producer
            // appends the Assistant last, so a pair before it is still skipped).
            ConversationItem::Discovery { .. }
            | ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_) => None,
        })
    }

    /// Mutable view of the trailing `Assistant` item.
    pub fn assistant_mut(&mut self) -> Option<&mut AssistantItem> {
        self.items.iter_mut().rev().find_map(|item| match item {
            ConversationItem::Assistant(a) => Some(a),
            // Same decision as [`Self::assistant`].
            ConversationItem::Discovery { .. }
            | ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_) => None,
        })
    }

    /// Trailing assistant text content, or empty string when the response has no assistant item (or the assistant carries no text).
    /// Used by classifier / dream / summarization call sites that only care about the visible model output.
    pub fn assistant_text(&self) -> String {
        self.assistant()
            .map(|a| a.content.as_ref().to_owned())
            .unwrap_or_default()
    }

    /// Reasoning siblings that precede the trailing `Assistant`, in order.
    /// Used by streaming consumers and the empty-response retry logic that previously inspected `AssistantItem.reasoning`.
    pub fn reasoning_items(&self) -> impl Iterator<Item = &rs::ReasoningItem> {
        self.items.iter().filter_map(|item| match item {
            ConversationItem::Reasoning(r) => Some(&r.item),
            // Named per ruling apex-waj.18 rule 2 — a discovery sibling is not a
            // reasoning item and does not end the scan.
            ConversationItem::Discovery { .. }
            | ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::Assistant(_)
            | ConversationItem::ToolResult(_)
            | ConversationItem::BackendToolCall(_) => None,
        })
    }

    /// Native discovery items (the `tool_search_call` / `tool_search_output` pair)
    /// produced by this turn, in emission order.
    ///
    /// This is a convenience VIEW, not the persistence seam (cut review WAJ21R2-06): the
    /// shell persists a turn by pushing the WHOLE `items` vector through
    /// `ChatStateHandle::push_model_output`, so a Discovery row reaches
    /// `chat_history.jsonl` whether or not anyone calls this. That persistence is pinned by
    /// `xai-chat-state`'s `actor::tests::push_model_output_persists_both_halves_of_a_discovery_pair`
    /// — nothing here enforces it, so do not read this iterator as the reason the pair is on
    /// disk. It exists for callers that want the pair alone (and, like its neighbour
    /// `backend_tool_items`, currently has no production caller).
    pub fn discovery_items(&self) -> impl Iterator<Item = &tool_search::ToolSearchItem> {
        self.items.iter().filter_map(ConversationItem::discovery)
    }

    /// Backend-executed tool calls (web search, X search, code interpreter) produced by this turn, in emission order.
    /// These are sibling items in `items` and must also be persisted to the conversation alongside the trailing `Assistant`.
    pub fn backend_tool_items(&self) -> impl Iterator<Item = &ConversationItem> {
        self.items
            .iter()
            .filter(|item| matches!(item, ConversationItem::BackendToolCall(_)))
    }

    /// Classify why the response is empty, if it is.
    ///
    /// Returns `Some(reason)` when the response has no visible content and no tool calls (the
    /// conditions that trigger resampling). A client-executed discovery call is meaningful
    /// content — a lone in-flight client call admitted by the decode seam (the D19 R1
    /// carve-out) returns `None` so it reaches the turn loop for the answer arm instead of
    /// being resampled as empty.
    pub fn empty_reason(&self) -> Option<crate::error::EmptyReason> {
        use crate::error::EmptyReason;
        // A client-executed discovery call is meaningful content (the model is requesting a
        // tool search), so the response is not empty: the lone in-flight client call admitted
        // by the decode seam (the D19 R1 carve-out) must reach the turn loop for the answer
        // arm to fire, not be resampled as empty.
        if self.discovery_items().any(|item| item.is_client_call()) {
            return None;
        }
        // Native execution is visible backend output even without assistant text.
        if self.backend_tool_items().any(|item| {
            matches!(
                item,
                ConversationItem::BackendToolCall(BackendToolCallItem {
                    kind: BackendToolKind::GeminiCodeExecution(_)
                        | BackendToolKind::GeminiInteractionsServerTool(_),
                })
            )
        }) {
            return None;
        }
        let Some(a) = self.assistant() else {
            return Some(EmptyReason::NoVisibleContent);
        };
        if !a.content.is_empty() || !a.tool_calls.is_empty() {
            return None;
        }
        let has_reasoning = self
            .reasoning_items()
            .any(|r| !r.summary.is_empty() || r.content.is_some() || r.encrypted_content.is_some());
        if has_reasoning {
            Some(EmptyReason::ReasoningOnly)
        } else {
            Some(EmptyReason::NoVisibleContent)
        }
    }

    /// Check if the response is effectively empty (no content, no tool calls — a
    /// client-executed discovery call or native code execution counts as content).
    ///
    /// Reasoning-only responses are considered empty so the retry logic resamples.
    pub fn is_empty(&self) -> bool {
        self.empty_reason().is_some()
    }

    /// Get tool calls from the assistant message, if any
    pub fn tool_calls(&self) -> &[ToolCall] {
        self.assistant()
            .map(|a| a.tool_calls.as_slice())
            .unwrap_or(&[])
    }

    /// Returns the assistant text when `AgentMessageChunk` events were lost during streaming (e.g. after an empty-response retry).
    /// The caller then emits it as a fallback.
    /// Returns `None` when streaming already delivered the text or when the response has no text content.
    pub fn fallback_text(&self) -> Option<String> {
        if self.message_chunks_emitted > 0 {
            return None;
        }
        let text = self
            .assistant()
            .map(|a| a.content.as_ref().to_owned())
            .unwrap_or_default();
        if text.is_empty() { None } else { Some(text) }
    }
}

// ============================================================================
// ConversationItem Constructors
// ============================================================================


// ============================================================================
// ConversationItem Constructors
// ============================================================================

impl ConversationItem {
    /// Create the request's system prompt, tagged [`SyntheticReason::Primary`].
    pub fn system(content: impl Into<String>) -> Self {
        Self::System(SystemItem {
            content: Arc::<str>::from(content.into()),
            synthetic_reason: SyntheticReason::Primary,
        })
    }

    /// Create a user message with text content, tagged [`SyntheticReason::Human`] for real user input.
    /// For synthetic injections, use a dedicated constructor such as [`ConversationItem::user_meta`] or [`ConversationItem::system_reminder`].
    pub fn user(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::Human,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Create a user message with multiple content parts, tagged [`SyntheticReason::Human`] for real user input.
    pub fn user_with_parts(parts: Vec<ContentPart>) -> Self {
        Self::User(UserItem {
            content: parts,
            synthetic_reason: SyntheticReason::Human,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Create a synthetic user message for metadata injection.
    /// Used by the compaction pipeline to inject file contents as plain-text user messages.
    /// Tagged with [`SyntheticReason::CompactionMeta`] so downstream code (pruning, compaction helpers) skips it.
    pub fn user_meta(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::CompactionMeta,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Create a synthetic user message for a runtime system reminder.
    /// Used for injected `<system-reminder>` content such as skill discovery updates and plan-mode reminders.
    /// Tagged with [`SyntheticReason::SystemReminder`] so downstream code can skip it when counting real user prompts.
    pub fn system_reminder(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::SystemReminder,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// The synthetic continue reminder, tagged [`SyntheticReason::LengthContinue`].
    pub fn length_continue_reminder(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::LengthContinue,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Return the working-directory generation carried by this switch reminder.
    pub fn working_directory_switch_generation(&self) -> Option<u64> {
        match self {
            Self::User(user)
                if user.synthetic_reason == SyntheticReason::WorkingDirectorySwitch =>
            {
                user.cwd_generation
            }
            // Only the CWD-switch reminder carries a generation; every other item
            // (a discovery pair included) has none.
            Self::System(_)
            | Self::User(_)
            | Self::Assistant(_)
            | Self::ToolResult(_)
            | Self::BackendToolCall(_)
            | Self::Reasoning(_)
            | Self::Discovery { .. } => None,
        }
    }

    /// User message containing project instructions (AGENTS.md / CLAUDE.md).
    /// Tagged [`SyntheticReason::ProjectInstructions`] for spawn-time idempotence.
    /// Once in the conversation, it MUST NOT be replaced or re-inserted; see the variant docstring.
    pub fn project_instructions(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::ProjectInstructions,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Working-directory switch reminder with a structural generation marker.
    pub fn working_directory_switch(content: impl Into<String>, cwd_generation: u64) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::WorkingDirectorySwitch,
            cwd_generation: Some(cwd_generation),
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Create a model-authored message received from another agent.
    pub fn agent_message(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::AgentMessage,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Create a synthetic user message for an auto-continue prompt.
    /// Used after compaction to tell the agent to keep working.
    /// Tagged with [`SyntheticReason::AutoContinue`] so it is not counted as a real user prompt by truncation / rewind logic.
    pub fn auto_continue(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::AutoContinue,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Create a synthetic user message for an auto-recovery retry prompt.
    /// Used by the auto-recovery loop after a transient tool failure.
    /// Tagged with [`SyntheticReason::AutoRecovery`] so it is not counted as a real user prompt by truncation / rewind logic.
    pub fn auto_recovery(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::AutoRecovery,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Create a synthetic user message for a mid-turn interjection.
    /// Compaction, replay, and analytics can then distinguish it from real prompts and other synthetic injections.
    pub fn interjection(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::Interjection,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Auto-wake synthetic prompt for a completed background bash task.
    pub fn task_completed(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::TaskCompleted,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Auto-wake synthetic prompt for a completed background subagent.
    pub fn subagent_completed(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::SubagentCompleted,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Idle-gated notification drain (batched completions / monitor events).
    pub fn notification_drain(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::NotificationDrain,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Goal orchestrator summary turn.
    pub fn goal_summary(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::GoalSummary,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Goal-achievement classifier nudge injected after the classifier rejects an `update_goal(completed: true)` attempt.
    /// Tagged distinctly from `goal_summary` so trace tooling can tell the two synthetic user turns apart.
    /// The wire role/tag is the same `<system-reminder>` shape for both.
    pub fn goal_classifier_nudge(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::GoalClassifierNudge,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Scheduled task (`/loop`) prompt fired by the scheduler.
    pub fn scheduler_fired(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::SchedulerFired,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// See [`SyntheticReason::StopHookFeedback`].
    pub fn stop_hook_feedback(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: vec![ContentPart::Text {
                text: Arc::<str>::from(content.into()),
            }],
            synthetic_reason: SyntheticReason::StopHookFeedback,
            cwd_generation: None,
            prior_turn_interrupt: None,
            prompt_index: None,
        })
    }

    /// Create an assistant message
    pub fn assistant(content: impl Into<String>) -> Self {
        Self::Assistant(AssistantItem {
            content: Arc::<str>::from(content.into()),
            tool_calls: Vec::new(),
            model_id: None,
            model_fingerprint: None,
            reasoning_effort: None,
        })
    }

    /// Create an assistant message with a model ID.
    /// Reasoning, when present, lives as a separate sibling `ConversationItem::Reasoning(_)` placed before this item.
    /// Callers should push that item to the conversation list separately.
    pub fn assistant_with_model(content: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self::Assistant(AssistantItem {
            content: Arc::<str>::from(content.into()),
            tool_calls: Vec::new(),
            model_id: Some(model_id.into()),
            model_fingerprint: None,
            reasoning_effort: None,
        })
    }

    /// Create an assistant message that makes tool calls
    pub fn assistant_tool_calls(tool_calls: Vec<ToolCall>) -> Self {
        Self::Assistant(AssistantItem {
            content: Arc::<str>::from(""),
            tool_calls,
            model_id: None,
            model_fingerprint: None,
            reasoning_effort: None,
        })
    }

    /// Create a tool result message
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::ToolResult(ToolResultItem {
            tool_call_id: tool_call_id.into(),
            content: Arc::<str>::from(content.into()),
            images: Vec::new(),
            is_error: false,
            repair: None,
        })
    }

    /// Create a tool result message with inline images.
    ///
    /// The images are embedded directly in the tool result message sent to the API, rather than being deferred to a follow-up user message.
    pub fn tool_result_with_images(
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        images: Vec<ContentPart>,
    ) -> Self {
        Self::ToolResult(ToolResultItem {
            tool_call_id: tool_call_id.into(),
            content: Arc::<str>::from(content.into()),
            images,
            is_error: false,
            repair: None,
        })
    }

    /// Create a failed tool result message (wire: `"is_error": true`).
    /// Provenance: fresh — spec L3898-3902 (GAP-B4).
    pub fn tool_result_error(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::ToolResult(ToolResultItem {
            tool_call_id: tool_call_id.into(),
            content: Arc::<str>::from(content.into()),
            images: Vec::new(),
            is_error: true,
            repair: None,
        })
    }

    /// Create a failed tool result message with inline images
    /// (wire: `"is_error": true`). Provenance: fresh — spec L3898-3902.
    pub fn tool_result_error_with_images(
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        images: Vec<ContentPart>,
    ) -> Self {
        Self::ToolResult(ToolResultItem {
            tool_call_id: tool_call_id.into(),
            content: Arc::<str>::from(content.into()),
            images,
            is_error: true,
            repair: None,
        })
    }

    /// Get the role of this item
    pub fn role(&self) -> Role {
        match self {
            Self::System(_) => Role::System,
            Self::User(_) => Role::User,
            Self::Assistant(_) => Role::Assistant,
            Self::ToolResult(_) => Role::Tool,
            Self::BackendToolCall(item) => match &item.kind {
                BackendToolKind::CodexRawInput(raw) => raw.placeholder_role(),
                _ => Role::Assistant,
            },
            // Reasoning is part of the assistant's turn
            Self::Reasoning(_) => Role::Assistant,
            // Assistant, never Tool: `Role::Tool` makes the shared engine's
            // `CompactionItem::is_tool_result()` (xai-grok-compaction/src/item.rs)
            // true for a discovery item, which corrupts every split-snap predicate
            // that keys on it (`select.rs`). It is model-side state belonging to the
            // assistant's turn, like `Reasoning`.
            Self::Discovery { .. } => Role::Assistant,
        }
    }

    /// The native discovery payload, if this is a [`Self::Discovery`] item.
    /// The single accessor every consumer walks through — see the variant doc for
    /// why the payload is never re-wrapped or re-serialised.
    pub fn discovery(&self) -> Option<&tool_search::ToolSearchItem> {
        match self {
            Self::Discovery { item } => Some(item),
            // Named, not `_ =>`: a new variant must choose whether it carries
            // discovery state rather than silently reading as "no payload".
            Self::System(_)
            | Self::User(_)
            | Self::Assistant(_)
            | Self::ToolResult(_)
            | Self::BackendToolCall(_)
            | Self::Reasoning(_) => None,
        }
    }

    /// Origin of this item. `None` for Assistant, ToolResult, Reasoning, and BackendToolCall items, which have no origin metadata.
    pub fn synthetic_reason(&self) -> Option<&SyntheticReason> {
        match self {
            Self::User(u) => Some(&u.synthetic_reason),
            Self::System(s) => Some(&s.synthetic_reason),
            Self::Assistant(_)
            | Self::ToolResult(_)
            | Self::Reasoning(_)
            | Self::BackendToolCall(_)
            | Self::Discovery { .. } => None,
        }
    }

    /// Whether this is a `User` item typed by the user rather than synthesized by the runtime.
    pub fn is_human_user_turn(&self) -> bool {
        matches!(self, Self::User(u) if u.synthetic_reason.is_human())
    }

    /// Whether this is the system prompt that opens the conversation rather than a runtime-injected `System` item.
    pub fn is_primary_system_turn(&self) -> bool {
        matches!(self, Self::System(s) if s.synthetic_reason.is_primary())
    }

    /// Add an image to a user message. No-op for other message types.
    pub fn add_image(&mut self, url: impl Into<String>) {
        if let Self::User(user) = self {
            user.content.push(ContentPart::Image {
                url: Arc::<str>::from(url.into()),
            });
        }
    }

    /// Extract text content from this item
    pub fn text_content(&self) -> String {
        match self {
            Self::System(s) => s.content.as_ref().to_owned(),
            Self::User(u) => u
                .content
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text { text } => Some(text.as_ref()),
                    ContentPart::Image { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            Self::Assistant(a) => a.content.as_ref().to_owned(),
            Self::ToolResult(t) => t.content.as_ref().to_owned(),
            Self::BackendToolCall(b) => b.text_summary(),
            Self::Reasoning(r) => reasoning_item_text(r),
            // The bounded summary, never the payload: this arm is what every
            // `_ => text_content()` consumer reads (transcript renderers, recap,
            // prefix fingerprint, digests, the compaction byte estimate), and a
            // `tool_search_output` can carry tens of KB of tool definitions —
            // §6.7 ("bounded, stable model-visible items"). The bytes stay intact
            // for replay regardless of what this returns.
            Self::Discovery { item } => item.text_summary(),
        }
    }
}

// Shared-compaction L1 bridge: `CompactionItem` / `CompactionItemFactory`
// Lets the shared engine in `crates/common/xai-grok-compaction` operate over grok-build's `ConversationItem` without depending on this crate
// That preserves the `SyntheticReason` tags the replay / spawn-time idempotence guards rely on

// Shared-compaction L1 bridge: `CompactionItem` / `CompactionItemFactory`
// Lets the shared engine in `crates/common/xai-grok-compaction` operate over grok-build's `ConversationItem` without depending on this crate
// That preserves the `SyntheticReason` tags the replay / spawn-time idempotence guards rely on
impl xai_grok_compaction::CompactionItem for ConversationItem {
    fn role(&self) -> xai_grok_compaction::CompactionRole {
        use xai_grok_compaction::CompactionRole;
        // grok-build has no distinct `Developer` role; everything maps onto the four `Role` variants `ConversationItem::role()` already returns
        match self.role() {
            Role::System => CompactionRole::System,
            Role::User => CompactionRole::User,
            Role::Assistant => CompactionRole::Assistant,
            Role::Tool => CompactionRole::Tool,
        }
    }

    fn text(&self) -> Option<String> {
        // Tool results and tool-only assistant turns can be textless; the shared algorithms expect `None` rather than an empty string there
        let text = self.text_content();
        if text.is_empty() { None } else { Some(text) }
    }

    fn has_tool_requests(&self) -> bool {
        matches!(self, Self::Assistant(a) if !a.tool_calls.is_empty())
    }

    fn is_compaction_summary(&self) -> bool {
        // grok-build has no structural marker that uniquely identifies a prior compaction summary
        // Returning `false` is safe for the full-replace path, which does not consult this (it summarizes the whole conversation)
        // Revisit (add a dedicated marker) before routing grok-build history through the shared `history`/`inter` filter
        false
    }

    fn attachment_refs(&self) -> Vec<xai_grok_compaction::CompactionFileRef> {
        // grok-build `UserItem`s carry only `Text`/`Image { url }` content parts
        // There is no id-and-name attachment-ref concept like the chat harness's `GrokTurn` has
        // The full-replace path does not read this; revisit if image attachments need to survive into the `<grok_user_queries>` preamble
        Vec::new()
    }
}

impl xai_grok_compaction::CompactionItemFactory for ConversationItem {
    fn new_user(text: String) -> Self {
        Self::user(text)
    }

    fn new_user_meta(text: String) -> Self {
        Self::user_meta(text)
    }

    fn new_project_instructions(text: String) -> Self {
        Self::project_instructions(text)
    }

    fn new_system_reminder(text: String) -> Self {
        Self::system_reminder(text)
    }
}

/// Extract human-readable text from a Responses-API reasoning item by joining its `summary` parts (in order) followed by its `content` blocks.
/// Encrypted-only reasoning items return an empty string since their text is not user-visible.
pub fn reasoning_item_text(r: &rs::ReasoningItem) -> String {
    let mut parts: Vec<String> = Vec::new();
    for sp in &r.summary {
        match sp {
            rs::SummaryPart::SummaryText(t) => parts.push(t.text.clone()),
        }
    }
    if let Some(ref content) = r.content {
        for c in content {
            if let rs::ReasoningItemContent::ReasoningText(t) = c {
                parts.push(t.text.clone());
            }
        }
    }
    parts.join("\n")
}

/// Construct an `rs::ReasoningItem` carrying a single `SummaryText` part.
/// `id` is left empty because none of the synthesizing paths carry a stable upstream id.
/// `encrypted_content` is `None` because its only source is the Responses API itself.
pub fn synthesized_reasoning_item(text: impl Into<String>) -> rs::ReasoningItem {
    rs::ReasoningItem {
        // 0.42.1 widened `id` to `Option<String>`; keep the synthesized empty id as
        // `Some("")` so replayed bytes are unchanged (the fork serialized `id: ""`).
        id: Some(String::new()),
        summary: vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
            text: text.into(),
        })],
        content: None,
        encrypted_content: None,
        status: None,
    }
}

/// Splice a streaming-fallback reasoning text into a `Vec<ConversationItem>` produced by `response_to_conversation_items`.
/// If any existing `Reasoning` sibling already carries text, leave `items` untouched (the deltas are redundant); Otherwise, if there is a `Reasoning` sibling with no text, append a `SummaryText` part to it (avoids introducing a phantom sibling); Otherwise, insert a new `Reasoning(synthesized_reasoning_item(text))` immediately before the trailing `Assistant`.
pub fn inject_streaming_reasoning_fallback(items: &mut Vec<ConversationItem>, text: String) {
    if text.is_empty() {
        return;
    }
    let any_with_text = items.iter().any(|i| match i {
        ConversationItem::Reasoning(r) => r.summary.iter().any(|sp| match sp {
            rs::SummaryPart::SummaryText(t) => !t.text.is_empty(),
        }),
        // Named per ruling apex-waj.18 rule 2: only a Reasoning sibling can already
        // carry the fallback text.
        ConversationItem::Discovery { .. }
        | ConversationItem::System(_)
        | ConversationItem::User(_)
        | ConversationItem::Assistant(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::BackendToolCall(_) => false,
    });
    if any_with_text {
        return;
    }
    if let Some(ConversationItem::Reasoning(r)) = items
        .iter_mut()
        .find(|i| matches!(i, ConversationItem::Reasoning(_)))
    {
        r.summary
            .push(rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                text,
            }));
        return;
    }
    let pos = items
        .iter()
        .rposition(|i| matches!(i, ConversationItem::Assistant(_)))
        .unwrap_or(items.len());
    items.insert(
        pos,
        ConversationItem::Reasoning(synthesized_reasoning_item(text).into()),
    );
}

/// Reconstruct sibling `Reasoning` and `BackendToolCall` items from a legacy chat-history row's raw JSON.
/// We also write any newly-emitted ids back into the set so subsequent assistants don't re-emit.
/// Singular `reasoning` path: builds a synthetic `rs::ReasoningItem` from the legacy `ReasoningContent { text, encrypted, id }`. `id` is preserved when present; some thinking blocks never carried one
pub fn upgrade_legacy_reasoning(
    raw: &serde_json::Value,
    sibling_btc_ids_seen: &mut std::collections::HashSet<String>,
) -> Vec<ConversationItem> {
    let mut siblings: Vec<ConversationItem> = Vec::new();
    let Some(obj) = raw.as_object() else {
        return siblings;
    };

    // v1 assistant: type == "assistant"
    let is_v1_assistant = obj.get("type").and_then(|t| t.as_str()) == Some("assistant");
    // v0 assistant: role == "assistant" with top-level reasoning_content
    let is_v0_assistant = obj.get("role").and_then(|r| r.as_str()) == Some("assistant");

    if !is_v1_assistant && !is_v0_assistant {
        return siblings;
    }

    // Path A: v1 with `raw_output` (backend-search era)
    // Expand each entry as `rs::OutputItem` and lift Reasoning / backend-tool items to siblings
    // `Message` / `FunctionCall` are already on the assistant row (content / tool_calls), so skip them
    if let Some(raw_output) = obj.get("raw_output").and_then(|v| v.as_array()) {
        for entry in raw_output {
            let Ok(item) = serde_json::from_value::<rs::OutputItem>(entry.clone()) else {
                continue;
            };
            match item {
                rs::OutputItem::Reasoning(r) => {
                    siblings.push(ConversationItem::Reasoning(r.into()));
                }
                rs::OutputItem::WebSearchCall(ws) if sibling_btc_ids_seen.insert(ws.id.clone()) => {
                    siblings.push(ConversationItem::BackendToolCall(BackendToolCallItem {
                        kind: BackendToolKind::WebSearch(ws),
                    }));
                }
                rs::OutputItem::CustomToolCall(ct)
                    if sibling_btc_ids_seen.insert(ct.id.clone()) =>
                {
                    siblings.push(ConversationItem::BackendToolCall(BackendToolCallItem {
                        kind: BackendToolKind::XSearch(ct),
                    }));
                }
                rs::OutputItem::CodeInterpreterCall(ci)
                    if sibling_btc_ids_seen.insert(ci.id.clone()) =>
                {
                    siblings.push(ConversationItem::BackendToolCall(BackendToolCallItem {
                        kind: BackendToolKind::CodeInterpreter(ci),
                    }));
                }
                _ => {}
            }
        }
        // raw_output is the highest-fidelity source; if it was present we ignore singular `reasoning`
        // The two are mutually exclusive in practice and raw_output is the superset
        return siblings;
    }

    // Path B: v1 with singular `reasoning: ReasoningContent` (earlier clients or chat-completions written as v1)
    if is_v1_assistant && let Some(reasoning) = obj.get("reasoning").and_then(|r| r.as_object()) {
        let text = reasoning.get("text").and_then(|t| t.as_str());
        let encrypted = reasoning.get("encrypted").and_then(|t| t.as_str());
        let id = reasoning
            .get("id")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        if let Some(item) = build_synthetic_reasoning(id, text, encrypted) {
            siblings.push(ConversationItem::Reasoning(item.into()));
        }
        return siblings;
    }

    // Path C: v0 `ChatRequestMessage` with top-level `reasoning_content`
    if is_v0_assistant
        && let Some(rc) = obj.get("reasoning_content").and_then(|t| t.as_str())
        && !rc.is_empty()
        && let Some(item) = build_synthetic_reasoning(String::new(), Some(rc), None)
    {
        siblings.push(ConversationItem::Reasoning(item.into()));
    }

    siblings
}

/// Build a `rs::ReasoningItem` from legacy text / encrypted strings.
/// Returns `None` when there's nothing to preserve.
fn build_synthetic_reasoning(
    id: String,
    text: Option<&str>,
    encrypted: Option<&str>,
) -> Option<rs::ReasoningItem> {
    let text = text.filter(|t| !t.is_empty());
    let encrypted = encrypted.filter(|e| !e.is_empty());
    if text.is_none() && encrypted.is_none() {
        return None;
    }
    let summary = match text {
        Some(t) => vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
            text: t.to_string(),
        })],
        None => Vec::new(),
    };
    Some(rs::ReasoningItem {
        id: Some(id),
        summary,
        content: None,
        encrypted_content: encrypted.map(String::from),
        status: None,
    })
}

impl UserItem {
    /// Add an image to this user message
    pub fn add_image(&mut self, url: impl Into<String>) {
        self.content.push(ContentPart::Image {
            url: Arc::<str>::from(url.into()),
        });
    }
}

impl AssistantItem {
    /// Add a tool call to this assistant message
    pub fn add_tool_call(&mut self, call: ToolCall) {
        self.tool_calls.push(call);
    }

    /// Set the model ID for this assistant message
    pub fn with_model_id(mut self, model_id: impl Into<String>) -> Self {
        self.model_id = Some(model_id.into());
        self
    }
}

impl ConversationItem {
    /// Set the model ID if this is an assistant message. No-op for other types.
    pub fn with_model_id(mut self, model_id: impl Into<String>) -> Self {
        if let Self::Assistant(ref mut a) = self {
            a.model_id = Some(model_id.into());
        }
        self
    }

    /// Mark this message as the genuine user turn that directly followed a user-interrupted turn (see [`PriorTurnInterrupt`]).
    /// No-op for any non-`User` variant, so callers can apply it unconditionally.
    pub fn set_prior_turn_interrupt(&mut self, interrupt: PriorTurnInterrupt) {
        if let Self::User(u) = self {
            u.prior_turn_interrupt = Some(interrupt);
        }
    }

    /// Record the prompt-turn index this user item starts (see [`UserItem::prompt_index`]).
    /// No-op for any non-`User` variant, so callers can apply it unconditionally.
    pub fn set_prompt_index(&mut self, prompt_index: usize) {
        if let Self::User(u) = self {
            u.prompt_index = Some(prompt_index);
        }
    }
}

// ============================================================================
// ConversationRequest Builder
// ============================================================================


// ============================================================================
// ConversationRequest Builder
// ============================================================================

impl ConversationRequest {
    /// Create a new empty conversation request
    pub fn new() -> Self {
        Self::default()
    }

    /// Create from a list of conversation items
    pub fn from_items(items: Vec<ConversationItem>) -> Self {
        Self {
            items,
            ..Default::default()
        }
    }

    /// Ordered `(flattened input position, exact provider item)` splices for
    /// the next turn on `dialect`. The sampler replaces the typed
    /// placeholders at these positions after request serialization — each
    /// dialect restores only its own provider-native history, so foreign
    /// opaque carriers never cross providers and unknown dialects splice
    /// nothing (fail-closed cross-provider behavior).
    ///
    /// xAI arm (apex-ayl.76): `XSearch` carriers replay as the native
    /// `x_search_call` wire item; on every other dialect the bounded
    /// provider-neutral placeholder the flattener emitted stays on the wire.
    pub fn raw_responses_input_replacements(
        &self,
        dialect: ResponsesReplayDialect,
    ) -> Vec<RawInputItemReplacement> {
        let mut replacements = Vec::new();
        let mut input_item_index = 0usize;
        for (item_idx, item) in self.items.iter().enumerate() {
            let value = match item {
                ConversationItem::BackendToolCall(backend) => match (dialect, &backend.kind) {
                    (
                        ResponsesReplayDialect::Codex,
                        BackendToolKind::CodexRawInput(raw),
                    ) => {
                        // Output `CompactionBody` stores `created_by`; the
                        // compaction input schema does not. First-party 400s
                        // `unknown_parameter` if a replayed compaction item
                        // carries it. Strip it on this splice only, and only
                        // when `type` is `compaction`. Storage is unchanged.
                        let mut value = raw.raw.clone();
                        if value.get("type").and_then(serde_json::Value::as_str)
                            == Some("compaction")
                            && let Some(fields) = value.as_object_mut()
                        {
                            fields.remove("created_by");
                        }
                        Some(value)
                    }
                    (ResponsesReplayDialect::Xai, BackendToolKind::XSearch(call)) => {
                        Some(x_search_call_wire_value(call))
                    }
                    // Cross-dialect pairs (an xAI carrier on the Codex wire,
                    // a Codex carrier on the xAI wire) and every `Other`
                    // dialect have no provider-native history they may
                    // receive; keep the match explicit so new dialects fail
                    // closed until their replay contract is defined.
                    // (donor parity: open-grok@049664b5
                    // conversation.rs:1766-1781.)
                    // This wildcard is over the (dialect, BackendToolKind) PAIR,
                    // not over `ConversationItem`, so it cannot swallow a new
                    // conversation variant — the outer `match item` names all seven.
                    _ => None,
                },
                // Native tool-discovery replay (apex-waj.21; U17-adjudicated form).
                // The flattened typed item is a bounded placeholder. The Codex arm
                // splices [`tool_search::ToolSearchItem::responses_replay_value`],
                // not `raw()`: storage keeps response-only keys such as
                // `created_by`, and the wire must not. `Other` and `Xai` splice
                // nothing.
                ConversationItem::Discovery { item: discovery } => match dialect {
                    // U17 (coordinator ruling, ADJUDICATION round 3, 2026-10-01T19:55Z; bead apex-lkqs 2026-10-01T21:05Z): the
                    // splice as written (`Some(discovery.raw().clone())`) is REFUSED
                    // for this arm — it put provider-minted `tsc_`/`tso_` bytes on
                    // the row class this arm serves (the Strict family / `model_family
                    // ∉ {codex, xai}`), and the only banked pair (`wire2-live3/req-004.json`)
                    // is a Codex-dialect request: its headers (`originator: codex_exec`,
                    // `x-codex-beta-features`) prove the Codex arm, not this one.
                    // Fail-closed until a per-row-class replay decision lands. The gate
                    // row pinned to `gemini-3.8-flash` is CONDITIONAL on that row
                    // declaring `supports_search_tool` (an unowned config change, N2).
                    ResponsesReplayDialect::Other => None,
                    // Donor parity: codex replays its own Responses pairs on this wire
                    // (`fixtures/codex/CX1-toolsearch-mcp-dryrun/next-turn.json`
                    // `input[3]`/`input[4]`, `CX3-toolsearch-5.5-LIVE/next-turn.json`
                    // `input[11]`/`input[12]`). Messages kinds are not Responses input.
                    // Splicing them is the M→R leak (`server_tool_use` /
                    // `tool_search_tool_result` on a Codex body). The placeholder stays,
                    // which covers a resumed session and a family switch whose
                    // compaction was skipped while a turn was in flight.
                    ResponsesReplayDialect::Codex => match discovery.kind() {
                        tool_search::ToolSearchKind::Call | tool_search::ToolSearchKind::Output => {
                            // A Server row with no deferred tool omits the declaration.
                            // Whether Responses accepts tool_search_call / tool_search_output
                            // in input with no tool_search declared is unknown, so this arm
                            // keeps the text placeholder, the same as Other.
                            let undeclared_server = self.tool_search == crate::ToolSearchMode::Server
                                && !responses::server_declares_hosted_tool_search(
                                    &self.tools,
                                    &self.hosted_tools,
                                    self.search_admission,
                                    self.tool_search,
                                );
                            let cross_family_m2 = (discovery.is_client_call()
                                || discovery.is_client_output())
                                && discovery
                                    .call_id()
                                    .is_some_and(|cid| cid.starts_with("toolu_"));
                            let m2_c8_ok = !cross_family_m2
                                || projection::client_discovery_complete_adj_idless(
                                    &self.items,
                                    item_idx,
                                );
                            debug_assert!(
                                m2_c8_ok,
                                "C8+/C9 violation: cross-family M2 client discovery item at index {item_idx} \
                                 reached Responses splice without a complete, adjacent, id-less pair"
                            );
                            if undeclared_server || !m2_c8_ok {
                                None
                            } else {
                                Some(discovery.responses_replay_value())
                            }
                        }
                        tool_search::ToolSearchKind::ServerToolUse
                        | tool_search::ToolSearchKind::ToolSearchToolResult
                        | tool_search::ToolSearchKind::InteractionsCall
                        | tool_search::ToolSearchKind::InteractionsOutput => None,
                    },
                    // No captured grok row models either item type; splicing an
                    // un-modelled input type is a hard 400 (the `compaction`
                    // precedent, `xai-grok-sampler/src/client.rs:2812-2820`), so keep
                    // the bounded placeholder the flattener emitted. Wire evidence
                    // per row class is what would change this arm (invariant C4).
                    ResponsesReplayDialect::Xai => None,
                },
                // Every other item type is fully modelled by the typed encoder, so
                // there is nothing to splice.
                ConversationItem::System(_)
                | ConversationItem::User(_)
                | ConversationItem::Assistant(_)
                | ConversationItem::ToolResult(_)
                | ConversationItem::Reasoning(_) => None,
            };
            if let Some(value) = value {
                replacements.push(RawInputItemReplacement {
                    input_item_index,
                    value,
                });
            }
            // Splice indices are the TYPED prefix sums: the encoder and this pass
            // must agree item-for-item, or `patch_raw_input_replacements`
            // (sampler client.rs:740) overwrites the wrong slot.
            input_item_index += responses::conversation_item_to_input_items(item).len();
        }
        replacements
    }

    /// Add an item to the conversation
    pub fn push(&mut self, item: ConversationItem) {
        self.items.push(item);
    }

    /// Set the model
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Set tools
    pub fn with_tools(mut self, tools: Vec<ToolSpec>) -> Self {
        self.tools = tools;
        self
    }

    /// Set tool choice
    pub fn with_tool_choice(mut self, choice: ConversationToolChoice) -> Self {
        self.tool_choice = Some(choice);
        self
    }

    /// Set temperature
    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// Set max output tokens
    pub fn with_max_output_tokens(mut self, max_tokens: u32) -> Self {
        self.max_output_tokens = Some(max_tokens);
        self
    }

    /// Set conversation ID header
    pub fn with_conv_id(mut self, conv_id: impl Into<String>) -> Self {
        self.x_grok_conv_id = Some(conv_id.into());
        self
    }

    /// Set request ID header
    pub fn with_req_id(mut self, req_id: impl Into<String>) -> Self {
        self.x_grok_req_id = Some(req_id.into());
        self
    }

    /// Set trace context for request logging.
    /// Accepts any type that implements `TraceContext` (i.e., `Clone + Send + Sync + Debug + 'static`).
    pub fn with_trace(mut self, trace: impl TraceContext + 'static) -> Self {
        self.trace = Some(Box::new(trace));
        self
    }

    pub fn with_json_schema(mut self, schema: serde_json::Value) -> Self {
        self.json_schema = Some(schema);
        self
    }
}

/// Calculate how many conversation items to keep so that everything from prompt-turn `target_prompt_index` onward is dropped.
/// **Before the first** [`UserItem::prompt_index`]: legacy rules apply. The first marker-less non-synthetic is the `<user_info>` preamble. Later non-synthetics and [`SyntheticReason::starts_prompt_turn`] synthetics are turns; **From the first marker onward**: only marked rows open turns; unmarked mid-turn phantoms (bash / permission followup) never open a cut.
///
/// The count it returns is pair-ATOMIC (apex-waj.21): every caller of this function
/// does `conversation.truncate(count)` — a rewind, a cancelled turn, a replay, a
/// fork copy — and a prompt boundary can fall BETWEEN a `tool_search_call` and the
/// `tool_search_output` that answers it. Truncating there persists half a pair,
/// which is the strict-backend 400 (lone call) or the provider loaded-tool-set
/// desync (lone output) that ruling apex-waj.18 A-26 exists to prevent. The snap
/// only moves DOWN, so the answer stays "drop this whole turn", never "keep half of
/// it"; `tool_search::snap_index_over_discovery_pairs` owns the grouping.
pub fn conversation_truncate_for_prompt(
    conversation: &[ConversationItem],
    target_prompt_index: usize,
) -> usize {
    let keep = conversation_truncate_unsnapped(conversation, target_prompt_index);
    tool_search::snap_index_over_discovery_pairs(conversation, keep)
}

fn conversation_truncate_unsnapped(
    conversation: &[ConversationItem],
    target_prompt_index: usize,
) -> usize {
    let first_marker = conversation.iter().find_map(|item| match item {
        ConversationItem::User(u) => u.prompt_index,
        // Only a `User` row carries a prompt marker; nothing else can open a turn,
        // a discovery pair included (it is provider state interleaved mid-turn).
        ConversationItem::System(_)
        | ConversationItem::Assistant(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::BackendToolCall(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::Discovery { .. } => None,
    });

    let Some(first_marker_idx) = first_marker else {
        return conversation_truncate_legacy(conversation, target_prompt_index);
    };

    let unmarked_prefix_turns = count_legacy_turns_until_marker(conversation);
    if unmarked_prefix_turns != first_marker_idx {
        return conversation_truncate_markers_only(conversation, target_prompt_index);
    }

    conversation_truncate_progressive(conversation, target_prompt_index)
}

fn conversation_truncate_markers_only(
    conversation: &[ConversationItem],
    target_prompt_index: usize,
) -> usize {
    for (i, item) in conversation.iter().enumerate() {
        let ConversationItem::User(user) = item else {
            continue;
        };
        if let Some(idx) = user.prompt_index
            && idx >= target_prompt_index
        {
            return i;
        }
    }
    conversation.len()
}

fn conversation_truncate_legacy(
    conversation: &[ConversationItem],
    target_prompt_index: usize,
) -> usize {
    let mut next_unmarked_index = 0usize;
    let mut seen_unmarked_preamble = false;

    for (i, item) in conversation.iter().enumerate() {
        let ConversationItem::User(user) = item else {
            continue;
        };

        let effective_index = match &user.synthetic_reason {
            SyntheticReason::Human if !seen_unmarked_preamble => {
                seen_unmarked_preamble = true;
                None
            }
            SyntheticReason::Human => Some(next_unmarked_index),
            reason if reason.starts_prompt_turn() => Some(next_unmarked_index),
            _ => None,
        };

        if let Some(idx) = effective_index {
            if idx >= target_prompt_index {
                return i;
            }
            next_unmarked_index = idx + 1;
        }
    }

    conversation.len()
}

/// Count legacy turns in the unmarked prefix (stops at the first marker).
fn count_legacy_turns_until_marker(conversation: &[ConversationItem]) -> usize {
    let mut turns = 0usize;
    let mut seen_unmarked_preamble = false;

    for item in conversation {
        let ConversationItem::User(user) = item else {
            continue;
        };
        if user.prompt_index.is_some() {
            break;
        }
        match &user.synthetic_reason {
            SyntheticReason::Human if !seen_unmarked_preamble => {
                seen_unmarked_preamble = true;
            }
            SyntheticReason::Human => turns += 1,
            reason if reason.starts_prompt_turn() => turns += 1,
            _ => {}
        }
    }
    turns
}

fn conversation_truncate_progressive(
    conversation: &[ConversationItem],
    target_prompt_index: usize,
) -> usize {
    let mut next_unmarked_index = 0usize;
    let mut seen_unmarked_preamble = false;
    let mut seen_marker = false;

    for (i, item) in conversation.iter().enumerate() {
        let ConversationItem::User(user) = item else {
            continue;
        };

        let effective_index = if let Some(idx) = user.prompt_index {
            seen_marker = true;
            Some(idx)
        } else if seen_marker {
            None
        } else {
            match &user.synthetic_reason {
                SyntheticReason::Human if !seen_unmarked_preamble => {
                    seen_unmarked_preamble = true;
                    None
                }
                SyntheticReason::Human => Some(next_unmarked_index),
                reason if reason.starts_prompt_turn() => Some(next_unmarked_index),
                _ => None,
            }
        };

        if let Some(idx) = effective_index {
            if idx >= target_prompt_index {
                return i;
            }
            if user.prompt_index.is_none() {
                next_unmarked_index = idx + 1;
            }
        }
    }

    conversation.len()
}

/// Transform CWD paths in conversation items (used for forked sessions).
/// This replaces source_cwd with target_cwd in text content.
pub fn transform_conversation_cwd(
    items: &mut [ConversationItem],
    source_cwd: &str,
    target_cwd: &str,
) {
    for item in items.iter_mut() {
        match item {
            ConversationItem::System(s) => {
                if s.content.contains(source_cwd) {
                    s.content = Arc::<str>::from(s.content.replace(source_cwd, target_cwd));
                }
            }
            ConversationItem::User(u) => {
                for part in u.content.iter_mut() {
                    if let ContentPart::Text { text } = part
                        && text.contains(source_cwd)
                    {
                        *text = Arc::<str>::from(text.replace(source_cwd, target_cwd));
                    }
                }
            }
            ConversationItem::Assistant(a) => {
                if a.content.contains(source_cwd) {
                    a.content = Arc::<str>::from(a.content.replace(source_cwd, target_cwd));
                }
                // Tool call arguments contain file paths that must also be rewritten.
                // The arguments field is a JSON-encoded string source_cwd appears as a literal substring (serde_json does not escape `/`), so str::replace is safe
                // Reverse (worktree to root): so the synced-back session doesn't reference a deleted worktree directory on the next turn
                for tc in &mut a.tool_calls {
                    if tc.arguments.contains(source_cwd) {
                        tc.arguments =
                            Arc::<str>::from(tc.arguments.replace(source_cwd, target_cwd));
                    }
                }
            }
            ConversationItem::ToolResult(t) => {
                if t.content.contains(source_cwd) {
                    t.content = Arc::<str>::from(t.content.replace(source_cwd, target_cwd));
                }
            }
            // Backend tool calls don't contain workspace paths, so there is nothing to rewrite
            ConversationItem::BackendToolCall(_) => {}
            // Rewriting `raw` is forbidden even when a `tool_search` query or a
            // discovered tool description names the old CWD: these are opaque
            // provider handles (wire invariant 6), and the byte-exact replay and the
            // cached prefix both depend on the bytes being the minted ones.
            ConversationItem::Discovery { .. } => {}
            // Reasoning items rarely reference CWD paths, but they can; patch both summary parts and content blocks defensively
            ConversationItem::Reasoning(r) => {
                for sp in r.summary.iter_mut() {
                    match sp {
                        rs::SummaryPart::SummaryText(t) => {
                            if t.text.contains(source_cwd) {
                                t.text = t.text.replace(source_cwd, target_cwd);
                            }
                        }
                    }
                }
                if let Some(ref mut content) = r.content {
                    for c in content.iter_mut() {
                        if let rs::ReasoningItemContent::ReasoningText(t) = c {
                            if t.text.contains(source_cwd) {
                                t.text = t.text.replace(source_cwd, target_cwd);
                            }
                        }
                    }
                }
            }
        }
    }
}

// ============================================================================
// Conversation Repair
// ============================================================================

/// Each variant maps to a distinct synthetic `ToolResult` body produced by [`repair_dangling_tool_calls`].
/// An earlier revision had a `PostProcessingFailed` variant; it is intentionally absent now.
#[derive(Debug, Clone, Copy)]
pub enum DanglingToolCallReason {
    /// User pressed Ctrl+C / aborted, or the cause cannot be determined.
    ///
    /// Default fallback when no more specific reason is plumbed through.
    UserCancelled,
    /// Harness halted the turn (internal error, policy guard, etc.).
    /// `class` is a stable taxonomy tag used by metrics and the synthetic message.
    /// It is `&'static str` because every call site is known at compile time.
    HarnessHalted { class: &'static str },
}

/// Insert synthetic `ToolResult` items for any tool calls that lack a result.
/// The API rejects this with "No tool output found for function call …".
///
/// Every synthetic pairing is flagged `is_error == true` (via
/// [`ConversationItem::tool_result_error`]): both [`DanglingToolCallReason`] variants are
/// the spec's cancelled/fatal class (spec L3898-3902), so a resumed or
/// aborted session must never present an unflagged success pairing for a
/// tool call that never produced output.
pub fn repair_dangling_tool_calls(
    conversation: &mut Vec<ConversationItem>,
    reason: DanglingToolCallReason,
) -> usize {
    repair_dangling_tool_calls_with(conversation, |_, name| {
        synthetic_dangling_result_text(name, reason)
    })
}

/// `resolve(tool_call_id, tool_name)` is only asked for tool calls that still
/// have no result; answered calls keep their existing result.
pub fn repair_dangling_tool_calls_with(
    conversation: &mut Vec<ConversationItem>,
    mut resolve: impl FnMut(&str, &str) -> String,
) -> usize {
    repair_dangling_tool_calls_stamped(conversation, |id, name| (resolve(id, name), None))
}

/// C11 dedicated discovery repair pass (binding condition 1).
///
/// Separate from the Assistant-anchored scan in [`repair_dangling_tool_calls_stamped`]:
/// scans committed client-executed `ToolSearchKind::Call` items directly (including
/// carrier-only responses where the Call sits before an Assistant with no `tool_calls`,
/// or where the Assistant was never committed). Every dangling client Call receives the
/// C4 zero-hit `ToolSearchItem::client_answer(call_id, [])` inserted after the last item
/// of that Call's response group (its Calls, its Assistant, and any Outputs already
/// pushed) and BEFORE any `ToolResult` of that response (synthetic or real).
pub fn repair_dangling_client_discovery_calls(conversation: &mut Vec<ConversationItem>) -> usize {
    repair_dangling_client_discovery_calls_filtered(conversation, None)
}

/// Scoped variant of [`repair_dangling_client_discovery_calls`] used by C10 F1
/// (`ReleaseAnswerWindow { call_ids }`) so a late drop guard from an aborted turn
/// repairs ONLY the `call_id`s it opened and never touches another turn's live Call.
pub fn repair_dangling_client_discovery_calls_for(
    conversation: &mut Vec<ConversationItem>,
    target_call_ids: &std::collections::BTreeSet<String>,
) -> usize {
    if target_call_ids.is_empty() {
        return 0;
    }
    repair_dangling_client_discovery_calls_filtered(conversation, Some(target_call_ids))
}

fn repair_dangling_client_discovery_calls_filtered(
    conversation: &mut Vec<ConversationItem>,
    target_call_ids: Option<&std::collections::BTreeSet<String>>,
) -> usize {
    use tool_search::{ToolSearchItem, ToolSearchKind};

    // Collect every call_id that already has a Discovery Output anywhere in history
    // (matches `tool_search.rs` discovery_groups keying).
    let answered: std::collections::HashSet<String> = conversation
        .iter()
        .filter_map(|item| match item {
            ConversationItem::Discovery { item }
                if item.kind() == ToolSearchKind::Output =>
            {
                item.call_id().map(str::to_owned)
            }
            _ => None,
        })
        .collect();

    let mut repairs: Vec<(usize, Vec<ConversationItem>)> = Vec::new();
    let mut i = 0;
    while i < conversation.len() {
        let is_client_call = matches!(
            conversation.get(i),
            Some(ConversationItem::Discovery { item })
                if item.kind() == ToolSearchKind::Call && item.is_client_executed()
        );
        if is_client_call {
            let mut pending_ids: Vec<String> = Vec::new();
            let mut seen_assistant = false;
            let mut seen_output = false;
            let mut j = i;
            while j < conversation.len() {
                match conversation.get(j) {
                    Some(ConversationItem::Discovery { item })
                        if item.kind() == ToolSearchKind::Call && item.is_client_executed() =>
                    {
                        if seen_assistant || seen_output {
                            break;
                        }
                        if let Some(cid) = item.call_id()
                            && target_call_ids.is_none_or(|ids| ids.contains(cid))
                            && !answered.contains(cid)
                            && !pending_ids.iter().any(|existing| existing == cid)
                        {
                            pending_ids.push(cid.to_owned());
                        }
                        j += 1;
                    }
                    Some(ConversationItem::Discovery { item })
                        if item.kind() == ToolSearchKind::Output && item.is_client_executed() =>
                    {
                        seen_output = true;
                        j += 1;
                    }
                    Some(ConversationItem::Discovery { .. }) => {
                        if seen_output {
                            break;
                        }
                        j += 1;
                    }
                    Some(ConversationItem::Assistant(_)) => {
                        if seen_assistant || seen_output {
                            break;
                        }
                        seen_assistant = true;
                        j += 1;
                    }
                    Some(
                        ConversationItem::Reasoning(_) | ConversationItem::BackendToolCall(_),
                    ) => {
                        if seen_assistant || seen_output {
                            break;
                        }
                        j += 1;
                    }
                    Some(
                        ConversationItem::ToolResult(_)
                        | ConversationItem::User(_)
                        | ConversationItem::System(_),
                    )
                    | None => break,
                }
            }
            if !pending_ids.is_empty() {
                let outputs: Vec<ConversationItem> = pending_ids
                    .into_iter()
                    .map(|cid| ConversationItem::Discovery {
                        item: ToolSearchItem::client_answer(&cid, Vec::new()),
                    })
                    .collect();
                repairs.push((j, outputs));
            }
            i = j;
            continue;
        }
        i += 1;
    }

    let total: usize = repairs.iter().map(|(_, s)| s.len()).sum();
    for (insert_at, outputs) in repairs.into_iter().rev() {
        conversation.splice(insert_at..insert_at, outputs);
    }
    total
}

/// [`repair_dangling_tool_calls_with`] where `resolve` also returns the
/// provenance stamp for the result it supplies (`None` for a supplied answer).
pub fn repair_dangling_tool_calls_stamped(
    conversation: &mut Vec<ConversationItem>,
    mut resolve: impl FnMut(&str, &str) -> (String, Option<ToolResultRepair>),
) -> usize {
    // C11 dedicated discovery pass runs BEFORE the ordinary Assistant-anchored
    // repair so zero-hit discovery Outputs always precede synthetic ToolResults.
    let discovery_repaired = repair_dangling_client_discovery_calls(conversation);

    // Phase 1: forward scan to find every assistant with unanswered tool calls.
    // We record (insert_position, synthetic_items) for each repair site.
    let mut repairs: Vec<(usize, Vec<ConversationItem>)> = Vec::new();
    let mut i = 0;

    while i < conversation.len() {
        if let Some(ConversationItem::Assistant(a)) = conversation.get(i)
            && !a.tool_calls.is_empty()
        {
            // Snapshot the call metadata we need (avoids borrowing `conversation`).
            let tool_calls: Vec<(Arc<str>, String)> = a
                .tool_calls
                .iter()
                .map(|tc| (tc.id.clone(), tc.name.clone()))
                .collect();

            // Collect answered IDs from the immediately following ToolResult items.
            // Discovery is transparent: a pair interleaved here is provider state,
            // not the end of the assistant's result run.
            let mut answered = std::collections::HashSet::new();
            let mut j = i + 1;
            while j < conversation.len() {
                match conversation.get(j) {
                    Some(ConversationItem::ToolResult(tr)) => {
                        answered.insert(tr.tool_call_id.clone());
                        j += 1;
                    }
                    Some(ConversationItem::Discovery { .. }) => j += 1,
                    Some(
                        ConversationItem::System(_)
                        | ConversationItem::User(_)
                        | ConversationItem::Assistant(_)
                        | ConversationItem::BackendToolCall(_)
                        | ConversationItem::Reasoning(_),
                    )
                    | None => break,
                }
            }

            // Build synthetic results for unanswered calls, preserving call order.
            let synthetic: Vec<ConversationItem> = tool_calls
                .iter()
                .filter(|(id, _)| !answered.contains(id.as_ref()))
                .map(|(id, name)| {
                    let (content, stamp) = resolve(id.as_ref(), name);
                    // merge: halt/cancel synthetic text stays is_error; real answers stay success
                    let mut item = if content.starts_with("Tool execution was cancelled by the user")
                        || content.starts_with("Tool execution was halted by the harness")
                    {
                        ConversationItem::tool_result_error(id.as_ref(), content)
                    } else {
                        ConversationItem::tool_result(id.as_ref(), content)
                    };
                    if let ConversationItem::ToolResult(result) = &mut item {
                        result.repair = stamp;
                    }
                    item
                })
                .collect();

            if !synthetic.is_empty() {
                repairs.push((j, synthetic));
            }

            i = j;
            continue;
        }
        i += 1;
    }

    // Phase 2: apply repairs in reverse index order so earlier indices stay valid.
    let ordinary_repaired: usize = repairs.iter().map(|(_, s)| s.len()).sum();
    for (insert_at, synthetic) in repairs.into_iter().rev() {
        conversation.splice(insert_at..insert_at, synthetic);
    }
    discovery_repaired + ordinary_repaired
}

/// Read-only counterpart to [`repair_dangling_tool_calls`].
/// Lets callers decide whether the repair *would* fire (and therefore already signal a cancellation to the model) without mutating the conversation.
pub fn has_dangling_tool_calls(conversation: &[ConversationItem]) -> bool {
    let mut i = 0;
    while i < conversation.len() {
        if let Some(ConversationItem::Assistant(a)) = conversation.get(i)
            && !a.tool_calls.is_empty()
        {
            // Collect answered IDs from the immediately following ToolResults.
            // Discovery is transparent here too — the read-only counterpart and
            // [`repair_dangling_tool_calls`] must agree on which calls are answered.
            let mut answered = std::collections::HashSet::new();
            let mut j = i + 1;
            while j < conversation.len() {
                match conversation.get(j) {
                    Some(ConversationItem::ToolResult(tr)) => {
                        answered.insert(tr.tool_call_id.clone());
                        j += 1;
                    }
                    Some(ConversationItem::Discovery { .. }) => j += 1,
                    Some(
                        ConversationItem::System(_)
                        | ConversationItem::User(_)
                        | ConversationItem::Assistant(_)
                        | ConversationItem::BackendToolCall(_)
                        | ConversationItem::Reasoning(_),
                    )
                    | None => break,
                }
            }
            if a.tool_calls
                .iter()
                .any(|tc| !answered.contains(tc.id.as_ref()))
            {
                return true;
            }
            i = j;
            continue;
        }
        i += 1;
    }
    false
}

/// Ids [`repair_dangling_tool_calls`] would answer, in call order, without mutating.
/// Same scan as [`has_dangling_tool_calls`]; lets a caller act on the ids before the repair is written.
pub fn dangling_tool_call_ids(conversation: &[ConversationItem]) -> Vec<String> {
    let mut ids = Vec::new();
    let mut i = 0;
    while i < conversation.len() {
        if let Some(ConversationItem::Assistant(a)) = conversation.get(i)
            && !a.tool_calls.is_empty()
        {
            let mut answered = std::collections::HashSet::new();
            let mut j = i + 1;
            while j < conversation.len() {
                match conversation.get(j) {
                    Some(ConversationItem::ToolResult(tr)) => {
                        answered.insert(tr.tool_call_id.clone());
                        j += 1;
                    }
                    Some(ConversationItem::Discovery { .. }) => j += 1,
                    Some(
                        ConversationItem::System(_)
                        | ConversationItem::User(_)
                        | ConversationItem::Assistant(_)
                        | ConversationItem::BackendToolCall(_)
                        | ConversationItem::Reasoning(_),
                    )
                    | None => break,
                }
            }
            ids.extend(
                a.tool_calls
                    .iter()
                    .filter(|tc| !answered.contains(tc.id.as_ref()))
                    .map(|tc| tc.id.to_string()),
            );
            i = j;
            continue;
        }
        i += 1;
    }
    ids
}

/// Indices of every `server_tool_use` discovery item that would reach the
/// Messages wire as a LONE half: no `tool_search_tool_result` answers its id, and
/// the user turn that follows its assistant turn is not made of tool_results only.
///
/// Wire basis (ant-harness probes, harness-lab
/// `swarm/kp-port-b/HANDOFF-ant-harness-r2.md` @49fa775a):
/// - q4 (400): `[.., server_tool_use]` (no result) then plain user text, both
///   hand-built and after a real `max_tokens` cut whose content was exactly
///   `[server_tool_use input {}]`.
/// - q1 (200): the same pending block next to a client `tool_use`, then a user
///   turn holding ONLY the client `tool_result` — kept here.
///
/// "The following user turn" is the run of user-side items (`ToolResult`,
/// `User`, `System`) after the block's assistant turn (`Assistant`, `Reasoning`,
/// `Discovery`, `BackendToolCall`), because the Messages encoder merges that run
/// into ONE user message (R1 same-role merge). The run is not tool_result-only
/// when it holds a `User`/`System` item, when it is empty (the history ends on
/// the assistant turn, so the encoder closes it with a `[Continue]` user
/// sentinel, `messages::repair_trailing_assistant`), or when it reaches the end
/// and `user_text_follows` says the caller is about to append user text.
pub fn lone_server_tool_use_indices(
    conversation: &[ConversationItem],
    user_text_follows: bool,
) -> Vec<usize> {
    use tool_search::ToolSearchKind;

    let is_assistant_side = |item: &ConversationItem| {
        matches!(
            item,
            ConversationItem::Assistant(_)
                | ConversationItem::Reasoning(_)
                | ConversationItem::Discovery { .. }
                | ConversationItem::BackendToolCall(_)
        )
    };
    let answered: std::collections::HashSet<&str> = conversation
        .iter()
        .filter_map(ConversationItem::discovery)
        .filter(|item| item.kind() == ToolSearchKind::ToolSearchToolResult)
        .filter_map(tool_search::ToolSearchItem::call_id)
        .collect();

    let mut lone = Vec::new();
    for (index, item) in conversation.iter().enumerate() {
        let Some(discovery) = item.discovery() else {
            continue;
        };
        if discovery.kind() != ToolSearchKind::ServerToolUse
            || discovery.call_id().is_some_and(|id| answered.contains(id))
        {
            continue;
        }
        let run_start = index
            + 1
            + conversation[index + 1..]
                .iter()
                .take_while(|next| is_assistant_side(next))
                .count();
        let run = conversation[run_start..]
            .iter()
            .take_while(|next| !is_assistant_side(next));
        let mut run_len = 0;
        let mut run_has_text = false;
        for next in run {
            run_len += 1;
            run_has_text |= !matches!(next, ConversationItem::ToolResult(_));
        }
        let reaches_end = run_start + run_len == conversation.len();
        if run_has_text || run_len == 0 || (reaches_end && user_text_follows) {
            lone.push(index);
        }
    }
    lone
}

/// Drop every lone `server_tool_use` ([`lone_server_tool_use_indices`]).
///
/// A-26 (never drop a discovery item) protects the loaded tool set, which lives
/// in the RESULT half. A `server_tool_use` nothing answered loaded nothing, and
/// sending it ahead of user text is the proven q4 400 that wedges the session,
/// so this discard is the deliberate exception: the Selected Messages encoder
/// (messages.rs) for guard finding F3 (W01). It is not run on stored history.
/// Answered pairs and the q1 pending shape are never touched. Returns the
/// number of items removed.
pub fn drop_lone_server_tool_uses(
    conversation: &mut Vec<ConversationItem>,
    user_text_follows: bool,
) -> usize {
    let lone = lone_server_tool_use_indices(conversation, user_text_follows);
    for &index in lone.iter().rev() {
        conversation.remove(index);
    }
    lone.len()
}

pub fn synthetic_dangling_result_text(name: &str, reason: DanglingToolCallReason) -> String {
    // Exhaustive match (no `_ =>` guard) so adding a new variant is a compile-time error at every call site that renders these messages
    match reason {
        DanglingToolCallReason::UserCancelled => {
            format!("Tool execution was cancelled by the user (tool `{name}` was not executed).")
        }
        DanglingToolCallReason::HarnessHalted { class } => format!(
            "Tool execution was halted by the harness ({class}); the tool `{name}` was not executed.",
        ),
    }
}

/// Remove duplicate `ToolResult` entries for the same `tool_call_id`.
/// The Messages API rejects a second result for one call with a 400: in the
/// same user message ("each tool_use must have a single result") and in a
/// later user message ("unexpected `tool_use_id` found in `tool_result`
/// blocks"). Probed first-party as q2a/q2b in harness-lab
/// `swarm/kp-port-b/HANDOFF-ant-harness-r2.md`.
///
/// Two passes, both run at load, in the integrity pass before every request
/// build and in `repair_history`:
/// - Inside the contiguous result run right after the declaring assistant, the
///   **last** occurrence of an id is kept (unchanged legacy behaviour).
/// - A result **outside** its declaring assistant's run is dropped when its id
///   already has an earlier result (keep-first). That is a late result landing
///   after a cancel or halt was already answered: the R1 same-role merge folds
///   user text and later results into the same user message, so such a copy is
///   a q2a duplicate; after another assistant it is a q2b orphan. The first
///   answer is the one the model saw.
///
/// Scope is per declaration: an assistant that declares the same id again is a
/// new call, and its own result is kept. Dropping it would leave that
/// `tool_use` without a result, which is a 400 of its own.
pub fn dedup_duplicate_tool_results(conversation: &mut Vec<ConversationItem>) -> usize {
    dedup_in_run_keep_last(conversation) + dedup_out_of_run_keep_first(conversation)
}

/// Whether `tool_call_id` already has a result for its latest declaring
/// assistant call (or anywhere, when no assistant declares it).
/// The push site uses this to keep the first result for a call.
///
/// Scope is per declaration (apex add34): a later assistant that declares the
/// same id again is a new call, and its result is accepted. Providers are not
/// expected to reuse ids, but none of them documents conversation-wide
/// uniqueness. The cost of this scope: if a late result for the *old* call
/// arrives after the id was re-declared and before the new call is answered,
/// it is attributed to the new call (pinned by the c24 actor test).
pub fn tool_call_has_result(conversation: &[ConversationItem], tool_call_id: &str) -> bool {
    for item in conversation.iter().rev() {
        match item {
            ConversationItem::ToolResult(tr) if tr.tool_call_id == tool_call_id => return true,
            ConversationItem::Assistant(a)
                if a.tool_calls.iter().any(|tc| tc.id.as_ref() == tool_call_id) =>
            {
                return false;
            }
            _ => {}
        }
    }
    false
}

/// Keep-first for results outside their declaring assistant's run.
/// An assistant that declares an id again starts a new call, so only results
/// after the latest declaration count as "already answered". Same per-declaration
/// scope and the same residual as [`tool_call_has_result`]: a late result for
/// the old call that lands after the re-declaration is kept as the new call's
/// answer. Providers are not expected to reuse ids.
fn dedup_out_of_run_keep_first(conversation: &mut Vec<ConversationItem>) -> usize {
    use std::collections::HashSet;
    let mut answered: HashSet<String> = HashSet::new();
    // Ids declared by the assistant whose contiguous result run we are in.
    let mut run_ids: Option<HashSet<&str>> = None;
    let mut doomed = vec![false; conversation.len()];
    for (idx, item) in conversation.iter().enumerate() {
        match item {
            ConversationItem::Assistant(a) => {
                for tc in &a.tool_calls {
                    answered.remove(tc.id.as_ref());
                }
                run_ids = (!a.tool_calls.is_empty())
                    .then(|| a.tool_calls.iter().map(|tc| tc.id.as_ref()).collect());
            }
            ConversationItem::ToolResult(tr) => {
                let in_own_run = run_ids
                    .as_ref()
                    .is_some_and(|ids| ids.contains(tr.tool_call_id.as_str()));
                if !in_own_run && answered.contains(&tr.tool_call_id) {
                    if let Some(slot) = doomed.get_mut(idx) {
                        *slot = true;
                    }
                } else {
                    answered.insert(tr.tool_call_id.clone());
                }
            }
            ConversationItem::System(_)
            | ConversationItem::User(_)
            | ConversationItem::BackendToolCall(_)
            | ConversationItem::Reasoning(_)
            | ConversationItem::Discovery { .. } => run_ids = None,
        }
    }
    let removed = doomed.iter().filter(|d| **d).count();
    if removed > 0 {
        let mut flags = doomed.into_iter();
        conversation.retain(|_| !flags.next().unwrap_or(false));
    }
    removed
}

/// Keep-last inside the contiguous `ToolResult` run after each assistant.
fn dedup_in_run_keep_last(conversation: &mut Vec<ConversationItem>) -> usize {
    let mut total_removed = 0;
    let mut i = 0;

    while i < conversation.len() {
        // Look for assistant messages with tool calls.
        if let Some(ConversationItem::Assistant(a)) = conversation.get(i)
            && !a.tool_calls.is_empty()
        {
            // Scan the run of ToolResult items immediately after.
            let start = i + 1;
            let mut end = start;
            while end < conversation.len() {
                if conversation
                    .get(end)
                    .is_some_and(|item| matches!(item, ConversationItem::ToolResult(_)))
                {
                    end += 1;
                } else {
                    break;
                }
            }

            // Within [start..end), find duplicates by tool_call_id.
            // Keep the *last* occurrence of each id (the real result).
            if end > start {
                let mut seen = std::collections::HashMap::<String, usize>::new();
                let mut to_remove = Vec::<usize>::new();

                for (idx, item) in conversation.iter().enumerate().take(end).skip(start) {
                    if let ConversationItem::ToolResult(tr) = item
                        && let Some(prev) = seen.insert(tr.tool_call_id.clone(), idx)
                    {
                        // We've seen this id before, so mark the *previous* for removal
                        to_remove.push(prev);
                    }
                }

                if !to_remove.is_empty() {
                    // Remove in reverse order so indices stay valid.
                    to_remove.sort_unstable();
                    to_remove.reverse();
                    for idx in &to_remove {
                        conversation.remove(*idx);
                    }
                    total_removed += to_remove.len();
                    // Don't advance i: the window shifted, so re-scan from the same spot
                    continue;
                }
            }

            i = end;
            continue;
        }
        i += 1;
    }

    total_removed
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod compaction_item_bridge_tests {
    use super::*;
    use xai_grok_compaction::{CompactionItem, CompactionItemFactory, CompactionRole};

    #[test]
    fn role_maps_every_variant() {
        assert_eq!(
            CompactionItem::role(&ConversationItem::system("s")),
            CompactionRole::System
        );
        assert_eq!(
            CompactionItem::role(&ConversationItem::user("u")),
            CompactionRole::User
        );
        assert_eq!(
            CompactionItem::role(&ConversationItem::assistant("a")),
            CompactionRole::Assistant
        );
        assert_eq!(
            CompactionItem::role(&ConversationItem::tool_result("tc1", "r")),
            CompactionRole::Tool
        );
        // BackendToolCall / Reasoning are part of the assistant turn; they must map to Assistant, never Tool
        assert_eq!(
            CompactionItem::role(&ConversationItem::Reasoning(synthesized_reasoning_item(
                "t"
            ).into())),
            CompactionRole::Assistant
        );
    }

    #[test]
    fn text_is_none_when_empty_some_otherwise() {
        assert_eq!(
            CompactionItem::text(&ConversationItem::user("hello")),
            Some("hello".to_string())
        );
        // An assistant tool-only turn has empty text content, so it maps to `None`
        let tool_only = ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "tc1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }]);
        assert_eq!(CompactionItem::text(&tool_only), None);
    }

    #[test]
    fn has_tool_requests_only_for_assistant_with_tool_calls() {
        let with_tools = ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "tc1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }]);
        assert!(CompactionItem::has_tool_requests(&with_tools));
        assert!(!CompactionItem::has_tool_requests(
            &ConversationItem::assistant("no tools")
        ));
        assert!(!CompactionItem::has_tool_requests(&ConversationItem::user(
            "u"
        )));
        assert!(!CompactionItem::has_tool_requests(
            &ConversationItem::tool_result("tc1", "r")
        ));
    }

    #[test]
    fn is_tool_result_default_tracks_role() {
        assert!(CompactionItem::is_tool_result(
            &ConversationItem::tool_result("tc1", "r")
        ));
        assert!(!CompactionItem::is_tool_result(&ConversationItem::user(
            "u"
        )));
    }

    #[test]
    fn metadata_accessors_are_conservative() {
        // grok-build has no structural compaction-summary marker and no id-and-name attachment refs, so both return empty/false
        assert!(!CompactionItem::is_compaction_summary(
            &ConversationItem::user("u")
        ));
        assert!(!CompactionItem::is_compaction_summary(
            &ConversationItem::user_meta("summary")
        ));
        assert!(CompactionItem::attachment_refs(&ConversationItem::user("u")).is_empty());
    }

    /// Each factory constructor must keep the `SyntheticReason` tag that the replay / spawn-time idempotence guards rely on.
    /// A compacted history rebuilt through the shared assembler is then indistinguishable from the in-shell one.
    #[test]
    fn factory_constructors_preserve_synthetic_reason_tags() {
        let plain = <ConversationItem as CompactionItemFactory>::new_user("q".into());
        assert_matches_user_reason(&plain, SyntheticReason::Human);

        let meta = <ConversationItem as CompactionItemFactory>::new_user_meta("m".into());
        assert_matches_user_reason(&meta, SyntheticReason::CompactionMeta);

        let proj =
            <ConversationItem as CompactionItemFactory>::new_project_instructions("p".into());
        assert_matches_user_reason(&proj, SyntheticReason::ProjectInstructions);

        let reminder = <ConversationItem as CompactionItemFactory>::new_system_reminder("r".into());
        assert_matches_user_reason(&reminder, SyntheticReason::SystemReminder);
    }

    fn assert_matches_user_reason(item: &ConversationItem, expected: SyntheticReason) {
        let ConversationItem::User(parts) = item else {
            panic!("factory must produce a User item, got {item:?}");
        };
        assert_eq!(expected, parts.synthetic_reason);
    }
}

#[cfg(test)]
#[path = "conversation/test_support.rs"]
mod test_support;

#[cfg(test)]
#[path = "conversation/chat_completions_tests.rs"]
mod chat_completions_tests;

#[cfg(test)]
#[path = "conversation/responses_tests.rs"]
mod responses_tests;

#[cfg(test)]
#[path = "conversation/hosted_search_u2.rs"]
mod hosted_search_u2;

#[cfg(test)]
#[path = "conversation/f2_ineligible_goldens.rs"]
mod f2_ineligible_goldens;

#[cfg(test)]
#[path = "conversation/f2_mcp_deferred.rs"]
mod f2_mcp_deferred;

#[cfg(test)]
#[path = "conversation/hosted_search_u3.rs"]
mod hosted_search_u3;

#[cfg(test)]
#[path = "conversation/hosted_search_u4.rs"]
mod hosted_search_u4;

#[cfg(test)]
#[path = "conversation/search_mode_resume.rs"]
mod search_mode_resume;

#[cfg(test)]
#[path = "conversation/messages_tests.rs"]
mod messages_tests;

#[cfg(test)]
#[path = "conversation/gemini_tests.rs"]
mod gemini_tests;

#[cfg(test)]
#[path = "conversation/projection_tests.rs"]
mod projection_tests;

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::tool_overrides::*;
    use assert_matches::assert_matches;

    // CROSSWIRE-1: the reactive model-bound state strip (ported from HY
    // `ConversationRequest::strip_model_bound_state`). HY also clears the
    // per-assistant `provider_native_state` and drops a `Compaction` item; WT's
    // `AssistantItem` carries no opaque per-model state and `ConversationItem`
    // has no `Compaction` arm, so the port is a pure item retain: it drops
    // `Reasoning` + `BackendToolCall` and keeps the portable user/assistant/
    // system/local-tool history. The returned count is the fail-closed signal
    // the retry actor uses to decide whether a recovery retry is possible.
    fn model_bound_history() -> Vec<ConversationItem> {
        let web_search: rs::WebSearchToolCall = serde_json::from_value(serde_json::json!({
            "action": {"type": "search", "query": "opaque state"},
            "id": "ws_model_bound",
            "status": "completed"
        }))
        .expect("valid web search fixture");
        vec![
            ConversationItem::user("question for source model"),
            ConversationItem::Reasoning(rs::ReasoningItem {
                id: Some("rs_model_bound".to_string()),
                summary: vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                    text: "private continuation".to_string(),
                })],
                content: None,
                encrypted_content: Some("provider-signature".to_string()),
                status: None,
            }
            .into()),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::WebSearch(web_search),
            }),
            ConversationItem::assistant("portable answer"),
            ConversationItem::user("question for target model"),
        ]
    }

    #[test]
    fn strip_model_bound_state_keeps_portable_transcript() {
        let mut req = ConversationRequest {
            items: model_bound_history(),
            ..Default::default()
        };
        assert_eq!(
            req.strip_model_bound_state(),
            2,
            "the Reasoning + BackendToolCall items are dropped, portable items kept"
        );
        assert!(
            req.items.iter().all(|item| {
                !matches!(
                    item,
                    ConversationItem::Reasoning(_) | ConversationItem::BackendToolCall(_)
                )
            }),
            "no model-bound items remain after the strip"
        );
        assert!(
            req.items.iter().any(|item| matches!(
                item,
                ConversationItem::Assistant(a) if a.content.as_ref() == "portable answer"
            )),
            "the portable assistant text survives"
        );
        assert_eq!(req.items.len(), 3, "user + assistant + user");
    }

    #[test]
    fn strip_model_bound_state_is_idempotent_fail_closed() {
        // The cannot-loop property: a second strip on the already-stripped
        // request finds nothing, so the actor's fail-closed gate terminates
        // the recovery retry instead of looping.
        let mut req = ConversationRequest {
            items: model_bound_history(),
            ..Default::default()
        };
        assert_eq!(req.strip_model_bound_state(), 2);
        assert_eq!(
            req.strip_model_bound_state(),
            0,
            "a second strip must find nothing (cannot loop)"
        );
    }

    #[test]
    fn strip_model_bound_state_on_portable_only_request_is_zero() {
        // Fail-closed: a request with no model-bound items strips 0, so the
        // actor terminates rather than re-sending the same payload.
        let mut req = ConversationRequest {
            items: vec![
                ConversationItem::user("q"),
                ConversationItem::assistant("a"),
            ],
            ..Default::default()
        };
        assert_eq!(req.strip_model_bound_state(), 0);
        assert_eq!(req.items.len(), 2, "portable items are untouched");
    }

    #[test]
    fn drop_model_bound_items_is_the_shared_strip_definition() {
        // XSWITCH-1 (apex-ayl.58): the persisted chat-state strip calls this
        // free fn directly; it must drop exactly what the request-level strip
        // drops, be idempotent, and keep the portable transcript.
        let mut items = model_bound_history();
        assert_eq!(drop_model_bound_items(&mut items), 2);
        assert_eq!(items.len(), 3, "user + assistant + user survive");
        assert!(
            items.iter().all(|item| {
                !matches!(
                    item,
                    ConversationItem::Reasoning(_) | ConversationItem::BackendToolCall(_)
                )
            }),
            "no model-bound items remain"
        );
        assert_eq!(
            drop_model_bound_items(&mut items),
            0,
            "idempotent: already-stripped history strips 0 (fail-closed, cannot loop)"
        );
    }

    // XW-ORPHAN-1 (apex-ayl.74): pair-aware strip + send-boundary orphan
    // cleanup. The strip today is a single-pass retain that drops
    // `Reasoning` + `BackendToolCall` and NEVER a `ToolResult` — so dropping
    // a `BackendToolCall` orphans its paired `ToolResult` (the H-1 hazard
    // made concrete: the orphaned `function_call_output` rides the wire on
    // the strip-retry, the class-(b) 400 shape). The fix lands as (1) a
    // pair-atomic `drop_model_bound_items` (pass 1 collects the dropped
    // backend-call ids, pass 2 also drops the paired results) and (2)
    // `drop_orphaned_tool_results` (free fn + `ConversationRequest` method)
    // run at the three owned /responses send entries BEFORE any splice-index
    // computation (tdd-74 §2.3 invariant). Cases 8 and 11-half-1 fail on the
    // pair-atomicity today; cases 10 and 11-half-2 are compile-error RED
    // (the guard fns do not exist yet — E0425/E0599); case 9 is the
    // GREEN over-stripping guard.

    #[test]
    fn xw_orphan_strip_cannot_orphan_tool_result() {
        // The H-1 hazard made concrete: a `BackendToolCall` and the
        // `ToolResult` paired to it must drop TOGETHER. Today's single pass
        // leaves the ToolResult behind (orphan survives: len 3, not 2).
        let web_search: rs::WebSearchToolCall = serde_json::from_value(serde_json::json!({
            "action": {"type": "search", "query": "opaque state"},
            "id": "fc_x",
            "status": "completed"
        }))
        .expect("valid web search fixture");
        let mut items = vec![
            ConversationItem::user("question for source model"),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::WebSearch(web_search),
            }),
            ConversationItem::tool_result("fc_x", "tool output for the dropped call"),
            ConversationItem::assistant("portable answer"),
        ];
        let dropped = drop_model_bound_items(&mut items);
        assert_eq!(
            dropped, 2,
            "pair-atomic strip: the BackendToolCall(id=fc_x) AND its ToolResult(tool_call_id=fc_x) drop together"
        );
        assert_eq!(
            items.len(),
            2,
            "orphan check: the ToolResult(tool_call_id=fc_x) must not survive a strip that dropped its call (H-1 hazard)"
        );
        assert!(
            items.iter().all(|item| {
                !matches!(
                    item,
                    ConversationItem::Reasoning(_) | ConversationItem::BackendToolCall(_)
                )
            }) && items
                .iter()
                .all(|item| !matches!(item, ConversationItem::ToolResult(t) if t.tool_call_id == "fc_x")),
            "portable user + assistant intact and no orphaned ToolResult(tool_call_id=fc_x) remains"
        );
    }

    #[test]
    fn xw_orphan_strip_keeps_result_with_surviving_call() {
        // Over-stripping guard (stays GREEN): a `ToolResult` paired to a
        // SURVIVING assistant tool call is not orphaned — Assistants are
        // never stripped, so the pair-atomic change must not start dropping
        // results whose call is still in the transcript.
        let mut items = vec![
            ConversationItem::user("question"),
            ConversationItem::Assistant(AssistantItem {
                content: std::sync::Arc::<str>::from("answer with a tool call"),
                tool_calls: vec![ToolCall {
                    namespace: None,
                    id: std::sync::Arc::<str>::from("fc_y"),
                    name: "run_terminal_command".to_string(),
                    arguments: std::sync::Arc::<str>::from(r#"{"command":"ls"}"#),
                }],
                model_id: None,
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::tool_result("fc_y", "file listing"),
        ];
        let dropped = drop_model_bound_items(&mut items);
        assert_eq!(
            dropped, 0,
            "no model-bound items in this history — the strip must be a no-op (count 0)"
        );
        assert_eq!(items.len(), 3, "all three items survive the no-op strip");
        assert!(
            items
                .iter()
                .any(|item| matches!(item, ConversationItem::ToolResult(t) if t.tool_call_id == "fc_y")),
            "the ToolResult(tool_call_id=fc_y) paired to the surviving assistant call must be kept"
        );
    }

    #[test]
    fn xw_orphan_request_build_drops_dangling_tool_result() {
        // Send-boundary orphan cleanup + wire-level assert: a
        // `function_call_output` whose `call_id` matches no live call
        // (assistant `tool_calls[].id` or `BackendToolCallItem::id()`) must
        // be dropped at the owned send entry BEFORE request build, so the
        // dangling `call_id` never rides the responses wire (the class-(b)
        // `Invalid 'input[N].call_id'` shape). RED today: the method does
        // not exist (E0599) and the would-be no-op lets `ghost` ride.
        let mut request = ConversationRequest {
            items: vec![
                ConversationItem::user("question"),
                ConversationItem::assistant("answer"),
                ConversationItem::tool_result("ghost", "dangling result, no live call"),
            ],
            ..Default::default()
        };
        let dropped = request.drop_orphaned_tool_results();
        assert_eq!(
            dropped, 1,
            "the dangling ToolResult(tool_call_id=ghost) must be dropped at the send boundary"
        );
        let typed: rs::CreateResponse = (&request).into();
        let wire = serde_json::to_string(&typed).expect("responses request serializes");
        assert!(
            !wire.contains("\"call_id\":\"ghost\""),
            "no function_call_output with call_id=ghost may ride the responses wire"
        );
    }

    #[test]
    fn xw_orphan_idempotence_and_fail_closed() {
        // Idempotence + fail-closed: strip the case-8 fixture twice — the
        // second pass drops 0; the guard on a CLEAN (all-results-paired)
        // request is a 0-drop no-op with byte-identical serialized input.
        // RED today: the free guard fn does not exist (E0425) and the
        // pair-atomic first pass drops 1, not 2.
        let web_search: rs::WebSearchToolCall = serde_json::from_value(serde_json::json!({
            "action": {"type": "search", "query": "opaque state"},
            "id": "fc_x",
            "status": "completed"
        }))
        .expect("valid web search fixture");
        let mut items = vec![
            ConversationItem::user("question for source model"),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::WebSearch(web_search),
            }),
            ConversationItem::tool_result("fc_x", "tool output for the dropped call"),
            ConversationItem::assistant("portable answer"),
        ];
        assert_eq!(
            drop_model_bound_items(&mut items),
            2,
            "pair-atomic first pass drops the call AND its result"
        );
        assert_eq!(
            drop_model_bound_items(&mut items),
            0,
            "idempotent: the second pass drops 0 (fail-closed, cannot loop)"
        );
        let clean_items = || {
            vec![
                ConversationItem::user("question"),
                ConversationItem::Assistant(AssistantItem {
                    content: std::sync::Arc::<str>::from("answer with a tool call"),
                    tool_calls: vec![ToolCall {
                        namespace: None,
                        id: std::sync::Arc::<str>::from("fc_y"),
                        name: "run_terminal_command".to_string(),
                        arguments: std::sync::Arc::<str>::from(r#"{"command":"ls"}"#),
                    }],
                    model_id: None,
                    model_fingerprint: None,
                    reasoning_effort: None,
                }),
                ConversationItem::tool_result("fc_y", "file listing"),
            ]
        };
        let wire_of = |items: &Vec<ConversationItem>| {
            let request = ConversationRequest {
                items: items.clone(),
                ..Default::default()
            };
            let typed: rs::CreateResponse = (&request).into();
            serde_json::to_string(&typed).expect("responses request serializes")
        };
        let before_wire = wire_of(&clean_items());
        let mut clean = clean_items();
        let dropped = drop_orphaned_tool_results(&mut clean);
        assert_eq!(
            dropped, 0,
            "clean (all-results-paired) request: the guard drops 0 (fail-closed no-op)"
        );
        assert_eq!(
            before_wire,
            wire_of(&clean),
            "the clean request must be byte-identical through the guard"
        );
    }

    /// Keeps `forwards_prompt_cache_key()` honest against each mapping: a key that never reaches the wire looks like a 0% cache hit, not a bug.
    #[test]
    fn prompt_cache_key_reaches_the_wire_only_where_the_backend_claims() {
        let request = || ConversationRequest {
            items: vec![ConversationItem::user("hi")],
            model: Some("test-model".to_string()),
            prompt_cache_key: Some("cache-key-1".to_string()),
            ..Default::default()
        };

        for backend in [
            crate::ApiBackend::ChatCompletions,
            crate::ApiBackend::Responses,
            crate::ApiBackend::Messages,
            crate::ApiBackend::GenerateContent,
            crate::ApiBackend::Interactions,
        ] {
            let on_wire = match backend {
                crate::ApiBackend::Responses => {
                    rs::CreateResponse::from(&request())
                        .prompt_cache_key
                        .as_deref()
                        == Some("cache-key-1")
                }
                crate::ApiBackend::ChatCompletions => {
                    let mapped = ChatCompletionRequest::from(request());
                    serde_json::to_value(&mapped)
                        .expect("chat request serializes")
                        .get("prompt_cache_key")
                        .is_some()
                }
                crate::ApiBackend::Messages => {
                    let mapped = super::messages::build_messages_request(&request());
                    serde_json::to_value(&mapped)
                        .expect("messages request serializes")
                        .get("prompt_cache_key")
                        .is_some()
                }
                crate::ApiBackend::GenerateContent => {
                    let mapped = build_generate_content_request(&request());
                    serde_json::to_value(&mapped)
                        .expect("generateContent request serializes")
                        .get("prompt_cache_key")
                        .is_some()
                }
                crate::ApiBackend::Interactions => {
                    let mapped = build_interactions_request(&request());
                    serde_json::to_value(&mapped)
                        .expect("interactions request serializes")
                        .get("prompt_cache_key")
                        .is_some()
                }
            };
            assert_eq!(
                on_wire,
                backend.forwards_prompt_cache_key(),
                "{backend:?}: forwards_prompt_cache_key() disagrees with the mapping"
            );
        }
    }

    #[test]
    fn prior_turn_interrupt_serde_round_trip_and_unknown_fallback() {
        for (variant, wire) in [
            (PriorTurnInterrupt::MidTurnAbort, "\"mid_turn_abort\""),
            (
                PriorTurnInterrupt::PermissionRejected,
                "\"permission_rejected\"",
            ),
            (
                PriorTurnInterrupt::PermissionCancelled,
                "\"permission_cancelled\"",
            ),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), wire);
            let back: PriorTurnInterrupt = serde_json::from_str(wire).unwrap();
            assert_eq!(back, variant);
        }
        // Forward-compat: an unknown wire string decodes to `Unknown`.
        let unknown: PriorTurnInterrupt = serde_json::from_str("\"some_future_cause\"").unwrap();
        assert_eq!(unknown, PriorTurnInterrupt::Unknown);
    }

    #[test]
    fn user_item_prior_turn_interrupt_omitted_when_none_present_when_set() {
        // A real prompt with no marker omits the field entirely (byte-stable with sessions written before this field existed)
        let plain = ConversationItem::user("hello");
        let json = serde_json::to_string(&plain).unwrap();
        assert!(
            !json.contains("prior_turn_interrupt"),
            "None marker must be omitted, got {json}"
        );

        // The setter stamps it; it serializes and round-trips.
        let mut marked = ConversationItem::user("hello");
        marked.set_prior_turn_interrupt(PriorTurnInterrupt::MidTurnAbort);
        let json = serde_json::to_string(&marked).unwrap();
        assert!(
            json.contains("\"prior_turn_interrupt\":\"mid_turn_abort\""),
            "got {json}"
        );
        let back: ConversationItem = serde_json::from_str(&json).unwrap();
        assert_matches!(
            back,
            ConversationItem::User(UserItem {
                prior_turn_interrupt: Some(PriorTurnInterrupt::MidTurnAbort),
                ..
            })
        );
    }

    #[test]
    fn set_prior_turn_interrupt_is_noop_on_non_user_items() {
        let mut sys = ConversationItem::system("sp");
        sys.set_prior_turn_interrupt(PriorTurnInterrupt::MidTurnAbort);
        assert_matches!(sys, ConversationItem::System(_));
    }

    #[test]
    fn tool_overrides_update_apply_merges_tristate() {
        let x = XSearchOptions {
            date_bound: Some(SearchDateBound::new(None, Some("2024-03-15".into())).unwrap()),
        };
        let w = WebSearchOptions {
            allowed_domains: Some(vec!["x.com".into()]),
            excluded_domains: None,
        };

        // set: an object sets that tool's options.
        let base = ToolOverridesUpdate {
            x_search: Some(Some(x.clone())),
            web_search: None,
        }
        .apply(None);
        assert_eq!(
            base.as_ref().and_then(|o| o.x_search.clone()),
            Some(x.clone())
        );

        // leave: an absent field keeps the base's entry; a set field updates only itself.
        let merged = ToolOverridesUpdate {
            x_search: None,
            web_search: Some(Some(w.clone())),
        }
        .apply(base.clone());
        assert_eq!(merged.as_ref().and_then(|o| o.x_search.clone()), Some(x));
        assert_eq!(merged.and_then(|o| o.web_search), Some(w));

        // clear: `null` clears just that tool; clearing the last remaining tool empties the override to `None`
        let cleared = ToolOverridesUpdate {
            x_search: Some(None),
            web_search: None,
        }
        .apply(base);
        assert!(cleared.is_none());
    }

    #[test]
    fn empty_per_turn_override_never_clears_a_seeded_cutoff() {
        use serde_json::json;
        // A stray empty `{}` carries no instruction, so a definition-seeded cutoff must survive it
        // Only an explicit bound changes the window; `null` reverts to the seed
        let update = ToolOverridesUpdate::parse(&json!({"xSearch": {}}))
            .unwrap()
            .apply(None);
        let mut tools = vec![HostedTool::XSearch {
            options: Some(XSearchOptions {
                date_bound: Some(SearchDateBound::new(None, Some("2024-01-01".into())).unwrap()),
            }),
        }];
        let applied = apply_tool_overrides(&mut tools, update.as_ref());
        assert_eq!(
            applied
                .x_search
                .and_then(|x| x.date_bound)
                .and_then(|b| b.to_date().map(str::to_owned)),
            Some("2024-01-01".to_string()),
            "an empty override must not widen a seeded cutoff"
        );

        let mut tools = vec![HostedTool::XSearch {
            options: Some(XSearchOptions {
                date_bound: Some(SearchDateBound::new(None, Some("2024-01-01".into())).unwrap()),
            }),
        }];
        let direct = ToolOverrides::parse(&json!({"xSearch": {}})).unwrap();
        let applied = apply_tool_overrides(&mut tools, Some(&direct));
        assert_eq!(
            applied
                .x_search
                .and_then(|x| x.date_bound)
                .and_then(|b| b.to_date().map(str::to_owned)),
            Some("2024-01-01".to_string()),
            "an empty override leaves the seeded bound, which stays attested"
        );
    }

    #[test]
    fn search_date_bound_validation() {
        // Non-canonical dates: unpadded is NotZeroPadded
        // A five-digit year and year 0 (below the minimum year 1) are InvalidDate; a valid padded window is accepted
        assert!(matches!(
            SearchDateBound::new(Some("2024-3-5".into()), None),
            Err(SearchDateBoundError::NotZeroPadded { .. })
        ));
        assert!(matches!(
            SearchDateBound::new(Some("10000-01-01".into()), None),
            Err(SearchDateBoundError::InvalidDate { .. })
        ));
        assert!(matches!(
            SearchDateBound::new(Some("0000-01-01".into()), None),
            Err(SearchDateBoundError::InvalidDate { .. })
        ));
        assert!(SearchDateBound::new(Some("0001-01-01".into()), Some("0099-12-31".into())).is_ok());

        // Inverted window is rejected with the typed error; equal and ordered windows are accepted.
        assert!(matches!(
            SearchDateBound::new(Some("2024-03-15".into()), Some("2024-01-01".into())),
            Err(SearchDateBoundError::InvertedWindow { .. })
        ));
        assert!(SearchDateBound::new(Some("2024-01-01".into()), Some("2024-01-01".into())).is_ok());
        assert!(SearchDateBound::new(Some("2024-01-01".into()), Some("2024-01-02".into())).is_ok());

        // The rejection also holds through parse and the composed aggregate wire type
        // A client cannot smuggle an inverted window past the outer types
        let inverted = serde_json::json!({"fromDate": "2024-03-15", "toDate": "2024-01-01"});
        let err = SearchDateBound::parse(&inverted)
            .expect_err("inverted window must fail parse")
            .to_string();
        assert!(err.contains("on or before"), "unhelpful error: {err}");
        assert!(
            ToolOverridesUpdate::parse(&serde_json::json!({"xSearch": {"dateBound": &inverted}}))
                .is_err(),
            "inverted window must fail through the aggregate wire type"
        );
    }

    #[test]
    fn json_schema_converts_to_all_three_api_wire_formats() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "summary": { "type": "string" } },
            "required": ["summary"]
        });

        let req = ConversationRequest::from_items(vec![ConversationItem::user("Summarize")])
            .with_json_schema(schema.clone());

        // Chat Completions: json_schema becomes response_format
        let chat_req: ChatCompletionRequest = req.clone().into();
        let fmt = serde_json::to_value(chat_req.response_format.unwrap()).unwrap();
        assert_eq!(fmt.get("type"), Some(&serde_json::json!("json_schema")));
        assert_eq!(
            fmt.get("json_schema").and_then(|v| v.get("name")),
            Some(&serde_json::json!(STRUCTURED_OUTPUT_SCHEMA_NAME))
        );
        assert_eq!(
            fmt.get("json_schema").and_then(|v| v.get("strict")),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            fmt.get("json_schema").and_then(|v| v.get("schema")),
            Some(&schema)
        );

        // Responses API: json_schema becomes text.format
        let resp: rs::CreateResponse = (&req).into();
        let rs::TextResponseFormatConfiguration::JsonSchema(f) = resp.text.unwrap().format else {
            panic!("Expected json_schema format");
        };
        assert_eq!(f.name, STRUCTURED_OUTPUT_SCHEMA_NAME);
        assert_eq!(f.strict, Some(true));
        assert_eq!(f.schema, schema.clone());

        // Messages API: json_schema becomes output_config.format
        let msgs_req = build_messages_request(&req);
        let output_config = msgs_req
            .output_config()
            .expect("output_config should be set")
            .clone();
        let fmt = output_config.format.clone().into_value().expect("format should be set");
        let crate::messages::OutputFormat::JsonSchema { schema: s } = fmt;
        assert_eq!(s, schema);
        assert!(msgs_req.thinking().is_none());
        assert!(output_config.effort.is_absent());
    }

    #[test]
    fn test_messages_request_cache_breakpoint_placement() {
        let json = agent_request(2);
        let Some(messages) = json.get("messages").and_then(|v| v.as_array()) else {
            panic!("expected messages array: {json:#}");
        };

        assert_eq!(
            json.pointer("/system/0/cache_control/type")
                .and_then(|v| v.as_str()),
            Some("ephemeral"),
            "{json:#}",
        );
        let Some(last_msg) = messages.last() else {
            panic!("expected last message: {json:#}");
        };
        assert_eq!(
            marker_on_last_block(last_msg),
            Some("ephemeral"),
            "tip: {json:#}"
        );
        assert_eq!(
            last_msg
                .get("content")
                .and_then(|c| c.as_array())
                .and_then(|b| b.last())
                .and_then(|b| b.get("type"))
                .and_then(|t| t.as_str()),
            Some("tool_result"),
        );

        let Some(previous_user) = messages
            .len()
            .checked_sub(1)
            .and_then(|n| messages.get(..n))
            .and_then(|prefix| {
                prefix
                    .iter()
                    .rposition(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
            })
        else {
            panic!("previous user: {json:#}");
        };
        let Some(prev) = messages.get(previous_user) else {
            panic!("previous user index: {json:#}");
        };
        assert_eq!(
            marker_on_last_block(prev),
            Some("ephemeral"),
            "previous turn's tip: {json:#}",
        );
        assert_eq!(count_cache_control(&json), 3, "{json:#}");
    }

    /// truncate_bytes must not panic on a multi-byte char boundary.
    #[test]
    fn test_truncate_bytes_non_ascii() {
        // "路径" is 6 bytes (2 CJK chars × 3 bytes each).
        // Truncating at 4 would land inside the second char, so it must walk back to 3
        let s = "路径";
        assert_eq!(s.len(), 6);
        assert_eq!(truncate_bytes(s, 4), "路"); // only 3 bytes fit
        assert_eq!(truncate_bytes(s, 3), "路"); // exact boundary
        assert_eq!(truncate_bytes(s, 6), s); // full string
        assert_eq!(truncate_bytes(s, 100), s); // larger than string
        assert_eq!(truncate_bytes(s, 0), ""); // zero

        // Emoji (4-byte): truncating at 5 must back up to 4.
        let e = "🎉!";
        assert_eq!(e.len(), 5); // 4-byte emoji plus the 1-byte '!'
        assert_eq!(truncate_bytes(e, 5), "🎉!");
        assert_eq!(truncate_bytes(e, 4), "🎉");
        assert_eq!(truncate_bytes(e, 3), ""); // 3 lands inside the emoji, so it walks back to 0
    }

    // ============================================================================
    // conversation_truncate_for_prompt Tests
    // ============================================================================

    #[test]
    fn test_truncate_for_prompt_basic() {
        let conversation = vec![
            ConversationItem::system("System"),
            ConversationItem::user("User 1"), // prompt 0
            ConversationItem::assistant("Asst 1"),
            ConversationItem::user("User 2"), // prompt 1
            ConversationItem::assistant("Asst 2"),
            ConversationItem::user("User 3"), // prompt 2
        ];

        // Keep up to and including prompt 0 (first user message)
        assert_eq!(conversation_truncate_for_prompt(&conversation, 0), 3);

        // Keep up to and including prompt 1
        assert_eq!(conversation_truncate_for_prompt(&conversation, 1), 5);

        // Keep up to and including prompt 2 (all messages)
        assert_eq!(conversation_truncate_for_prompt(&conversation, 2), 6);
    }

    /// Cut review F-4: this function is the single seam every history cut in the
    /// product walks through — the chat-state actor's rewind, `rewind.rs`, `cancel.rs`,
    /// `helpers/replay.rs` (three sites) and the persisted fork copy in
    /// `storage/jsonl/copy.rs` all do `conversation.truncate(count)` with this return
    /// value. A prompt boundary can land between a `tool_search_call` and the
    /// `tool_search_output` that answers it, so the COUNT is pair-atomic: those six
    /// callers cannot split a pair without each of them having to remember to.
    #[test]
    fn truncate_for_prompt_never_returns_a_count_inside_a_discovery_pair() {
        let discovery = |raw: serde_json::Value| {
            ConversationItem::Discovery {
                item: tool_search::ToolSearchItem::from_wire(raw)
                    .expect("fixture is a tool_search item"),
            }
        };
        let call = || {
            discovery(serde_json::json!({
                "type": "tool_search_call",
                "id": "tsc_cut_1",
                "call_id": "call_cut_1",
                "status": "completed",
                "execution": "client",
                "arguments": { "query": "crm", "limit": 1 }
            }))
        };
        let output = || {
            discovery(serde_json::json!({
                "type": "tool_search_output",
                "id": "tso_cut_1",
                "call_id": "call_cut_1",
                "status": "completed",
                "execution": "client",
                "tools": [{ "type": "function", "name": "crm_fixture_tool_00" }]
            }))
        };
        // prompt 0 = [user, call, assistant], prompt 1 = [user, output, assistant]:
        // the `User` row that opens prompt 1 sits between the two halves.
        let conversation = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("find the crm tools"),
            call(),
            ConversationItem::assistant("searching"),
            ConversationItem::user("and now?"),
            output(),
            ConversationItem::assistant("found them"),
        ];
        let keep = conversation_truncate_for_prompt(&conversation, 0);
        assert_eq!(
            keep, 2,
            "the cut moves below the call instead of keeping a lone tool_search_call"
        );
        let kept_discovery = conversation[..keep]
            .iter()
            .filter(|item| item.discovery().is_some())
            .count();
        assert_eq!(kept_discovery, 0, "no half survives the widened cut: {keep}");
        // Rewinding past the whole pair keeps both halves — snapping only moves DOWN.
        let keep_all = conversation_truncate_for_prompt(&conversation, 2);
        assert_eq!(keep_all, conversation.len());
    }

    #[test]
    fn test_truncate_for_prompt_with_tool_calls() {
        let conversation = vec![
            ConversationItem::system("System"),
            ConversationItem::user("User 1"), // prompt 0
            ConversationItem::assistant_tool_calls(vec![ToolCall {
                namespace: None,
                id: "call_1".into(),
                name: "bash".to_string(),
                arguments: "{}".into(),
            }]),
            ConversationItem::tool_result("call_1", "result"),
            ConversationItem::assistant("Done"),
            ConversationItem::user("User 2"), // prompt 1
        ];

        // Keep up to prompt 0
        assert_eq!(conversation_truncate_for_prompt(&conversation, 0), 5);

        // Keep up to prompt 1 (all)
        assert_eq!(conversation_truncate_for_prompt(&conversation, 1), 6);
    }

    #[test]
    fn test_truncate_for_prompt_empty() {
        let conversation: Vec<ConversationItem> = vec![];
        assert_eq!(conversation_truncate_for_prompt(&conversation, 0), 0);
    }

    #[test]
    fn test_truncate_for_prompt_no_user_messages() {
        let conversation = vec![
            ConversationItem::system("System"),
            ConversationItem::assistant("Asst"),
        ];

        // No user messages, so target_prompt_index 0 keeps everything
        assert_eq!(conversation_truncate_for_prompt(&conversation, 0), 2);
    }

    #[test]
    fn test_truncate_for_prompt_skips_interspersed_system_reminders() {
        let conversation = vec![
            ConversationItem::system("System"),
            ConversationItem::user("User 1"),
            ConversationItem::assistant("Asst 1"),
            ConversationItem::system_reminder("<system-reminder>skill update</system-reminder>"),
            ConversationItem::user("User 2"),
            ConversationItem::assistant("Asst 2"),
            ConversationItem::system_reminder("<system-reminder>plan reminder</system-reminder>"),
            ConversationItem::user("User 3"),
        ];

        assert_eq!(conversation_truncate_for_prompt(&conversation, 0), 4);
        assert_eq!(conversation_truncate_for_prompt(&conversation, 1), 7);
        assert_eq!(conversation_truncate_for_prompt(&conversation, 2), 8);
    }

    #[test]
    fn test_truncate_for_prompt_skips_auto_continue() {
        let conversation = vec![
            ConversationItem::system("System"),
            ConversationItem::user("User 1"),
            ConversationItem::assistant("Asst 1"),
            ConversationItem::auto_continue("Continue working on the task"),
            ConversationItem::assistant("Continuing..."),
            ConversationItem::user("User 2"),
            ConversationItem::assistant("Asst 2"),
        ];

        assert_eq!(conversation_truncate_for_prompt(&conversation, 0), 5);
        assert_eq!(conversation_truncate_for_prompt(&conversation, 1), 7);
    }

    #[test]
    fn test_truncate_for_prompt_skips_auto_recovery() {
        let conversation = vec![
            ConversationItem::system("System"),
            ConversationItem::user("User 1"),
            ConversationItem::assistant("Asst 1"),
            ConversationItem::auto_recovery("Try the tool again"),
            ConversationItem::assistant("Retrying..."),
            ConversationItem::user("User 2"),
        ];

        assert_eq!(conversation_truncate_for_prompt(&conversation, 0), 5);
        assert_eq!(conversation_truncate_for_prompt(&conversation, 1), 6);
    }

    #[test]
    fn test_truncate_for_prompt_skips_synthetic_user() {
        let conversation = vec![
            ConversationItem::system("System"),
            ConversationItem::user("User 1"),
            ConversationItem::assistant("Asst 1"),
            ConversationItem::system_reminder("Stop repeating"),
            ConversationItem::assistant("Retry guidance"),
            ConversationItem::user("User 2"),
            ConversationItem::assistant("Asst 2"),
        ];

        assert_eq!(conversation_truncate_for_prompt(&conversation, 0), 5);
        assert_eq!(conversation_truncate_for_prompt(&conversation, 1), 7);
    }

    /// Regression (rewind kept the rewound turn).
    /// Synthetic-origin turns (auto-wake task/subagent completion, notification drain, scheduler) consume a prompt_index slot.
    /// The counting fallback must therefore treat their marker-less user items as turn starts.
    #[test]
    fn test_truncate_for_prompt_counts_marker_less_synthetic_turn_starts() {
        let conversation = vec![
            ConversationItem::system("System"),
            ConversationItem::user("<user_info>preamble</user_info>"),
            ConversationItem::user("P0"),
            ConversationItem::assistant("A0"),
            ConversationItem::task_completed("Background task abc completed"), // turn 1
            ConversationItem::assistant("A1"),
            ConversationItem::user("P2"),
            ConversationItem::assistant("A2"),
        ];

        // Rewind to turn 2 cuts at P2.
        assert_eq!(conversation_truncate_for_prompt(&conversation, 2), 6);
        // Rewind to the auto-wake turn itself cuts at the wake item.
        assert_eq!(conversation_truncate_for_prompt(&conversation, 1), 4);
        // Rewind to turn 0 keeps only the preamble prefix.
        assert_eq!(conversation_truncate_for_prompt(&conversation, 0), 2);
    }

    /// Mid-turn synthetics must NOT count as turn starts even in a session that also contains turn-start synthetics.
    #[test]
    fn test_truncate_for_prompt_mid_turn_synthetics_do_not_count() {
        let conversation = vec![
            ConversationItem::system("System"),
            ConversationItem::user("<user_info>preamble</user_info>"),
            ConversationItem::user("P0"),
            ConversationItem::interjection("also do this"), // mid-turn
            ConversationItem::assistant("A0"),
            ConversationItem::scheduler_fired("loop fired"), // turn 1
            ConversationItem::system_reminder("reminder"),   // mid-turn
            ConversationItem::assistant("A1"),
            ConversationItem::user("P2"),
        ];

        assert_eq!(conversation_truncate_for_prompt(&conversation, 2), 8);
        assert_eq!(conversation_truncate_for_prompt(&conversation, 1), 5);
    }

    /// Explicit `UserItem::prompt_index` markers are authoritative.
    /// They resync the running index regardless of synthetic reasons.
    /// They also locate the cut in compaction-rebuilt prefixes where counting is structurally wrong.
    #[test]
    fn test_truncate_for_prompt_prefers_prompt_index_markers() {
        let marked = |text: &str, idx: usize| {
            let mut item = ConversationItem::user(text);
            item.set_prompt_index(idx);
            item
        };
        let marked_wake = |text: &str, idx: usize| {
            let mut item = ConversationItem::task_completed(text);
            item.set_prompt_index(idx);
            item
        };

        // Post-compaction shape: rebuilt preamble, carried last user query, summary, then a marker-carrying live turn
        // Counting would assign the carried query index 0 and never find turn 12; the marker does
        let conversation = vec![
            ConversationItem::system("SP"),
            ConversationItem::user("<user_info>rebuilt</user_info>"),
            ConversationItem::user("carried last user query"),
            ConversationItem::user_meta("summary"),
            marked_wake("Background task xyz completed", 11),
            ConversationItem::assistant("A11"),
            marked("P12", 12),
            ConversationItem::assistant("A12"),
        ];

        assert_eq!(conversation_truncate_for_prompt(&conversation, 12), 6);
        assert_eq!(conversation_truncate_for_prompt(&conversation, 11), 4);
        // Unnumbered user rows do not open turns once markers exist (mid-turn phantoms omit prompt_index)
        // Rewind to 12 finds no marker at or above 12
        let mut mixed = conversation.clone();
        let Some(slot) = mixed.get_mut(6) else {
            panic!("expected mixed[6]: {mixed:?}");
        };
        *slot = ConversationItem::user("mid-turn phantom");
        assert_eq!(conversation_truncate_for_prompt(&mixed, 12), mixed.len());
        assert_eq!(conversation_truncate_for_prompt(&mixed, 11), 4);
    }

    /// Mid-turn plain users without `prompt_index` must not shift the cut when real turns carry markers (bash-mode / permission followup shape).
    #[test]
    fn test_truncate_for_prompt_unmarked_phantoms_ignored_when_markers_present() {
        let marked = |text: &str, idx: usize| {
            let mut item = ConversationItem::user(text);
            item.set_prompt_index(idx);
            item
        };
        let conversation = vec![
            ConversationItem::system("System"),
            ConversationItem::user("<user_info>preamble</user_info>"),
            marked("P0", 0),
            ConversationItem::assistant("A0"),
            ConversationItem::user("!pwd phantom"),
            ConversationItem::assistant("bash out"),
            marked("P1", 1),
            ConversationItem::assistant("A1"),
            ConversationItem::user("permission followup phantom"),
            marked("P2", 2),
            ConversationItem::assistant("A2"),
        ];
        // Cut at P2 (index 2) keeps through the followup phantom and drops P2 onward
        assert_eq!(conversation_truncate_for_prompt(&conversation, 2), 9);
        assert_eq!(conversation_truncate_for_prompt(&conversation, 1), 6);
        assert_eq!(conversation_truncate_for_prompt(&conversation, 0), 2);
    }

    /// Mixed upgrade: unmarked historic turns before the first marker still count (contiguous with the first absolute index).
    /// Phantoms after the first marker do not.
    /// Whole-buffer marker mode would under-cut here.
    #[test]
    fn test_truncate_for_prompt_mixed_unmarked_prefix_then_markers() {
        let marked = |text: &str, idx: usize| {
            let mut item = ConversationItem::user(text);
            item.set_prompt_index(idx);
            item
        };
        // Preamble, unmarked P0/P1, then marked P2/P3 with a phantom after the markers
        let conversation = vec![
            ConversationItem::system("System"),
            ConversationItem::user("<user_info>preamble</user_info>"),
            ConversationItem::user("old P0"),
            ConversationItem::assistant("A0"),
            ConversationItem::user("old P1"),
            ConversationItem::assistant("A1"),
            marked("new P2", 2),
            ConversationItem::assistant("A2"),
            ConversationItem::user("!pwd phantom"),
            marked("new P3", 3),
            ConversationItem::assistant("A3"),
        ];
        // Cut at 2 keeps through A1 (drops marked P2 onward)
        assert_eq!(conversation_truncate_for_prompt(&conversation, 2), 6);
        assert_eq!(conversation_truncate_for_prompt(&conversation, 1), 4);
        assert_eq!(conversation_truncate_for_prompt(&conversation, 0), 2);
        assert_eq!(conversation_truncate_for_prompt(&conversation, 3), 9);
    }

    /// `prompt_index` round-trips through JSON and is omitted when `None` (byte-stable with sessions written before the field existed).
    #[test]
    fn test_user_prompt_index_serde_roundtrip() {
        let plain = ConversationItem::user("hello");
        let json = serde_json::to_string(&plain).unwrap();
        assert!(
            !json.contains("prompt_index"),
            "None marker must be omitted, got {json}"
        );

        let mut marked = ConversationItem::user("hello");
        marked.set_prompt_index(7);
        let json = serde_json::to_string(&marked).unwrap();
        assert!(json.contains("\"prompt_index\":7"), "got {json}");
        let back: ConversationItem = serde_json::from_str(&json).unwrap();
        match back {
            ConversationItem::User(u) => assert_eq!(u.prompt_index, Some(7)),
            other => panic!("expected user, got {other:?}"),
        }

        // Old sessions (no field) deserialize as None.
        let legacy: ConversationItem =
            serde_json::from_str(r#"{"type":"user","content":[{"type":"text","text":"hi"}]}"#)
                .unwrap();
        match legacy {
            ConversationItem::User(u) => assert_eq!(u.prompt_index, None),
            other => panic!("expected user, got {other:?}"),
        }
    }

    // ============================================================================
    // transform_conversation_cwd Tests
    // ============================================================================

    #[test]
    fn test_transform_cwd_with_image_content() {
        let mut items = vec![ConversationItem::user_with_parts(vec![
            ContentPart::Text {
                text: "Look at /old/path/image.png".into(),
            },
            ContentPart::Image {
                url: "https://example.com/img.png".into(),
            },
        ])];

        transform_conversation_cwd(&mut items, "/old/path", "/new/path");

        let Some(ConversationItem::User(u)) = items.first() else {
            panic!("expected user: {items:?}");
        };
        let [ContentPart::Text { text }, ContentPart::Image { url }, ..] = u.content.as_slice()
        else {
            panic!("expected text+image: {:?}", u.content);
        };
        assert_eq!(text.as_ref(), "Look at /new/path/image.png");
        // Image URLs are left untouched
        assert_eq!(url.as_ref(), "https://example.com/img.png");
    }

    // ============================================================================
    // transform_conversation_cwd Tool Call & Edge Case Tests
    // ============================================================================

    #[test]
    fn test_transform_cwd_transforms_tool_call_arguments() {
        // Tool call arguments containing paths are transformed alongside text content.
        // The model then sees consistent paths on the next turn
        let worktree = "/home/user/.grok/worktrees/project/ab-uuid-a";
        let root = "/home/user/project";

        let mut items = vec![ConversationItem::Assistant(AssistantItem {
            content: format!("I'll read the file at {worktree}/src/main.rs").into(),
            tool_calls: vec![
                ToolCall {
                    namespace: None,
                    id: "call_1".into(),
                    name: "read_file".to_string(),
                    arguments: format!(r#"{{"target_file":"{worktree}/src/main.rs"}}"#).into(),
                },
                ToolCall {
                    namespace: None,
                    id: "call_2".into(),
                    name: "search_replace".to_string(),
                    arguments: format!(
                        r#"{{"file_path":"{worktree}/src/lib.rs","old_string":"foo","new_string":"bar"}}"#
                    ).into(),
                },
                ToolCall {
                    namespace: None,
                    id: "call_3".into(),
                    name: "run_terminal_cmd".to_string(),
                    arguments: format!(
                        r#"{{"command":"cargo test --manifest-path {worktree}/Cargo.toml"}}"#
                    ).into(),
                },
            ],
            model_id: None,
            model_fingerprint: None,
            reasoning_effort: None,
        })];

        transform_conversation_cwd(&mut items, worktree, root);

        // Content is transformed
        assert_eq!(
            items.first().map(|i| i.text_content()),
            Some(format!("I'll read the file at {root}/src/main.rs"))
        );

        // Tool call arguments are also transformed
        let Some(ConversationItem::Assistant(a)) = items.first() else {
            panic!("Expected Assistant item: {items:?}");
        };
        let [tc0, tc1, tc2, ..] = a.tool_calls.as_slice() else {
            panic!("expected three tool calls: {:?}", a.tool_calls);
        };
        assert!(
            tc0.arguments.contains(root),
            "read_file arguments should contain root path"
        );
        assert!(
            !tc0.arguments.contains(worktree),
            "read_file arguments should not contain worktree path"
        );
        assert!(
            tc1.arguments.contains(root),
            "search_replace arguments should contain root path"
        );
        assert!(
            !tc1.arguments.contains(worktree),
            "search_replace arguments should not contain worktree path"
        );
        assert!(
            tc2.arguments.contains(root),
            "run_terminal_cmd arguments should contain root path"
        );
        assert!(
            !tc2.arguments.contains(worktree),
            "run_terminal_cmd arguments should not contain worktree path"
        );
    }

    #[test]
    fn test_transform_cwd_worktree_to_root_syncback() {
        // End-to-end sync-back scenario: worktree paths become root paths
        // This simulates what happens when a forked session's worktree contents are synced back to the original root path
        let worktree = "/home/user/.grok/worktrees/myproject/fork-a";
        let root = "/home/user/myproject";

        let mut items = vec![
            // System prompt with worktree cwd
            ConversationItem::system(format!(
                "You are an AI assistant. The user's workspace is at {worktree}."
            )),
            // User message (typically doesn't have worktree paths, but could)
            ConversationItem::user("Fix the bug in main.rs"),
            // Assistant saying what it found
            ConversationItem::assistant(format!(
                "I found the issue in {worktree}/src/main.rs at line 42."
            )),
            // Tool result from read_file
            ConversationItem::tool_result(
                "call_1",
                format!("Contents of {worktree}/src/main.rs:\nfn main() {{}}\n"),
            ),
            // Assistant with tool calls for the fix
            ConversationItem::Assistant(AssistantItem {
                content: format!("I'll fix the bug in {worktree}/src/main.rs").into(),
                tool_calls: vec![ToolCall {
                    namespace: None,
                    id: "call_2".into(),
                    name: "search_replace".to_string(),
                    arguments: format!(
                        r#"{{"file_path":"{worktree}/src/main.rs","old_string":"fn main() {{}}","new_string":"fn main() {{\n    println!(\"Hello\");\n}}"}}"#
                    ).into(),
                }],
                model_id: None,
                model_fingerprint: None,
                reasoning_effort: None,
            }),
        ];

        transform_conversation_cwd(&mut items, worktree, root);

        // All text content should be transformed
        assert!(
            items
                .first()
                .is_some_and(|i| i.text_content().contains(root))
        );
        assert!(
            items
                .first()
                .is_some_and(|i| !i.text_content().contains(worktree))
        );

        assert!(
            items
                .get(2)
                .is_some_and(|i| i.text_content().contains(root))
        );
        assert!(
            items
                .get(2)
                .is_some_and(|i| !i.text_content().contains(worktree))
        );

        assert!(
            items
                .get(3)
                .is_some_and(|i| i.text_content().contains(root))
        );
        assert!(
            items
                .get(3)
                .is_some_and(|i| !i.text_content().contains(worktree))
        );

        assert!(
            items
                .get(4)
                .is_some_and(|i| i.text_content().contains(root))
        );
        assert!(
            items
                .get(4)
                .is_some_and(|i| !i.text_content().contains(worktree))
        );

        // Tool call arguments are also transformed (worktree to root)
        let Some(ConversationItem::Assistant(a)) = items.get(4) else {
            panic!("expected assistant at 4: {items:?}");
        };
        let Some(tc) = a.tool_calls.first() else {
            panic!("expected tool call: {:?}", a.tool_calls);
        };
        assert!(
            tc.arguments.contains(root),
            "tool_call arguments should contain root path after sync-back"
        );
        assert!(
            !tc.arguments.contains(worktree),
            "tool_call arguments should not contain worktree path after sync-back"
        );
    }

    #[test]
    fn test_transform_cwd_forward_fork_root_to_worktree() {
        // Forward direction: root to worktree (forking)
        // Tool call arguments are transformed so the fork session's history has consistent worktree paths everywhere
        let root = "/home/user/myproject";
        let worktree = "/home/user/.grok/worktrees/myproject/fork-a";

        let mut items = vec![
            ConversationItem::system(format!("Working in {root}.")),
            ConversationItem::Assistant(AssistantItem {
                content: format!("I previously edited {root}/src/main.rs").into(),
                tool_calls: vec![ToolCall {
                    namespace: None,
                    id: "call_1".into(),
                    name: "read_file".to_string(),
                    arguments: format!(r#"{{"target_file":"{root}/src/main.rs"}}"#).into(),
                }],
                model_id: None,
                model_fingerprint: None,
                reasoning_effort: None,
            }),
        ];

        transform_conversation_cwd(&mut items, root, worktree);

        // Text content transformed to worktree
        assert!(
            items
                .first()
                .is_some_and(|i| i.text_content().contains(worktree))
        );

        // Tool calls also transformed to worktree
        let Some(ConversationItem::Assistant(a)) = items.get(1) else {
            panic!("expected assistant at 1: {items:?}");
        };
        let Some(tc) = a.tool_calls.first() else {
            panic!("expected tool call: {:?}", a.tool_calls);
        };
        assert!(
            tc.arguments.contains(worktree),
            "tool_call arguments should contain worktree path after forward fork"
        );
        assert!(
            !tc.arguments.contains(root),
            "tool_call arguments should not contain root path after forward fork"
        );
    }

    #[test]
    fn test_transform_cwd_no_false_positives_on_partial_match() {
        // Ensure we don't accidentally match a prefix that's a substring
        let mut items = vec![ConversationItem::user(
            "/home/user/myproject-extra/src/main.rs and /home/user/myproject/src/lib.rs",
        )];

        transform_conversation_cwd(&mut items, "/home/user/myproject", "/new/path");

        // Both paths get transformed because str::replace does substring matching.
        // "/home/user/myproject-extra" contains "/home/user/myproject" as a prefix, so it becomes "/new/path-extra" (a known false positive)
        assert_eq!(
            items.first().map(|i| i.text_content()).as_deref(),
            Some("/new/path-extra/src/main.rs and /new/path/src/lib.rs")
        );
    }

    #[test]
    fn test_transform_cwd_mixed_conversation_full() {
        // Full conversation with all item types and multiple path occurrences
        let src = "/worktree/abc";
        let dst = "/root/project";

        let mut items = vec![
            ConversationItem::system(format!("Workspace: {src}")),
            ConversationItem::user_with_parts(vec![
                ContentPart::Text {
                    text: format!("Edit {src}/a.rs").into(),
                },
                ContentPart::Text {
                    text: format!("And {src}/b.rs").into(),
                },
            ]),
            ConversationItem::assistant(format!("Done with {src}/a.rs and {src}/b.rs")),
            ConversationItem::tool_result("call_1", format!("File {src}/a.rs saved")),
        ];

        transform_conversation_cwd(&mut items, src, dst);

        // System
        assert_eq!(
            items.first().map(|i| i.text_content()),
            Some(format!("Workspace: {dst}"))
        );

        // User - both text parts
        let Some(ConversationItem::User(u)) = items.get(1) else {
            panic!("expected user at 1: {items:?}");
        };
        let [
            ContentPart::Text { text: t0 },
            ContentPart::Text { text: t1 },
            ..,
        ] = u.content.as_slice()
        else {
            panic!("expected two text parts: {:?}", u.content);
        };
        assert_eq!(t0.as_ref(), format!("Edit {dst}/a.rs").as_str());
        assert_eq!(t1.as_ref(), format!("And {dst}/b.rs").as_str());

        // Assistant text
        assert_eq!(
            items.get(2).map(|i| i.text_content()),
            Some(format!("Done with {dst}/a.rs and {dst}/b.rs"))
        );

        // Tool result
        assert_eq!(
            items.get(3).map(|i| i.text_content()),
            Some(format!("File {dst}/a.rs saved"))
        );
    }

    #[test]
    fn test_transform_cwd_assistant_only_tool_calls_no_content() {
        // Assistant message with empty content but tool calls containing paths
        let worktree = "/home/user/.grok/worktrees/proj/fork-a";
        let root = "/home/user/proj";

        let mut items = vec![ConversationItem::assistant_tool_calls(vec![
            ToolCall {
                namespace: None,
                id: "call_1".into(),
                name: "read_file".to_string(),
                arguments: format!(r#"{{"target_file":"{worktree}/src/main.rs"}}"#).into(),
            },
            ToolCall {
                namespace: None,
                id: "call_2".into(),
                name: "grep".to_string(),
                arguments: format!(r#"{{"pattern":"TODO","path":"{worktree}/src"}}"#).into(),
            },
        ])];

        transform_conversation_cwd(&mut items, worktree, root);

        // Content is empty, so no transform there
        assert_eq!(items.first().map(|i| i.text_content()).as_deref(), Some(""));

        // Tool call arguments are transformed
        let Some(ConversationItem::Assistant(a)) = items.first() else {
            panic!("expected assistant: {items:?}");
        };
        let [tc0, tc1, ..] = a.tool_calls.as_slice() else {
            panic!("expected two tool calls: {:?}", a.tool_calls);
        };
        assert!(
            tc0.arguments.contains(root),
            "read_file arguments should contain root path"
        );
        assert!(
            !tc0.arguments.contains(worktree),
            "read_file arguments should not contain worktree path"
        );
        assert!(
            tc1.arguments.contains(root),
            "grep arguments should contain root path"
        );
        assert!(
            !tc1.arguments.contains(worktree),
            "grep arguments should not contain worktree path"
        );
    }

    // ============================================================================
    // ConversationResponse Tests
    // ============================================================================

    #[test]
    fn test_fallback_text_after_empty_response_retry() {
        // Scenario: empty-response retry; text is present but no AgentMessageChunk events were streamed
        let response = ConversationResponse {
            items: vec![ConversationItem::assistant("All features implemented.")],
            stop_reason: Some(StopReason::Stop),
            usage: None,
            cost_usd_ticks: None,
            message_chunks_emitted: 0,
            doom_loop_signals: Vec::new(),
            stop_message: None,
            message_id: None,
            raw_stop_reason: None,
            stop_sequence: None,
        };
        assert_eq!(
            response.fallback_text().as_deref(),
            Some("All features implemented.")
        );
    }

    #[test]
    fn test_fallback_text_none_when_chunks_streamed() {
        // Normal streaming: text was already delivered via AgentMessageChunk events, so no fallback is needed
        let response = ConversationResponse {
            items: vec![ConversationItem::assistant("Hello")],
            stop_reason: Some(StopReason::Stop),
            usage: None,
            cost_usd_ticks: None,
            message_chunks_emitted: 42,
            doom_loop_signals: Vec::new(),
            stop_message: None,
            message_id: None,
            raw_stop_reason: None,
            stop_sequence: None,
        };
        assert!(response.fallback_text().is_none());
    }

    #[test]
    fn test_fallback_text_none_for_empty_response() {
        // Truly empty response (no content, no chunks): no fallback.
        let response = ConversationResponse {
            items: vec![ConversationItem::assistant("")],
            stop_reason: None,
            usage: None,
            cost_usd_ticks: None,
            message_chunks_emitted: 0,
            doom_loop_signals: Vec::new(),
            stop_message: None,
            message_id: None,
            raw_stop_reason: None,
            stop_sequence: None,
        };
        assert!(response.fallback_text().is_none());
    }

    #[test]
    fn test_fallback_text_fires_for_reasoning_only_stream() {
        // Reasoning-only scenario: the model produced only thought chunks (which increment chunk_index but NOT message_chunks_emitted)
        // The final text arrived at completion time, so message_chunks_emitted is 0 even though the model did produce content
        // The fallback MUST fire in this case
        let response = ConversationResponse {
            items: vec![ConversationItem::assistant("Summary after reasoning.")],
            stop_reason: Some(StopReason::Stop),
            usage: None,
            cost_usd_ticks: None,
            message_chunks_emitted: 0, // only reasoning chunks were streamed
            doom_loop_signals: Vec::new(),
            stop_message: None,
            message_id: None,
            raw_stop_reason: None,
            stop_sequence: None,
        };
        assert_eq!(
            response.fallback_text().as_deref(),
            Some("Summary after reasoning.")
        );
    }

    #[test]
    fn test_fallback_text_none_for_tool_call_only_response() {
        // Tool-call-only response: no text content, no fallback needed.
        let response = ConversationResponse {
            items: vec![ConversationItem::assistant_tool_calls(vec![ToolCall {
                namespace: None,
                id: "1".into(),
                name: "read_file".to_string(),
                arguments: "{}".into(),
            }])],
            stop_reason: Some(StopReason::ToolCalls),
            usage: None,
            cost_usd_ticks: None,
            message_chunks_emitted: 0,
            doom_loop_signals: Vec::new(),
            stop_message: None,
            message_id: None,
            raw_stop_reason: None,
            stop_sequence: None,
        };
        assert!(response.fallback_text().is_none());
    }

    // ============================================================================
    // StopReason Conversion Tests
    // ============================================================================

    #[test]
    fn test_stop_reason_from_finish_reason() {
        assert_eq!(StopReason::from(FinishReason::Stop), StopReason::Stop);
        assert_eq!(StopReason::from(FinishReason::Length), StopReason::Length);
        assert_eq!(
            StopReason::from(FinishReason::ToolCalls),
            StopReason::ToolCalls
        );
        assert_eq!(
            StopReason::from(FinishReason::FunctionCall),
            StopReason::ToolCalls
        );
        assert_eq!(
            StopReason::from(FinishReason::ContentFilter),
            StopReason::ContentFilter
        );
    }

    #[test]
    fn test_conversation_item_with_model_id() {
        let item = ConversationItem::assistant("Hello").with_model_id("grok-3");

        let ConversationItem::Assistant(a) = item else {
            panic!("Expected Assistant");
        };
        assert_eq!(a.model_id, Some("grok-3".to_string()));

        // Non-assistant should be unchanged
        let user = ConversationItem::user("Hi").with_model_id("grok-3");
        assert_matches!(user, ConversationItem::User(_));
    }

    #[test]
    fn test_repair_no_tool_calls() {
        let mut conv = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hello"),
            ConversationItem::assistant("hi"),
        ];
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            0
        );
        assert_eq!(conv.len(), 3);
    }

    #[test]
    fn test_repair_all_answered() {
        let mut conv = vec![
            assistant_with_calls(&[("c1", "read_file")]),
            ConversationItem::tool_result("c1", "ok"),
        ];
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            0
        );
    }

    #[test]
    fn test_repair_single_dangling() {
        let mut conv = vec![
            ConversationItem::user("hello"),
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
        ];
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            1
        );
        assert_eq!(conv.len(), 3);
        assert_matches!(conv.get(2), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
            assert!(tr.content.contains("cancelled"));
            assert!(tr.content.contains("run_terminal_cmd"));
        });
    }

    #[test]
    fn test_has_dangling_tool_calls() {
        // No tool calls: not dangling
        assert!(!has_dangling_tool_calls(&[
            ConversationItem::user("hello"),
            ConversationItem::assistant("hi"),
        ]));
        // Fully answered tool call: not dangling
        assert!(!has_dangling_tool_calls(&[
            assistant_with_calls(&[("c1", "read_file")]),
            ConversationItem::tool_result("c1", "ok"),
        ]));
        // Unanswered tool call (mid-tool / parked-on-permission case): dangling
        assert!(has_dangling_tool_calls(&[
            ConversationItem::user("hello"),
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
        ]));
        // Partially answered parallel calls: dangling
        assert!(has_dangling_tool_calls(&[
            assistant_with_calls(&[("c1", "a"), ("c2", "b")]),
            ConversationItem::tool_result("c1", "ok"),
        ]));
    }

    #[test]
    fn test_repair_single_dangling_harness_halted() {
        let mut conv = vec![
            ConversationItem::user("hello"),
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
        ];
        assert_eq!(
            repair_dangling_tool_calls(
                &mut conv,
                DanglingToolCallReason::HarnessHalted {
                    class: "policy_guard",
                },
            ),
            1
        );
        assert_eq!(conv.len(), 3);
        assert_matches!(conv.get(2), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
            assert_eq!(
                tr.content.as_ref(),
                "Tool execution was halted by the harness (policy_guard); \
                 the tool `run_terminal_cmd` was not executed.",
            );
            assert!(!tr.content.contains("user"));
        });
    }

    #[test]
    fn test_repair_multiple_dangling_with_harness_halted_preserves_order() {
        // Two parallel dangling tool calls, both rendered with the harness-halted wording, must be appended in original call order
        // Each carries its own tool name
        let mut conv = vec![assistant_with_calls(&[
            ("read_call_1", "read_file"),
            ("grep_call_2", "grep"),
        ])];
        assert_eq!(
            repair_dangling_tool_calls(
                &mut conv,
                DanglingToolCallReason::HarnessHalted {
                    class: "policy_guard",
                },
            ),
            2
        );
        assert_eq!(conv.len(), 3);
        assert_matches!(conv.get(1), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "read_call_1");
            assert!(tr.content.contains("`read_file`"));
            assert!(tr.content.contains("policy_guard"));
        });
        assert_matches!(conv.get(2), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "grep_call_2");
            assert!(tr.content.contains("`grep`"));
        });
    }

    #[test]
    fn test_repair_multiple_dangling() {
        let mut conv = vec![assistant_with_calls(&[("c1", "read_file"), ("c2", "grep")])];
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            2
        );
        assert_eq!(conv.len(), 3);
        assert_matches!(conv.get(1), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
        });
        assert_matches!(conv.get(2), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c2");
        });
    }

    #[test]
    fn test_repair_partial() {
        // call_1 answered, call_2 not
        let mut conv = vec![
            assistant_with_calls(&[("c1", "read_file"), ("c2", "grep")]),
            ConversationItem::tool_result("c1", "file contents"),
        ];
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            1
        );
        assert_eq!(conv.len(), 3);
        // Existing result stays at index 1, synthetic inserted after it
        assert_matches!(conv.get(1), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
            assert_eq!(tr.content.as_ref(), "file contents");
        });
        assert_matches!(conv.get(2), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c2");
            assert!(tr.content.contains("cancelled"));
        });
    }

    #[test]
    fn test_repair_idempotent() {
        let mut conv = vec![
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
            ConversationItem::user("hi"),
        ];
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            1
        );
        assert_eq!(conv.len(), 3);
        // Synthetic result inserted right after the assistant, before the user message
        assert_matches!(conv.get(1), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
        });
        assert_matches!(conv.get(2), Some(ConversationItem::User(_)));
        // Second call: nothing to repair
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            0
        );
        assert_eq!(conv.len(), 3);
    }

    /// GAP-B4 (spec L3898-3902): a dangling call repaired after user
    /// cancellation is a cancelled outcome — the synthetic pairing must be
    /// flagged so it reaches the Anthropic wire with `is_error: true`.
    #[test]
    fn test_repair_dangling_user_cancelled_marks_is_error() {
        let mut conv = vec![
            ConversationItem::user("hello"),
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
        ];
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            1
        );
        assert_matches!(&conv[2], ConversationItem::ToolResult(tr) => {
            assert!(
                tr.is_error,
                "a UserCancelled dangling repair must synthesize an is_error-flagged pairing"
            );
        });
    }

    /// GAP-B4 (spec L3898-3902): a dangling call repaired after a harness
    /// halt is a fatal outcome — the synthetic pairing must be flagged the
    /// same way (this lane runs on the live request path, so resumed/aborted
    /// sessions must not reach the wire unflagged).
    #[test]
    fn test_repair_dangling_harness_halted_marks_is_error() {
        let mut conv = vec![
            ConversationItem::user("hello"),
            assistant_with_calls(&[("c1", "read_file")]),
        ];
        assert_eq!(
            repair_dangling_tool_calls(
                &mut conv,
                DanglingToolCallReason::HarnessHalted {
                    class: "internal_error",
                },
            ),
            1
        );
        assert_matches!(&conv[2], ConversationItem::ToolResult(tr) => {
            assert!(
                tr.is_error,
                "a HarnessHalted dangling repair must synthesize an is_error-flagged pairing"
            );
        });
    }

    #[test]
    fn test_repair_first_turn_resolved_second_dangling() {
        // First turn fully resolved, second turn dangling
        let mut conv = vec![
            assistant_with_calls(&[("c1", "read_file")]),
            ConversationItem::tool_result("c1", "ok"),
            ConversationItem::assistant("done"),
            ConversationItem::user("second"),
            assistant_with_calls(&[("c2", "run_terminal_cmd")]),
        ];
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            1
        );
        assert_eq!(conv.len(), 6);
        assert_matches!(conv.get(5), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c2");
        });
    }

    #[test]
    fn test_repair_dangling_before_text_only_assistant() {
        // First assistant has dangling tool call, second is text-only.
        // The full scan must still repair the first assistant's dangling call.
        let mut conv = vec![
            assistant_with_calls(&[("c1", "read_file")]),
            ConversationItem::assistant("text-only response"),
        ];
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            1
        );
        assert_eq!(conv.len(), 3);
        assert_matches!(conv.get(1), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
            assert!(tr.content.contains("cancelled"));
        });
        assert_matches!(conv.get(2), Some(ConversationItem::Assistant(a)) => {
            assert!(a.tool_calls.is_empty());
        });
    }

    #[test]
    fn test_repair_inserts_after_last_tool_result() {
        // Assistant made 3 calls, first two answered, third dangling.
        // There's a user message after the tool results
        // The synthetic result goes after the last tool result, before the user message
        let mut conv = vec![
            assistant_with_calls(&[("c1", "read_file"), ("c2", "grep"), ("c3", "bash")]),
            ConversationItem::tool_result("c1", "file contents"),
            ConversationItem::tool_result("c2", "grep results"),
        ];
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            1
        );
        assert_eq!(conv.len(), 4);
        // c1 result at index 1, c2 result at index 2, synthetic c3 at index 3
        assert_matches!(conv.get(3), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c3");
            assert!(tr.content.contains("cancelled"));
        });
    }

    #[test]
    fn test_repair_inserts_before_trailing_user_message() {
        // Assistant made calls, no answers, then user sent a message.
        // Synthetic results should go right after the assistant, before the user message.
        let mut conv = vec![
            ConversationItem::user("do stuff"),
            assistant_with_calls(&[("c1", "read_file"), ("c2", "grep")]),
            ConversationItem::user("never mind"),
        ];
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            2
        );
        assert_eq!(conv.len(), 5);
        // Original: [user, assistant, user]
        // After:    [user, assistant, tool(c1), tool(c2), user]
        assert_matches!(conv.get(2), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
        });
        assert_matches!(conv.get(3), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c2");
        });
        assert_matches!(conv.get(4), Some(ConversationItem::User(_)));
    }

    #[test]
    fn test_repair_multiple_assistants_dangling_throughout() {
        // Simulates an old session where the user interrupted multiple tool calls across the conversation
        // All dangling calls must be repaired, not just the last one
        let mut conv = vec![
            ConversationItem::user("hello"),
            // Turn 1: assistant makes a call, user interrupts
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
            ConversationItem::user("no, the repo is already cloned"),
            // Turn 2: assistant works normally
            assistant_with_calls(&[("c2", "read_file")]),
            ConversationItem::tool_result("c2", "file contents"),
            ConversationItem::assistant("here's what I found"),
            // Turn 3: assistant makes a call, user interrupts again
            ConversationItem::user("now do something else"),
            assistant_with_calls(&[("c3", "run_terminal_cmd")]),
            ConversationItem::user("actually never mind"),
            // Turn 4: assistant makes a call, user interrupts yet again
            assistant_with_calls(&[("c4", "grep")]),
        ];
        // c1, c3, c4 are dangling; c2 is answered, so 3 repairs
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            3
        );
        // The 10 original items plus the 3 synthetic results
        assert_eq!(conv.len(), 13);
        // After repair, each unanswered tool call has a synthetic result in place.
        assert_matches!(conv.get(2), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
            assert!(tr.content.contains("cancelled"));
        });
        assert_matches!(conv.get(9), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c3");
            assert!(tr.content.contains("cancelled"));
        });
        assert_matches!(conv.get(12), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c4");
            assert!(tr.content.contains("cancelled"));
        });
        // Idempotent: second run should find nothing
        assert_eq!(
            repair_dangling_tool_calls(&mut conv, DanglingToolCallReason::UserCancelled),
            0
        );
    }

    // ====================================================================
    // dedup_duplicate_tool_results tests
    // ====================================================================

    #[test]
    fn test_dedup_no_duplicates() {
        let mut conv = vec![
            assistant_with_calls(&[("c1", "read_file"), ("c2", "grep")]),
            ConversationItem::tool_result("c1", "ok"),
            ConversationItem::tool_result("c2", "found it"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 0);
        assert_eq!(conv.len(), 3);
    }

    #[test]
    fn test_dedup_single_duplicate_keeps_last() {
        // This is the exact bug scenario: cancelled result followed by real result.
        let mut conv = vec![
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
            ConversationItem::tool_result(
                "c1",
                "Tool execution was cancelled by the user (tool `run_terminal_cmd` was not executed).",
            ),
            ConversationItem::tool_result("c1", "exit: 0\nreal output here"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 1);
        assert_eq!(conv.len(), 2); // the assistant and one tool_result
        assert_matches!(conv.get(1), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
            assert!(tr.content.contains("real output here"));
        });
    }

    #[test]
    fn test_dedup_multiple_calls_one_has_dup() {
        let mut conv = vec![
            assistant_with_calls(&[("c1", "read_file"), ("c2", "grep")]),
            ConversationItem::tool_result("c1", "cancelled"),
            ConversationItem::tool_result("c2", "found it"),
            ConversationItem::tool_result("c1", "real content"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 1);
        assert_eq!(conv.len(), 3); // the assistant and two tool_results
        // c1 keeps the real content (last occurrence)
        let c1_results: Vec<_> = conv
            .iter()
            .filter_map(|item| {
                if let ConversationItem::ToolResult(tr) = item
                    && tr.tool_call_id == "c1"
                {
                    return Some(tr.content.as_ref());
                }
                None
            })
            .collect();
        assert_eq!(c1_results, vec!["real content"]);
    }

    #[test]
    fn test_dedup_no_tool_calls() {
        let mut conv = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hello"),
            ConversationItem::assistant("hi"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 0);
        assert_eq!(conv.len(), 3);
    }

    #[test]
    fn test_dedup_empty_conversation() {
        let mut conv = vec![];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 0);
    }

    #[test]
    fn test_dedup_multiple_assistant_messages() {
        // Two assistant messages, each with a duplicate.
        let mut conv = vec![
            assistant_with_calls(&[("c1", "read_file")]),
            ConversationItem::tool_result("c1", "old"),
            ConversationItem::tool_result("c1", "new"),
            ConversationItem::user("ok"),
            assistant_with_calls(&[("c2", "grep")]),
            ConversationItem::tool_result("c2", "stale"),
            ConversationItem::tool_result("c2", "fresh"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 2);
        assert_eq!(conv.len(), 5); // Two assistants, two kept tool_results, and one user remain
        assert_matches!(conv.get(1), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c1");
            assert_eq!(tr.content.as_ref(), "new");
        });
        assert_matches!(conv.get(4), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.tool_call_id, "c2");
            assert_eq!(tr.content.as_ref(), "fresh");
        });
    }

    #[test]
    fn test_dedup_idempotent() {
        let mut conv = vec![
            assistant_with_calls(&[("c1", "read_file")]),
            ConversationItem::tool_result("c1", "cancelled"),
            ConversationItem::tool_result("c1", "real"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 1);
        assert_eq!(conv.len(), 2);
        // Second run should be a no-op.
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 0);
        assert_eq!(conv.len(), 2);
    }

    // ====================================================================
    // R3 late-result dedup (apex add33 b′): keep-first for out-of-run results
    // ====================================================================

    fn r3_results_for<'a>(conv: &'a [ConversationItem], id: &str) -> Vec<&'a str> {
        conv.iter()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(tr) if tr.tool_call_id == id => {
                    Some(tr.content.as_ref())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn r3_bprime_same_shape_out_of_run_dup_keeps_first() {
        // [asst c1, syn, user, real c1]: the late real result sits after the prompt.
        let mut conv = vec![
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
            ConversationItem::tool_result_error("c1", "cancelled synthetic"),
            ConversationItem::user("next prompt"),
            ConversationItem::tool_result("c1", "late real output"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 1);
        assert_eq!(r3_results_for(&conv, "c1"), vec!["cancelled synthetic"]);
        assert_eq!(conv.len(), 3);
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 0, "idempotent");
    }

    #[test]
    fn r3_bprime_asst_shape_out_of_run_dup_keeps_first() {
        // [asst c1, syn, user, asst, real c1]: the late real result lands in another
        // assistant's run, which does not declare c1.
        let mut conv = vec![
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
            ConversationItem::tool_result_error("c1", "cancelled synthetic"),
            ConversationItem::user("next prompt"),
            assistant_with_calls(&[("c2", "grep")]),
            ConversationItem::tool_result("c1", "late real output"),
            ConversationItem::tool_result("c2", "found"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 1);
        assert_eq!(r3_results_for(&conv, "c1"), vec!["cancelled synthetic"]);
        assert_eq!(r3_results_for(&conv, "c2"), vec!["found"]);
    }

    #[test]
    fn r3_c22_lone_non_adjacent_result_without_sibling_is_kept() {
        // A non-adjacent result with no earlier result for its id is not a duplicate:
        // b′ must leave it alone (that is strip_displaced_tool_results' job, not dedup's).
        let mut conv = vec![
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
            ConversationItem::user("next prompt"),
            ConversationItem::tool_result("c1", "only result"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 0);
        assert_eq!(conv.len(), 3);
        assert_eq!(r3_results_for(&conv, "c1"), vec!["only result"]);
    }

    #[test]
    fn r3_bprime_redeclared_id_starts_a_new_answer() {
        // A later assistant that declares the same id again is a new call: its own
        // in-run result is not a duplicate of the older call's result.
        let mut conv = vec![
            assistant_with_calls(&[("c1", "read_file")]),
            ConversationItem::tool_result("c1", "first call"),
            ConversationItem::user("again"),
            assistant_with_calls(&[("c1", "read_file")]),
            ConversationItem::tool_result("c1", "second call"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 0);
        assert_eq!(
            r3_results_for(&conv, "c1"),
            vec!["first call", "second call"]
        );
    }

    // ====================================================================
    // F1: duplicate tool_result outside the declaring run (wire 400s q2a/q2b)
    // ====================================================================

    fn f1_results_for<'a>(conv: &'a [ConversationItem], id: &str) -> Vec<&'a str> {
        conv.iter()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(tr) if tr.tool_call_id == id => {
                    Some(tr.content.as_ref())
                }
                _ => None,
            })
            .collect()
    }

    /// Encodes `items` for the Anthropic Messages wire and lists the two
    /// tool_result violations the API rejects with a 400:
    /// - `dup <id> in messages.N`: one user message carries two tool_result
    ///   blocks for one id (q2a, "each tool_use must have a single result");
    /// - `orphan <id> in messages.N`: a tool_result whose id the previous
    ///   assistant message does not declare (q2b, "unexpected `tool_use_id`").
    fn f1_messages_wire_violations(items: &[ConversationItem]) -> Vec<String> {
        let mut req = ConversationRequest::default();
        req.model = Some("claude-opus-5-test".to_owned());
        req.items = items.to_vec();
        let body = serde_json::to_value(build_messages_request(&req)).expect("encodes");
        let empty = Vec::new();
        let messages = body["messages"].as_array().unwrap_or(&empty);
        let blocks = |m: &serde_json::Value| m["content"].as_array().cloned().unwrap_or_default();
        let mut violations = Vec::new();
        for (n, msg) in messages.iter().enumerate() {
            if msg["role"] != "user" {
                continue;
            }
            let declared: std::collections::HashSet<String> = n
                .checked_sub(1)
                .and_then(|p| messages.get(p))
                .filter(|prev| prev["role"] == "assistant")
                .map(|prev| {
                    blocks(prev)
                        .iter()
                        .filter(|b| b["type"] == "tool_use")
                        .filter_map(|b| b["id"].as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let mut seen = std::collections::HashSet::new();
            for b in blocks(msg).iter().filter(|b| b["type"] == "tool_result") {
                let id = b["tool_use_id"].as_str().unwrap_or_default().to_owned();
                if !declared.contains(&id) {
                    violations.push(format!("orphan {id} in messages.{n}"));
                }
                if !seen.insert(id.clone()) {
                    violations.push(format!("dup {id} in messages.{n}"));
                }
            }
        }
        violations
    }

    #[test]
    fn f1_dedup_same_message_split_by_user_text_keeps_first() {
        // q2a: R1 same-role merge folds [result, user text, result] into ONE
        // user message, so the second copy is a same-message duplicate on the
        // wire even though the in-run pass never sees it.
        let mut conv = vec![
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
            ConversationItem::tool_result_error("c1", "cancelled synthetic"),
            ConversationItem::system_reminder("reminder between the copies"),
            ConversationItem::tool_result("c1", "late real output"),
        ];
        let before = f1_messages_wire_violations(&conv);
        assert!(
            before.len() == 1 && before.iter().all(|v| v.starts_with("dup c1 ")),
            "precondition: without dedup the q2a shape reaches the Messages wire: {before:?}"
        );
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 1);
        assert_eq!(f1_results_for(&conv, "c1"), vec!["cancelled synthetic"]);
        assert!(f1_messages_wire_violations(&conv).is_empty());
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 0, "idempotent");
    }

    #[test]
    fn f1_dedup_across_user_messages_keeps_the_adjacent_copy() {
        // q2b: [tool_use A], [tool_result A], assistant [text], [tool_result A].
        // The second copy is in another user message whose previous assistant
        // does not declare A. Keeping it (keep-last) would keep the orphan.
        let mut conv = vec![
            ConversationItem::user("go"),
            assistant_with_calls(&[("c1", "read_file")]),
            ConversationItem::tool_result("c1", "first"),
            ConversationItem::assistant("text only"),
            ConversationItem::tool_result("c1", "second"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 1);
        assert_eq!(f1_results_for(&conv, "c1"), vec!["first"]);
        assert_matches!(conv.get(2), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.content.as_ref(), "first");
        });
        assert!(f1_messages_wire_violations(&conv).is_empty());
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 0, "idempotent");
    }

    #[test]
    fn f1_dedup_across_user_messages_in_another_assistants_run() {
        // The late copy lands in the run of a later assistant that declares a
        // different id: same message as c2's result, previous assistant has no c1.
        let mut conv = vec![
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
            ConversationItem::tool_result_error("c1", "cancelled synthetic"),
            ConversationItem::user("next prompt"),
            assistant_with_calls(&[("c2", "grep")]),
            ConversationItem::tool_result("c1", "late real output"),
            ConversationItem::tool_result("c2", "found"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 1);
        assert_eq!(f1_results_for(&conv, "c1"), vec!["cancelled synthetic"]);
        assert_eq!(f1_results_for(&conv, "c2"), vec!["found"]);
        assert!(f1_messages_wire_violations(&conv).is_empty());
    }

    #[test]
    fn f1_dedup_redeclared_id_keeps_one_result_per_declaration() {
        // A provider (or the length-salvage mock, toolu_u5a_0) re-declares c1.
        // Each declaration must keep exactly one result: dropping either
        // in-run result would leave that tool_use unanswered, itself a 400.
        // The out-of-run copies after each declaration are duplicates.
        let mut conv = vec![
            assistant_with_calls(&[("c1", "read_file")]),
            ConversationItem::tool_result("c1", "a1"),
            ConversationItem::system_reminder("continue"),
            ConversationItem::tool_result("c1", "a1 late"),
            assistant_with_calls(&[("c1", "read_file")]),
            ConversationItem::tool_result("c1", "a2"),
            ConversationItem::assistant("text only"),
            ConversationItem::tool_result("c1", "a2 late"),
        ];
        let before = f1_messages_wire_violations(&conv);
        assert!(
            before.iter().any(|v| v.starts_with("dup c1 ")),
            "precondition: the first declaration's user message carries two c1 results: {before:?}"
        );
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 2);
        assert_eq!(f1_results_for(&conv, "c1"), vec!["a1", "a2"]);
        assert!(f1_messages_wire_violations(&conv).is_empty());
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 0, "idempotent");
    }

    #[test]
    fn f1_dedup_in_run_keep_last_then_out_of_run_dropped() {
        // The in-run pass is unchanged (keep-last picks "real"); the out-of-run
        // pass then drops the copy after the prompt.
        let mut conv = vec![
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
            ConversationItem::tool_result_error("c1", "cancelled synthetic"),
            ConversationItem::tool_result("c1", "real"),
            ConversationItem::user("next prompt"),
            ConversationItem::tool_result("c1", "late copy"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 2);
        assert_eq!(f1_results_for(&conv, "c1"), vec!["real"]);
        assert!(f1_messages_wire_violations(&conv).is_empty());
    }

    #[test]
    fn f1_dedup_lone_displaced_result_is_not_a_duplicate() {
        // No earlier result for the id: not dedup's case
        // (strip_displaced_tool_results / repair own it).
        let mut conv = vec![
            assistant_with_calls(&[("c1", "run_terminal_cmd")]),
            ConversationItem::user("next prompt"),
            ConversationItem::tool_result("c1", "only result"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 0);
        assert_eq!(f1_results_for(&conv, "c1"), vec!["only result"]);
    }

    #[test]
    fn f1_length_salvage_redeclared_shape_is_left_paired() {
        // Pin, passes before and after: the kp-port-b length-salvage resubmit
        // shape (A[toolu_u5a_0], R, reminder, A[toolu_u5a_0], R). Each result is
        // adjacent to its own declaration, so result dedup has nothing to drop.
        // Whether the wire accepts a re-declared tool_use id is a separate,
        // unprobed question, not a tool_result duplicate.
        let mut conv = vec![
            ConversationItem::user("go"),
            assistant_with_calls(&[("toolu_u5a_0", "alpha__lookup")]),
            ConversationItem::tool_result("toolu_u5a_0", "r1"),
            ConversationItem::system_reminder("continue"),
            assistant_with_calls(&[("toolu_u5a_0", "alpha__lookup")]),
            ConversationItem::tool_result("toolu_u5a_0", "r2"),
        ];
        assert_eq!(dedup_duplicate_tool_results(&mut conv), 0);
        assert_eq!(f1_results_for(&conv, "toolu_u5a_0"), vec!["r1", "r2"]);
        assert!(f1_messages_wire_violations(&conv).is_empty());
    }

    // ========== strip_images tests ==========

    #[test]
    fn test_strip_images_removes_user_images() {
        let mut req = ConversationRequest::default();
        let mut user = ConversationItem::user("describe this");
        user.add_image("data:image/png;base64,abc123".to_string());
        req.items.push(user);

        let stripped = req.strip_images();
        assert_eq!(stripped.len(), 1);

        // Verify image was replaced with placeholder text
        let Some(ConversationItem::User(user)) = req.items.first() else {
            panic!("Expected User item: {:?}", req.items);
        };
        assert_eq!(user.content.len(), 2); // the original text and the replaced image
        assert_matches!(user.content.get(1), Some(ContentPart::Text { text }) => {
            assert!(text.contains("image removed"));
        });
    }

    #[test]
    fn test_strip_images_returns_zero_when_no_images() {
        let mut req = ConversationRequest::default();
        req.items.push(ConversationItem::user("just text"));
        req.items.push(ConversationItem::system("system prompt"));
        req.items.push(ConversationItem::assistant("response"));

        let stripped = req.strip_images();
        assert_eq!(stripped.len(), 0);
    }

    #[test]
    fn test_strip_images_leaves_text_unchanged() {
        let mut req = ConversationRequest::default();
        req.items.push(ConversationItem::user("hello world"));

        req.strip_images();

        let Some(ConversationItem::User(user)) = req.items.first() else {
            panic!("Expected User item: {:?}", req.items);
        };
        assert_eq!(user.content.len(), 1);
        assert_matches!(user.content.first(), Some(ContentPart::Text { text }) => {
            assert_eq!(text.as_ref(), "hello world");
        });
    }

    #[test]
    fn test_strip_images_ignores_system_assistant_tool_items() {
        let mut req = ConversationRequest::default();
        req.items.push(ConversationItem::system("system prompt"));
        req.items.push(ConversationItem::assistant("response"));
        req.items
            .push(ConversationItem::tool_result("call-1", "result text"));

        let stripped = req.strip_images();
        assert_eq!(stripped.len(), 0);

        // Verify nothing was modified
        assert_matches!(req.items.first(), Some(ConversationItem::System(s)) => {
            assert_eq!(s.content.as_ref(), "system prompt");
        });
        assert_matches!(req.items.get(1), Some(ConversationItem::Assistant(a)) => {
            assert_eq!(a.content.as_ref(), "response");
        });
        assert_matches!(req.items.get(2), Some(ConversationItem::ToolResult(tr)) => {
            assert_eq!(tr.content.as_ref(), "result text");
        });
    }

    #[test]
    fn test_strip_images_mixed_content_only_replaces_images() {
        let mut req = ConversationRequest::default();
        let mut user = ConversationItem::user("look at these");
        user.add_image("data:image/png;base64,img1".to_string());
        req.items.push(user);

        req.strip_images();

        let Some(ConversationItem::User(user)) = req.items.first() else {
            panic!("Expected User item: {:?}", req.items);
        };
        assert_eq!(user.content.len(), 2);
        // Text part preserved
        assert_matches!(user.content.first(), Some(ContentPart::Text { text }) => {
            assert_eq!(text.as_ref(), "look at these");
        });
        // Image part replaced
        assert_matches!(user.content.get(1), Some(ContentPart::Text { text }) => {
            assert!(text.contains("image removed"));
        });
    }

    #[test]
    fn test_strip_images_multiple_user_items_with_images() {
        let mut req = ConversationRequest::default();

        let mut user1 = ConversationItem::user("first");
        user1.add_image("data:image/png;base64,aaa".to_string());
        user1.add_image("data:image/png;base64,bbb".to_string());
        req.items.push(user1);

        req.items.push(ConversationItem::assistant("ok"));

        let mut user2 = ConversationItem::user("second");
        user2.add_image("data:image/png;base64,ccc".to_string());
        req.items.push(user2);

        let stripped = req.strip_images();
        assert_eq!(stripped.len(), 3);
    }

    #[test]
    fn test_strip_images_clears_tool_result_images() {
        let mut req = ConversationRequest::default();
        req.items.push(ConversationItem::tool_result_with_images(
            "call_1",
            "Read image file: photo.png",
            vec![
                ContentPart::Image {
                    url: "data:image/png;base64,aaa".into(),
                },
                ContentPart::Image {
                    url: "data:image/png;base64,bbb".into(),
                },
            ],
        ));

        let stripped = req.strip_images();
        assert_eq!(stripped.len(), 2);

        let Some(ConversationItem::ToolResult(t)) = req.items.first() else {
            panic!("Expected ToolResult: {:?}", req.items);
        };
        assert!(t.images.is_empty(), "images should be cleared after strip");
        assert_eq!(
            t.content.as_ref(),
            "Read image file: photo.png",
            "text content preserved"
        );
    }

    /// The URL-scoped strip: listed URLs are stripped from both part kinds (User images become the placeholder, ToolResult images are removed).
    /// Unlisted images survive, and the count reflects parts stripped.
    #[test]
    fn test_strip_images_by_url_strips_only_listed_urls() {
        let listed: Arc<str> = "data:image/png;base64,aaa".into();
        let mut user = ConversationItem::user("look");
        user.add_image(listed.to_string());
        user.add_image("data:image/png;base64,unlisted".to_string());
        let mut items = vec![
            user,
            ConversationItem::tool_result_with_images(
                "call_1",
                "read photo.png",
                vec![
                    ContentPart::Image {
                        url: listed.clone(),
                    },
                    ContentPart::Image {
                        url: "data:image/png;base64,unlisted".into(),
                    },
                ],
            ),
        ];

        assert_eq!(strip_images_by_url(&mut items, &[listed]), 2);

        // The whole safety case for persisting via `replace_history`: an in-place strip never changes item count or ordering
        assert_eq!(items.len(), 2, "strip must never add or remove items");

        let Some(ConversationItem::User(u)) = items.first() else {
            panic!("expected User: {items:?}");
        };
        assert!(
            u.content.iter().any(|p| matches!(
                p,
                ContentPart::Text { text } if text.as_ref() == IMAGE_STRIP_PLACEHOLDER
            )),
            "listed user image must be replaced by the strip placeholder: {:?}",
            u.content
        );
        let user_image_urls: Vec<_> = u
            .content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Image { url } => Some(url.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(
            user_image_urls,
            ["data:image/png;base64,unlisted"],
            "listed user image replaced, unlisted survives"
        );
        let Some(ConversationItem::ToolResult(t)) = items.get(1) else {
            panic!("expected ToolResult: {items:?}");
        };
        assert!(
            matches!(t.images.as_slice(), [ContentPart::Image { url }] if url.contains("unlisted")),
            "listed tool image removed, unlisted survives: {:?}",
            t.images
        );
    }

    #[test]
    fn test_tool_result_with_images_serde_round_trip() {
        let item = ConversationItem::tool_result_with_images(
            "call_1",
            "Read image file: photo.png",
            vec![ContentPart::Image {
                url: "data:image/png;base64,iVBOR".into(),
            }],
        );
        let json = serde_json::to_string(&item).expect("serialize");
        let back: ConversationItem = serde_json::from_str(&json).expect("deserialize");

        if let ConversationItem::ToolResult(t) = &back {
            assert_eq!(t.images.len(), 1);
            assert!(
                matches!(t.images.first(), Some(ContentPart::Image { url }) if url.contains("iVBOR"))
            );
        } else {
            panic!("Expected ToolResult");
        }
    }

    #[test]
    fn test_tool_result_without_images_serde_omits_field() {
        let item = ConversationItem::tool_result("call_1", "just text");
        let json = serde_json::to_string(&item).expect("serialize");
        assert!(
            !json.contains("images"),
            "empty images should be omitted: {json}"
        );

        let back: ConversationItem = serde_json::from_str(&json).expect("deserialize");
        if let ConversationItem::ToolResult(t) = &back {
            assert!(t.images.is_empty());
        } else {
            panic!("Expected ToolResult");
        }
    }

    // ── SyntheticReason tests ─────────────────────────────────────────────────

    /// Historical `doom_loop_warning` tags deserialize as Unknown after removal.
    #[test]
    fn historical_doom_loop_warning_deserializes_as_unknown() {
        let json = serde_json::json!({
            "type": "user",
            "content": [{"type": "text", "text": "legacy"}],
            "synthetic_reason": "doom_loop_warning"
        });
        let item: ConversationItem = serde_json::from_value(json).expect("deserialize");
        if let ConversationItem::User(u) = item {
            assert_eq!(SyntheticReason::Unknown, u.synthetic_reason);
        } else {
            panic!("expected User variant");
        }
    }

    #[test]
    fn working_directory_switch_round_trips_generation() {
        let item = ConversationItem::working_directory_switch("moved", 7);
        let json = serde_json::to_value(&item).expect("serialize");
        assert_eq!(
            json.get("synthetic_reason").and_then(|v| v.as_str()),
            Some("working_directory_switch")
        );
        assert_eq!(json.get("cwd_generation"), Some(&serde_json::json!(7)));
        let back: ConversationItem = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back.working_directory_switch_generation(), Some(7));
    }

    #[test]
    fn legacy_user_defaults_cwd_generation_to_none() {
        let item: ConversationItem = serde_json::from_value(serde_json::json!({
            "type": "user",
            "content": [{"type": "text", "text": "hello"}],
            "synthetic_reason": "system_reminder"
        }))
        .expect("deserialize legacy user");
        let ConversationItem::User(user) = item else {
            panic!("expected user");
        };
        assert!(user.cwd_generation.is_none());
    }

    /// `synthetic_reason` round-trips through JSON.
    /// Old sessions that omit the field entirely deserialize as `Human` (via the serde default); sessions with the field preserve the value.
    #[test]
    fn synthetic_reason_json_roundtrip() {
        // New: has synthetic_reason.
        let item = ConversationItem::system_reminder("test");
        let json = serde_json::to_value(&item).expect("serialize");
        assert_eq!(
            json.get("synthetic_reason"),
            Some(&serde_json::json!("system_reminder")),
            "synthetic_reason must serialize as snake_case string"
        );
        let back: ConversationItem = serde_json::from_value(json).expect("deserialize");
        if let ConversationItem::User(u) = back {
            assert_eq!(SyntheticReason::SystemReminder, u.synthetic_reason);
        } else {
            panic!("expected User variant after round-trip");
        }

        // Old JSONL without the field must deserialize as Human.
        let old_json = serde_json::json!({
            "type": "user",
            "content": [{"type": "text", "text": "hello"}]
        });
        let old: ConversationItem = serde_json::from_value(old_json).expect("deserialize old");
        assert!(
            old.is_human_user_turn(),
            "old sessions without synthetic_reason must deserialize as Human"
        );
    }

    /// Real user messages must NOT serialize the `synthetic_reason` key at all (ensured by `skip_serializing_if = "SyntheticReason::is_human"`).
    #[test]
    fn real_user_message_omits_synthetic_reason_key() {
        let item = ConversationItem::user("hello");
        let json = serde_json::to_value(&item).expect("serialize");
        assert!(
            json.get("synthetic_reason").is_none(),
            "real user messages must not include synthetic_reason in JSON"
        );
    }

    /// `Primary` is the absent state on the wire: the leading prompt writes no key and reads back from none, while a tagged System item round-trips its tag.
    #[test]
    fn system_item_synthetic_reason_serde() {
        let primary = serde_json::json!({"type": "system", "content": "prompt"});
        assert_eq!(
            primary,
            serde_json::to_value(ConversationItem::system("prompt")).unwrap()
        );
        let item: ConversationItem = serde_json::from_value(primary).unwrap();
        assert!(item.is_primary_system_turn());

        let tagged = serde_json::json!({
            "type": "system",
            "content": "reminder",
            "synthetic_reason": "system_reminder"
        });
        let item: ConversationItem = serde_json::from_value(tagged.clone()).unwrap();
        assert!(!item.is_primary_system_turn());
        assert_eq!(tagged, serde_json::to_value(&item).unwrap());
    }

    #[test]
    fn parent_agent_message_alias_deserializes() {
        let payload = serde_json::json!({
            "type": "user",
            "content": [{"type": "text", "text": "agent context"}],
            "synthetic_reason": "parent_agent_message"
        });
        let item: ConversationItem =
            serde_json::from_value(payload).expect("deserialize staged spelling");
        assert!(matches!(
            item,
            ConversationItem::User(UserItem {
                synthetic_reason: SyntheticReason::AgentMessage,
                ..
            })
        ));
    }

    /// Forward-compat regression guard for the `#[serde(other)]` arm.
    /// Payloads from newer clients with an unknown `synthetic_reason` value must deserialize as `SyntheticReason::Unknown` rather than failing.
    #[test]
    fn unknown_synthetic_reason_deserializes_for_forward_compat() {
        let payload = serde_json::json!({
            "type": "user",
            "content": [{"type": "text", "text": "hello"}],
            "synthetic_reason": "some_future_variant"
        });
        let item: ConversationItem =
            serde_json::from_value(payload).expect("deserialize forward-compat payload");
        if let ConversationItem::User(u) = item {
            assert_eq!(SyntheticReason::Unknown, u.synthetic_reason);
            assert!(u.synthetic_reason.starts_prompt_turn());
        } else {
            panic!("expected User variant");
        }
    }

    #[test]
    fn empty_reason_none_when_has_content() {
        let resp = make_response(ConversationItem::assistant("hello"));
        assert!(resp.empty_reason().is_none());
        assert!(!resp.is_empty());
    }

    #[test]
    fn empty_reason_none_when_has_tool_calls() {
        let resp = make_response(ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "tc1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        }]));
        assert!(resp.empty_reason().is_none());
        assert!(!resp.is_empty());
    }

    #[test]
    fn empty_reason_no_visible_content() {
        let resp = make_response(ConversationItem::assistant(""));
        assert_eq!(
            resp.empty_reason(),
            Some(crate::error::EmptyReason::NoVisibleContent)
        );
        assert!(resp.is_empty());
    }

    #[test]
    fn empty_reason_non_assistant_returns_no_visible_content() {
        let resp = make_response(ConversationItem::tool_result("tc1", "result"));
        assert_eq!(
            resp.empty_reason(),
            Some(crate::error::EmptyReason::NoVisibleContent)
        );
    }

    /// A lone client-executed discovery call is meaningful content, so `empty_reason()`
    /// returns `None` (not empty) — the D19 R1 carve-out case that keeps the answer arm
    /// reachable: the call must reach the turn loop, not be resampled as empty.
    #[test]
    fn empty_reason_none_when_has_client_executed_discovery_call() {
        let wire = serde_json::json!({
            "id": "tsc_call_regression",
            "arguments": { "query": "shipping ETA lookup by order ID", "limit": 5 },
            "call_id": "call_regression",
            "execution": "client",
            "status": "completed",
            "type": "tool_search_call"
        });
        let lone_item =
            tool_search::ToolSearchItem::from_wire(wire.clone()).expect("client call parses");
        let lone = make_response(ConversationItem::Discovery { item: lone_item });
        assert!(lone.empty_reason().is_none());
        assert!(!lone.is_empty());
        // The same call beside an empty assistant: still not empty.
        let paired_item = tool_search::ToolSearchItem::from_wire(wire).expect("client call parses");
        let mut mixed = make_response(ConversationItem::assistant(""));
        mixed
            .items
            .insert(0, ConversationItem::Discovery { item: paired_item });
        assert!(mixed.empty_reason().is_none());
        assert!(!mixed.is_empty());
    }

    /// `LengthPolicy::verdict` is the single fail-vs-salvage gate shared by the actor and direct-collect paths; pin every cell.
    #[test]
    fn length_policy_verdict_gate() {
        let length = |item: ConversationItem| {
            let mut r = make_response(item);
            r.stop_reason = Some(StopReason::Length);
            r
        };
        let call = |arguments: &str| ToolCall {
            namespace: None,
            id: "tc1".into(),
            name: "do_thing".into(),
            arguments: arguments.into(),
        };
        let text = length(ConversationItem::assistant("partial"));
        let empty = length(ConversationItem::assistant(""));
        let complete_tools = length(ConversationItem::assistant_tool_calls(vec![call(
            "{\"x\": 1}",
        )]));
        // Zero-arg calls stream empty arguments; downstream normalizes to `{}`.
        let empty_args_tools = length(ConversationItem::assistant_tool_calls(vec![call("")]));
        let truncated_tools = length(ConversationItem::assistant_tool_calls(vec![call(
            "{\"x\": \"trunc",
        )]));
        // One truncated call poisons the batch even when siblings are complete.
        let mixed_tools = length(ConversationItem::assistant_tool_calls(vec![
            call("{\"x\": 1}"),
            call("{\"x\": \"trunc"),
        ]));
        let stop = make_response(ConversationItem::assistant("done"));

        assert_eq!(LengthPolicy::default(), LengthPolicy::CompleteToolCalls);

        assert_eq!(LengthPolicy::Fail.verdict(&text), LengthVerdict::Fail);
        assert_eq!(
            LengthPolicy::Fail.verdict(&complete_tools),
            LengthVerdict::Fail
        );
        assert_eq!(LengthPolicy::Fail.verdict(&stop), LengthVerdict::Pass);

        assert_eq!(
            LengthPolicy::CompleteToolCalls.verdict(&complete_tools),
            LengthVerdict::SalvageToolCalls
        );
        assert_eq!(
            LengthPolicy::CompleteToolCalls.verdict(&empty_args_tools),
            LengthVerdict::SalvageToolCalls
        );
        assert_eq!(
            LengthPolicy::CompleteToolCalls.verdict(&truncated_tools),
            LengthVerdict::Fail
        );
        assert_eq!(
            LengthPolicy::CompleteToolCalls.verdict(&mixed_tools),
            LengthVerdict::Fail
        );
        assert_eq!(
            LengthPolicy::CompleteToolCalls.verdict(&text),
            LengthVerdict::Fail
        );
        assert_eq!(
            LengthPolicy::CompleteToolCalls.verdict(&empty),
            LengthVerdict::Fail
        );
        assert_eq!(
            LengthPolicy::CompleteToolCalls.verdict(&stop),
            LengthVerdict::Pass
        );

        assert_eq!(
            LengthPolicy::CompletePartial.verdict(&text),
            LengthVerdict::Salvage
        );
        assert_eq!(
            LengthPolicy::CompletePartial.verdict(&empty),
            LengthVerdict::Fail
        );
        assert_eq!(
            LengthPolicy::CompletePartial.verdict(&complete_tools),
            LengthVerdict::SalvageToolCalls
        );
        assert_eq!(
            LengthPolicy::CompletePartial.verdict(&truncated_tools),
            LengthVerdict::Fail
        );
        assert_eq!(
            LengthPolicy::CompletePartial.verdict(&stop),
            LengthVerdict::Pass
        );
    }

    /// ST1 (apex-ayl.49 item 1): `ContextWindowExceeded` is a distinct stop class — it is NEVER
    /// length-salvaged. For all three `LengthPolicy`s, a context-full response returns `Pass` (with
    /// completed tools and text-only alike). This is the structural guarantee that the actor gate and
    /// the shell salvage gate both structurally exit on context-full (spec L4286: "Context-window
    /// completion is never retried").
    #[test]
    fn context_window_exceeded_is_not_a_length_stop() {
        let ctx = |item: ConversationItem| {
            let mut r = make_response(item);
            r.stop_reason = Some(StopReason::ContextWindowExceeded);
            r
        };
        let complete_tools = ctx(ConversationItem::assistant_tool_calls(vec![
            ToolCall {
                namespace: None,
                id: "tc1".into(),
                name: "do_thing".into(),
                arguments: "{\"x\": 1}".into(),
            },
        ]));
        let text_only = ctx(ConversationItem::assistant("partial"));

        // Distinct from Length — the whole point of the typed terminal.
        assert_ne!(StopReason::ContextWindowExceeded, StopReason::Length);

        for policy in [
            LengthPolicy::Fail,
            LengthPolicy::CompleteToolCalls,
            LengthPolicy::CompletePartial,
        ] {
            assert_eq!(
                policy.verdict(&complete_tools),
                LengthVerdict::Pass,
                "{policy:?} must Pass a context-full response with tools"
            );
            assert_eq!(
                policy.verdict(&text_only),
                LengthVerdict::Pass,
                "{policy:?} must Pass a context-full text-only response"
            );
        }
    }

    #[test]
    fn stop_reason_as_str_matches_serde() {
        assert_eq!(StopReason::Stop.as_ref(), "stop");
        assert_eq!(StopReason::Length.as_ref(), "length");
        assert_eq!(StopReason::ToolCalls.as_ref(), "tool_calls");
        assert_eq!(StopReason::ContentFilter.as_ref(), "content_filter");
    }

    // `tco_*` reasoning items from parallel backend tool calls round-trip losslessly as N sibling `Reasoning` items. (A prior data-loss bug: `AssistantItem.reasoning` was last-write-wins.); Multi-turn conversations preserve emission order `[Sys, U1, R, BTC*, A1, U2, R, BTC*, A2, ...]` rather than `[Sys, U1, ..., UN, R*, A*]`. (A prior ordering bug defeated the server-side prefix cache.); `conversation_to_chat_messages` folds preceding Reasoning siblings into the next assistant's `reasoning_content`. This is the chat-completions wire path; `patch_reasoning_text_types` injects the `type: "reasoning_text"` discriminator on nested `content[]` items. async-openai's derived Serialize omits it.

    #[test]
    fn multi_tco_reasoning_items_round_trip_as_siblings() {
        let make_reasoning = |suffix: &str, summary: &str, encrypted: Option<&str>| {
            rs::OutputItem::Reasoning(rs::ReasoningItem {
                id: Some(format!("rs_resp123_{suffix}")),
                summary: if summary.is_empty() {
                    vec![]
                } else {
                    vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                        text: summary.to_string(),
                    })]
                },
                content: None,
                encrypted_content: encrypted.map(str::to_owned),
                status: Some(rs::OutputStatus::Completed),
            })
        };
        let make_tco = |suffix: &str| {
            rs::OutputItem::Reasoning(rs::ReasoningItem {
                id: Some(format!("tco_resp123_call-{suffix}")),
                summary: vec![],
                content: None,
                encrypted_content: Some(format!("enc_blob_{suffix}")),
                status: Some(rs::OutputStatus::Completed),
            })
        };
        let make_ws = |suffix: &str, query: &str| {
            rs::OutputItem::WebSearchCall(rs::WebSearchToolCall {
                id: format!("ws_resp123_{suffix}"),
                status: rs::WebSearchCallStatus::Completed,
                action: Some(rs::WebSearchToolCallAction::Search(rs::WebSearchActionSearch {
                    query: Some(query.to_string()),
                    queries: None,
                    sources: Some(vec![]),
                })),
            })
        };

        let response = rs::Response {
            background: None,
            billing: None,
            conversation: None,
            created_at: 0,
            completed_at: None,
            error: None,
            id: "resp123".to_string(),
            incomplete_details: None,
            instructions: None,
            max_output_tokens: None,
            metadata: None,
            model: "grok-build".to_string(),
            object: "response".to_string(),
            output: vec![
                make_reasoning("a", "thinking pre-search", None),
                make_ws("5", "capybara facts"),
                make_ws("6", "wombat habitat"),
                make_tco("5"),
                make_tco("6"),
                make_reasoning("b", "follow-up thinking", None),
                make_ws("7", "platypus venom"),
                make_tco("7"),
            ],
            parallel_tool_calls: None,
            previous_response_id: None,
            prompt: None,
            prompt_cache_key: None,
            prompt_cache_retention: None,
            reasoning: None,
            safety_identifier: None,
            service_tier: None,
            status: rs::Status::Completed,
            temperature: None,
            text: None,
            tool_choice: None,
            tools: None,
            top_logprobs: None,
            top_p: None,
            truncation: None,
            usage: None,
            prompt_cache_options: None,
            prompt_cache_diagnostics: None,
            moderation: None,
        };

        let items = response_to_conversation_items(response).expect("the projection succeeds for this response");

        // Five reasoning siblings: 2 real `rs_*` and 3 encrypted `tco_*`
        let reasoning_ids: Vec<&str> = items
            .iter()
            .filter_map(|i| match i {
                ConversationItem::Reasoning(r) => r.id.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasoning_ids,
            vec![
                "rs_resp123_a",
                "tco_resp123_call-5",
                "tco_resp123_call-6",
                "rs_resp123_b",
                "tco_resp123_call-7",
            ],
            "every reasoning item — including all 3 tco_* — must round-trip in emission order"
        );

        // Exactly one trailing Assistant.
        assert!(matches!(items.last(), Some(ConversationItem::Assistant(_))));

        // Backend tool calls preserved in order.
        let bt_count = items
            .iter()
            .filter(|i| matches!(i, ConversationItem::BackendToolCall(_)))
            .count();
        assert_eq!(bt_count, 3);
    }

    #[test]
    fn conversation_to_chat_messages_folds_reasoning_into_following_assistant() {
        let items = vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(rs::ReasoningItem {
                id: Some("r1".to_string()),
                summary: vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                    text: "thinking step 1".to_string(),
                })],
                content: None,
                encrypted_content: None,
                status: None,
            }
            .into()),
            ConversationItem::Reasoning(rs::ReasoningItem {
                id: Some("r2".to_string()),
                summary: vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                    text: "thinking step 2".to_string(),
                })],
                content: None,
                encrypted_content: None,
                status: None,
            }
            .into()),
            ConversationItem::assistant("answer"),
        ];

        let msgs = conversation_to_chat_messages(items);
        let [user, assistant] = msgs.as_slice() else {
            panic!("expected user + assistant: {msgs:?}");
        };
        assert_eq!(user.role, Role::User);
        assert_eq!(assistant.role, Role::Assistant);
        assert_eq!(assistant.text_content(), "answer");
        assert_eq!(
            assistant.reasoning_content.as_deref(),
            Some("thinking step 1\nthinking step 2"),
            "reasoning text joined and attached to the assistant"
        );
    }

    #[test]
    fn conversation_to_chat_messages_drops_trailing_reasoning() {
        let items = vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(rs::ReasoningItem {
                id: Some("r1".to_string()),
                summary: vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                    text: "abandoned thinking".to_string(),
                })],
                content: None,
                encrypted_content: None,
                status: None,
            }
            .into()),
        ];
        let msgs = conversation_to_chat_messages(items);
        assert_eq!(
            msgs.len(),
            1,
            "trailing reasoning has no assistant to attach to"
        );
        assert_eq!(msgs.first().map(|m| m.role), Some(Role::User));
    }

    #[test]
    fn conversation_to_chat_messages_folds_reasoning_across_backend_tool_call() {
        // The canonical post-tool-call ordering is `[..., Reasoning, BackendToolCall, Assistant]`.
        // The BackendToolCall is emitted as its own synthetic assistant message, but it must NOT drop the pending reasoning
        let items = vec![
            ConversationItem::user("hi"),
            reasoning_sibling("r1", "thinking before search", None),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::WebSearch(rs::WebSearchToolCall {
                    id: "ws_1".to_string(),
                    status: rs::WebSearchCallStatus::Completed,
                    action: Some(rs::WebSearchToolCallAction::Search(rs::WebSearchActionSearch {
                        query: Some("capybaras".to_string()),
                        queries: None,
                        sources: Some(vec![]),
                    })),
                }),
            }),
            ConversationItem::assistant("answer"),
        ];

        let msgs = conversation_to_chat_messages(items);

        let [user, btc, assistant] = msgs.as_slice() else {
            panic!("expected user + synthetic BTC assistant + assistant: {msgs:?}");
        };
        assert_eq!(user.role, Role::User);
        // BackendToolCall becomes a synthetic assistant carrying its summary; it does not itself carry the reasoning
        assert_eq!(btc.role, Role::Assistant);
        assert_eq!(btc.text_content(), "[backend web_search] search: capybaras");
        assert_eq!(
            btc.reasoning_content.as_deref(),
            None,
            "reasoning lands on the real assistant, not the synthetic BTC message"
        );
        // The real assistant turn keeps the reasoning that preceded the backend tool call
        assert_eq!(assistant.role, Role::Assistant);
        assert_eq!(assistant.text_content(), "answer");
        assert_eq!(
            assistant.reasoning_content.as_deref(),
            Some("thinking before search"),
            "reasoning preceding a BackendToolCall folds onto the following \
             assistant rather than being dropped"
        );
    }

    #[test]
    fn conversation_item_to_chat_message_backend_tool_call_is_synthetic_assistant() {
        // A BackendToolCall has no Chat Completions equivalent
        // It is emitted as a synthetic assistant message carrying its human-readable `text_summary()`
        let item = ConversationItem::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::WebSearch(rs::WebSearchToolCall {
                id: "ws_1".to_string(),
                status: rs::WebSearchCallStatus::Completed,
                action: Some(rs::WebSearchToolCallAction::Search(rs::WebSearchActionSearch {
                    query: Some("capybaras".to_string()),
                    queries: None,
                    sources: Some(vec![]),
                })),
            }),
        });

        let msg = conversation_item_to_chat_message(item);

        assert_eq!(msg.role, Role::Assistant);
        assert_eq!(msg.text_content(), "[backend web_search] search: capybaras");
        assert!(
            msg.tool_calls.is_empty(),
            "synthetic assistant carries no tool calls"
        );
        assert_eq!(msg.reasoning_content.as_deref(), None);
    }

    // upgrade_legacy_reasoning: legacy in-memory reconstruction
    // Three legacy on-disk shapes that the on-read upgrader must lift to sibling Reasoning / BackendToolCall items: v1 assistant with `raw_output: Vec<OutputItem>` (backend-search era); v1 assistant with singular `reasoning: ReasoningContent` (earlier grok-build / chat-completions written as v1); v0 `ChatRequestMessage` with top-level `reasoning_content`.
    // Idempotent (current-format rows produce zero siblings); verified by `upgrade_is_idempotent_on_post_pr_rows`

    #[test]
    fn upgrade_legacy_reasoning_singular_grok_build_shape() {
        // Synthetic fixture with truncated text and an encrypted stub for readability
        // The assistant row carries `reasoning: { text, encrypted, id }` inline, the earlier shape
        let raw = serde_json::json!({
            "type": "assistant",
            "content": "Web search results for cats and dogs...",
            "reasoning": {
                "text": "The web search results for cats and dogs are mostly about",
                "encrypted": "bIfXFNBiP8EI8F7pkKC1tgbYjvVuIctMAlCUGMii",
                "id": "rs_00000000-0000-4000-8000-000000000001"
            },
            "model_id": "grok-build",
            "model_fingerprint": "fp_test000000000001"
        });
        let mut seen = std::collections::HashSet::new();
        let siblings = upgrade_legacy_reasoning(&raw, &mut seen);
        assert_eq!(siblings.len(), 1, "exactly one sibling Reasoning emitted");
        let Some(ConversationItem::Reasoning(r)) = siblings.first() else {
            panic!("expected Reasoning sibling, got {siblings:?}");
        };
        assert_eq!(r.id.as_deref(), Some("rs_00000000-0000-4000-8000-000000000001"));
        let [rs::SummaryPart::SummaryText(s)] = r.summary.as_slice() else {
            panic!("expected one summary text: {:?}", r.summary);
        };
        assert_eq!(
            s.text,
            "The web search results for cats and dogs are mostly about"
        );
        assert_eq!(
            r.encrypted_content.as_deref(),
            Some("bIfXFNBiP8EI8F7pkKC1tgbYjvVuIctMAlCUGMii")
        );
    }

    #[test]
    fn upgrade_legacy_reasoning_raw_output_expands_parallel_tco_blobs() {
        // Backend-search-era shape: raw_output preserves the full ordered Vec<OutputItem>
        // The N parallel `tco_*` reasoning items round-trip as N sibling Reasoning items
        let raw = serde_json::json!({
            "type": "assistant",
            "content": "I searched two things in parallel.",
            "tool_calls": [],
            "raw_output": [
                {"type":"reasoning","id":"tco_1","summary":[],"encrypted_content":"enc1"},
                {"type":"web_search_call","id":"ws_1","status":"completed",
                 "action":{"type":"search","query":"q1","sources":[]}},
                {"type":"reasoning","id":"tco_2","summary":[],"encrypted_content":"enc2"},
                {"type":"web_search_call","id":"ws_2","status":"completed",
                 "action":{"type":"search","query":"q2","sources":[]}},
                {"type":"reasoning","id":"rs_main",
                 "summary":[{"type":"summary_text","text":"final synthesis"}]},
                {"type":"message","id":"msg_1","status":"completed","role":"assistant",
                 "content":[{"type":"output_text","text":"I searched two things in parallel.",
                             "annotations":[]}]}
            ]
        });
        let mut seen = std::collections::HashSet::new();
        let siblings = upgrade_legacy_reasoning(&raw, &mut seen);

        // Three Reasoning plus two BackendToolCall items: five siblings
        // Message and FunctionCall (none here) are NOT emitted as siblings.
        assert_eq!(siblings.len(), 5);

        let reasoning_ids: Vec<&str> = siblings
            .iter()
            .filter_map(|s| match s {
                ConversationItem::Reasoning(r) => r.id.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(
            reasoning_ids,
            vec!["tco_1", "tco_2", "rs_main"],
            "all three reasoning items recovered in emission order — duplicate recovery is \
             structurally impossible here"
        );

        let btc_ids: Vec<&str> = siblings
            .iter()
            .filter_map(|s| match s {
                ConversationItem::BackendToolCall(b) => Some(b.id()),
                _ => None,
            })
            .collect();
        assert_eq!(btc_ids, vec!["ws_1", "ws_2"]);

        // Both web-search ids registered for downstream dedup.
        assert!(seen.contains("ws_1"));
        assert!(seen.contains("ws_2"));
    }

    #[test]
    fn upgrade_legacy_reasoning_dedupes_backend_tool_calls_seen_as_siblings() {
        // BackendToolCall was already a sibling in legacy rows
        // The same call can appear *both* as its own JSONL row *and* inside the following assistant's raw_output
        // The upgrader must not emit a duplicate
        let mut seen = std::collections::HashSet::new();
        seen.insert("ws_already_a_sibling".to_string());

        let raw = serde_json::json!({
            "type": "assistant",
            "content": "",
            "raw_output": [
                {"type":"web_search_call","id":"ws_already_a_sibling","status":"completed",
                 "action":{"type":"search","query":"x","sources":[]}},
                {"type":"web_search_call","id":"ws_new","status":"completed",
                 "action":{"type":"search","query":"y","sources":[]}}
            ]
        });
        let siblings = upgrade_legacy_reasoning(&raw, &mut seen);
        let btc_ids: Vec<&str> = siblings
            .iter()
            .filter_map(|s| match s {
                ConversationItem::BackendToolCall(b) => Some(b.id()),
                _ => None,
            })
            .collect();
        assert_eq!(
            btc_ids,
            vec!["ws_new"],
            "the already-sibling call is skipped; only the new one is emitted"
        );
    }

    #[test]
    fn upgrade_is_idempotent_on_post_pr_rows() {
        // Current-format assistant has neither `reasoning` nor `raw_output`; the upgrader must produce zero siblings
        // Re-running the load path then doesn't accumulate duplicates
        let raw = serde_json::json!({
            "type": "assistant",
            "content": "answer",
            "model_id": "grok-build"
        });
        let mut seen = std::collections::HashSet::new();
        assert!(upgrade_legacy_reasoning(&raw, &mut seen).is_empty());

        // Standalone sibling rows are also no-ops.
        let r = serde_json::json!({"type":"reasoning","id":"rs_1","summary":[]});
        assert!(upgrade_legacy_reasoning(&r, &mut seen).is_empty());

        let u = serde_json::json!({"type":"user","content":[{"type":"text","text":"hi"}]});
        assert!(upgrade_legacy_reasoning(&u, &mut seen).is_empty());

        let s = serde_json::json!({"type":"system","content":"prompt"});
        assert!(upgrade_legacy_reasoning(&s, &mut seen).is_empty());
    }

    #[test]
    fn upgrade_skips_assistant_with_empty_reasoning() {
        // Assistant with `reasoning: {}` (no text / encrypted / id): no sibling is emitted; there's nothing to preserve
        let raw = serde_json::json!({
            "type": "assistant",
            "content": "answer",
            "reasoning": {}
        });
        let mut seen = std::collections::HashSet::new();
        assert!(upgrade_legacy_reasoning(&raw, &mut seen).is_empty());
    }

    /// INVARIANT: prefix stability across turns without reasoning.
    /// Context and instructions must be prefixed once and consistently across requests.
    #[test]
    fn prefix_stable_across_turns_no_reasoning() {
        let turn1_items = vec![
            ConversationItem::system("You are a helpful assistant."),
            ConversationItem::user("Hello"),
        ];
        let req1 = ConversationRequest::from_items(turn1_items.clone());

        let mut turn2_items = turn1_items.clone();
        turn2_items.push(ConversationItem::assistant("Hi there!"));
        turn2_items.push(ConversationItem::user("How are you?"));
        let req2 = ConversationRequest::from_items(turn2_items.clone());

        assert_prefix_stable(&req1, &req2);

        let mut turn3_items = turn2_items.clone();
        turn3_items.push(ConversationItem::assistant("I'm well!"));
        turn3_items.push(ConversationItem::tool_result("tc1", "x"));
        turn3_items.push(ConversationItem::user("Great"));
        let req3 = ConversationRequest::from_items(turn3_items);

        assert_prefix_stable(&req2, &req3);
    }

    /// Prefix stability when turns carry Reasoning siblings with encrypted_content.
    /// Encrypted reasoning is the cache-sensitive payload.
    /// Its serialized position must be byte-identical across turns or the server-side prefix cache misses.
    #[test]
    fn prefix_stable_with_reasoning_siblings() {
        let turn1 = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u1"),
        ];
        let req1 = ConversationRequest::from_items(turn1.clone());

        let mut turn2 = turn1.clone();
        turn2.push(reasoning_sibling("r1", "thinking 1", Some("enc1")));
        turn2.push(ConversationItem::assistant("response 1"));
        turn2.push(ConversationItem::user("u2"));
        let req2 = ConversationRequest::from_items(turn2.clone());

        assert_prefix_stable(&req1, &req2);

        let mut turn3 = turn2.clone();
        turn3.push(reasoning_sibling("r2", "thinking 2", Some("enc2")));
        turn3.push(ConversationItem::assistant("response 2"));
        turn3.push(ConversationItem::user("u3"));
        let req3 = ConversationRequest::from_items(turn3);

        assert_prefix_stable(&req2, &req3);
    }

    /// Canary for `serde_json`'s `preserve_order` feature.
    /// Without it, `BTreeMap` is used which alphabetizes keys.
    /// This test serializes once and verifies that a known field ordering matches the struct declaration order (not alphabetical).
    #[test]
    fn serialization_determinism() {
        let req = ConversationRequest::from_items(vec![
            ConversationItem::system("You are a helpful assistant."),
            ConversationItem::user("Hello, how are you?"),
            reasoning_sibling("r1", "think", Some("enc")),
            ConversationItem::assistant("I'm well!"),
            ConversationItem::user("Tell me more."),
        ]);

        // Deterministic: the same input gives the same bytes
        let body1 = serde_json::to_string(&input_items_json(&req)).unwrap();
        let body2 = serde_json::to_string(&input_items_json(&req)).unwrap();
        assert_eq!(body1, body2, "repeated serialization must be identical");

        // Insertion-order preservation for an EasyInputMessage with serde tag = "type" (renamed to snake_case)
        // The wire JSON must emit `type` before `role` before `content`
        // With BTreeMap (no preserve_order) these would be alphabetized to content, role, type
        let input = input_items_json(&req);
        let Some(first_item) = input.first() else {
            panic!("expected input item: {input:?}");
        };
        let first_item_str = serde_json::to_string(first_item).unwrap();
        let type_pos = first_item_str
            .find("\"type\"")
            .expect("type field must exist");
        let role_pos = first_item_str
            .find("\"role\"")
            .expect("role field must exist");
        let content_pos = first_item_str
            .find("\"content\"")
            .expect("content field must exist");
        assert!(
            type_pos < role_pos && role_pos < content_pos,
            "preserve_order must maintain struct declaration order \
             (type < role < content), got type@{type_pos} role@{role_pos} \
             content@{content_pos}. Is `preserve_order` enabled in Cargo.toml?"
        );
    }

    /// Reasoning sibling WITHOUT `encrypted_content` (e.g. synthesized from Chat Completions plaintext `reasoning_content`) still round-trips inline.
    /// There is no "fast path" or "slow path", just typed serialization.
    #[test]
    fn reasoning_without_encrypted_content_round_trips_inline() {
        let req = ConversationRequest::from_items(vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u1"),
            reasoning_sibling("r1", "I think about this...", None),
            ConversationItem::assistant("response text"),
        ]);

        let input = input_items_json(&req);
        let summary = summarise_input(&input);

        assert_eq!(summary.len(), 4);
        assert_eq!(summary.get(2).map(String::as_str), Some("reasoning:r1"));

        // Encrypted content absent on the wire.
        let enc = input.get(2).and_then(|v| v.get("encrypted_content"));
        assert!(enc.is_none() || enc.and_then(|v| v.as_str()).is_none());

        // The legacy placeholder sentinel must not appear
        let body_str = serde_json::to_string(&input).unwrap();
        assert!(!body_str.contains("__RAW_OUTPUT_PLACEHOLDER_"));
    }

    // ========================================================================
    // Codex remote compaction v2 — opaque carrier + wire replay
    // ========================================================================

    /// Provenance: open-grok@240c99c9 xai-grok-sampling-types/src/conversation.rs:14088 :: codex_compact_output_is_preserved_as_ordered_raw_input (adapted)
    #[test]
    fn codex_compact_output_is_preserved_as_ordered_raw_input() {
        let output = vec![
            serde_json::json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "keep this"}]
            }),
            serde_json::json!({
                "type": "compaction",
                "encrypted_content": format!(
                    "opaque-server-summary{}",
                    "x".repeat(2_000)
                )
            }),
        ];
        let items = codex_compact_output_to_conversation_items(output.clone()).unwrap();
        let request = ConversationRequest::from_items(items);
        assert_eq!(
            request.items[0].role(),
            Role::User,
            "a cross-provider fallback must preserve retained message roles"
        );
        let safe_placeholders = input_items_json(&request);
        assert_eq!(safe_placeholders[0]["role"], "user");
        assert!(
            !serde_json::to_string(&safe_placeholders)
                .unwrap()
                .contains("opaque-server-summary"),
            "typed fallback input must never expose encrypted compact JSON"
        );
        let replacements = request.raw_responses_input_replacements(ResponsesReplayDialect::Codex);
        assert_eq!(replacements.len(), 2);
        assert_eq!(replacements[0].input_item_index, 0);
        assert_eq!(replacements[0].value, output[0]);
        assert_eq!(replacements[1].input_item_index, 1);
        assert_eq!(replacements[1].value, output[1]);

        let ConversationItem::BackendToolCall(compaction) = &request.items[1] else {
            panic!("compact item should use the invisible provider-item carrier");
        };
        assert_eq!(compaction.text_summary(), "[OpenAI compacted context]");
        assert!(!compaction.text_summary().contains("opaque-server-summary"));
        assert!(
            compaction.estimated_content_len() > compaction.text_summary().len(),
            "context accounting must include the hidden encrypted payload"
        );
    }

    /// Provenance: open-grok@240c99c9 xai-grok-sampling-types/src/conversation.rs:14137 :: typed_compaction_output_replays_without_fabricated_provider_id (verbatim)
    #[test]
    fn typed_compaction_output_replays_without_fabricated_provider_id() {
        let response = rs::Response {
            background: None,
            billing: None,
            conversation: None,
            created_at: 0,
            completed_at: None,
            error: None,
            id: "resp_compact".into(),
            incomplete_details: None,
            instructions: None,
            max_output_tokens: None,
            metadata: None,
            model: "gpt-5.6-sol".into(),
            object: "response".into(),
            output: vec![rs::OutputItem::Compaction(rs::CompactionBody {
                id: String::new(),
                encrypted_content: "opaque-v2-summary".into(),
                created_by: Some("server".into()),
            })],
            parallel_tool_calls: None,
            previous_response_id: None,
            prompt: None,
            prompt_cache_key: None,
            prompt_cache_retention: None,
            reasoning: None,
            safety_identifier: None,
            service_tier: None,
            status: rs::Status::Completed,
            temperature: None,
            text: None,
            tool_choice: None,
            tools: None,
            top_logprobs: None,
            top_p: None,
            truncation: None,
            usage: None,
            prompt_cache_options: None,
            prompt_cache_diagnostics: None,
            moderation: None,
        };

        let items = response_to_conversation_items(response).expect("the projection succeeds for this response");
        let ConversationItem::BackendToolCall(compaction) = &items[0] else {
            panic!("compaction output must remain a raw provider item");
        };
        let BackendToolKind::CodexRawInput(raw) = &compaction.kind else {
            panic!("compaction output must remain a Codex raw input");
        };
        assert_eq!(raw.raw["type"], "compaction");
        assert_eq!(raw.raw["encrypted_content"], "opaque-v2-summary");
        assert_eq!(raw.raw["created_by"], "server");
        assert!(raw.raw.get("id").is_none());

        let request = ConversationRequest::from_items(items);
        let replay = request.raw_responses_input_replacements(ResponsesReplayDialect::Codex);
        assert_eq!(replay.len(), 1);
        assert!(replay[0].value.get("id").is_none());
    }

    /// A decoded compaction output item stores `created_by` (`CompactionBody`
    /// has the field) and must omit it from the Codex replay splice.
    /// `CompactionSummaryItemParam` has no `created_by`, and first-party
    /// returns 400 `unknown_parameter` when a replayed compaction item
    /// carries it. Upstream codex's `Compaction` variant never emits the
    /// field. Storage keeps the decoded copy.
    #[test]
    fn typed_compaction_output_replays_without_created_by() {
        let response = rs::Response {
            background: None,
            billing: None,
            conversation: None,
            created_at: 0,
            completed_at: None,
            error: None,
            id: "resp_compact".into(),
            incomplete_details: None,
            instructions: None,
            max_output_tokens: None,
            metadata: None,
            model: "gpt-5.6-sol".into(),
            object: "response".into(),
            output: vec![rs::OutputItem::Compaction(rs::CompactionBody {
                id: String::new(),
                encrypted_content: "opaque-v2-summary".into(),
                created_by: Some("server".into()),
            })],
            parallel_tool_calls: None,
            previous_response_id: None,
            prompt: None,
            prompt_cache_key: None,
            prompt_cache_retention: None,
            reasoning: None,
            safety_identifier: None,
            service_tier: None,
            status: rs::Status::Completed,
            temperature: None,
            text: None,
            tool_choice: None,
            tools: None,
            top_logprobs: None,
            top_p: None,
            truncation: None,
            usage: None,
            prompt_cache_options: None,
            prompt_cache_diagnostics: None,
            moderation: None,
        };

        let items = response_to_conversation_items(response).expect("the projection succeeds for this response");
        let ConversationItem::BackendToolCall(compaction) = &items[0] else {
            panic!("compaction output must remain a raw provider item");
        };
        let BackendToolKind::CodexRawInput(raw) = &compaction.kind else {
            panic!("compaction output must remain a Codex raw input");
        };
        assert_eq!(raw.raw["type"], "compaction");
        assert_eq!(raw.raw["encrypted_content"], "opaque-v2-summary");
        assert_eq!(raw.raw["created_by"], "server");

        let request = ConversationRequest::from_items(items);
        let replay = request.raw_responses_input_replacements(ResponsesReplayDialect::Codex);
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].value["type"], "compaction");
        assert_eq!(replay[0].value["encrypted_content"], "opaque-v2-summary");
        assert!(
            replay[0].value.get("created_by").is_none(),
            "codex replay of a compaction item must omit created_by, got {}",
            replay[0].value
        );

        let ConversationItem::BackendToolCall(stored) = &request.items[0] else {
            panic!("stored compaction must remain a raw provider item");
        };
        let BackendToolKind::CodexRawInput(stored_raw) = &stored.kind else {
            panic!("stored compaction must remain a Codex raw input");
        };
        assert_eq!(
            stored_raw.raw["created_by"], "server",
            "storage keeps the decoded created_by"
        );
    }

    /// A non-compaction `CodexRawInput` keeps `created_by` on Codex replay.
    /// The compaction strip is type-gated (`type == "compaction"`). Removing
    /// that gate would strip this key too.
    ///
    /// The only request splice of `CodexRawInput.raw` is
    /// [`ConversationRequest::raw_responses_input_replacements`]. Remote
    /// `/responses/compact` builds its body through that function
    /// (`client.rs` `codex_compaction_request_body`). `repair_output_item`
    /// only fills a missing compaction `id` on response items.
    /// `install_codex_remote_compacted_history` reads `raw.raw` `type` to set
    /// `cross_provider_fallback` and does not encode a request. No second
    /// encode path, so the compaction strip itself is unchanged.
    #[test]
    fn non_compaction_codex_raw_input_keeps_created_by() {
        let raw = serde_json::json!({
            "type": "message",
            "role": "user",
            "content": "kept",
            "created_by": "server"
        });
        let item = ConversationItem::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                id: "raw_message_0".to_string(),
                raw: raw.clone(),
                cross_provider_fallback: None,
                mint_tag: None,
            }),
        });
        let request = ConversationRequest::from_items(vec![item]);
        let replay = request.raw_responses_input_replacements(ResponsesReplayDialect::Codex);
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].value, raw);
        assert_eq!(replay[0].value["created_by"], "server");
        let ConversationItem::BackendToolCall(stored) = &request.items[0] else {
            panic!("stored raw item");
        };
        let BackendToolKind::CodexRawInput(stored_raw) = &stored.kind else {
            panic!("stored codex raw");
        };
        assert_eq!(stored_raw.raw["created_by"], "server");
    }

    /// Provenance: open-grok@240c99c9 xai-grok-sampling-types/src/conversation.rs:14195 :: codex_raw_replacement_indexes_follow_flattened_assistant_items (verbatim)
    #[test]
    fn codex_raw_replacement_indexes_follow_flattened_assistant_items() {
        let assistant = ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: Arc::<str>::from("call_1"),
            name: "exec".to_owned(),
            arguments: Arc::<str>::from("{}"),
        }]);
        let raw = serde_json::json!({
            "type": "compaction",
            "encrypted_content": "opaque"
        });
        let compact = codex_compact_output_to_conversation_items(vec![raw.clone()])
            .unwrap()
            .remove(0);
        let request = ConversationRequest::from_items(vec![
            ConversationItem::assistant("visible"),
            assistant,
            compact,
        ]);
        let replacements = request.raw_responses_input_replacements(ResponsesReplayDialect::Codex);
        // One assistant message + one function call precede the raw item.
        assert_eq!(replacements[0].input_item_index, 2);
        assert_eq!(replacements[0].value, raw);
    }

    /// Provenance: open-grok@240c99c9 xai-grok-sampling-types/src/conversation.rs:14363 :: codex_compact_output_filters_transient_and_stale_items (verbatim)
    #[test]
    fn codex_compact_output_filters_transient_and_stale_items() {
        let compaction = serde_json::json!({
            "type": "compaction",
            "encrypted_content": "opaque"
        });
        let items = codex_compact_output_to_conversation_items(vec![
            serde_json::json!({
                "type": "message",
                "role": "developer",
                "content": [{"type": "input_text", "text": "stale instructions"}]
            }),
            serde_json::json!({"type": "reasoning", "encrypted_content": "transient"}),
            serde_json::json!({"type": "function_call", "call_id": "orphan"}),
            compaction.clone(),
        ])
        .unwrap();
        let replacements = ConversationRequest::from_items(items).raw_responses_input_replacements(ResponsesReplayDialect::Codex);
        assert_eq!(replacements.len(), 1);
        assert_eq!(replacements[0].value, compaction);
    }

    /// Provenance: open-grok@240c99c9 xai-grok-sampling-types/src/conversation.rs:14385 :: codex_compaction_persists_safe_cross_provider_fallback (verbatim)
    #[test]
    fn codex_compaction_persists_safe_cross_provider_fallback() {
        let fallback = codex_cross_provider_fallback(
            &[
                ConversationItem::system("do not copy base policy"),
                ConversationItem::user("older request"),
                ConversationItem::assistant("older response"),
                ConversationItem::user("latest request"),
            ],
            220,
        );
        assert!(fallback.contains("latest request"));
        assert!(!fallback.contains("do not copy base policy"));
        assert!(fallback.chars().count() <= 220);

        let raw = serde_json::json!({
            "type": "compaction",
            "encrypted_content": "opaque-server-summary"
        });
        let mut item = codex_compact_output_to_conversation_items(vec![raw.clone()])
            .unwrap()
            .remove(0);
        let ConversationItem::BackendToolCall(compaction) = &mut item else {
            panic!("compact item should use the provider-item carrier");
        };
        let BackendToolKind::CodexRawInput(compaction) = &mut compaction.kind else {
            panic!("expected Codex raw input");
        };
        compaction.cross_provider_fallback = Some(fallback.clone());

        let persisted = serde_json::to_value(&item).unwrap();
        let restored: ConversationItem = serde_json::from_value(persisted).unwrap();
        let request = ConversationRequest::from_items(vec![restored]);
        let safe_input = input_items_json(&request);
        assert!(safe_input[0].to_string().contains("latest request"));
        assert!(!safe_input[0].to_string().contains("opaque-server-summary"));
        assert_eq!(request.raw_responses_input_replacements(ResponsesReplayDialect::Codex)[0].value, raw);
    }

    /// Provenance: hyper-grok-build@45e984f3 packages/ai/xai-grok-sampling-types/src/conversation.rs:4734 :: codex_compaction_item_persists_and_replays_only_on_its_route (adapted)
    ///
    /// The HY test pins "replays only on its route" via its typed
    /// `ReasoningModelIdentity` route key. The worktree has no route identity:
    /// the route IS the wire dialect, so the adapted contract is
    /// (1) the carrier persists byte-for-byte through serde,
    /// (2) a Codex-dialect request splices the exact raw item (an idless raw
    ///     stays idless — no fabricated provider id),
    /// (3) a non-Codex request gets the bounded typed placeholder, never the
    ///     opaque JSON, and no raw splice exists for that route at all.
    #[test]
    fn codex_compaction_item_persists_and_replays_only_on_its_route() {
        let raw = serde_json::json!({
            "type": "compaction",
            "encrypted_content": "opaque-state"
        });
        let item = ConversationItem::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                id: "codex_compact_0_compaction".to_string(),
                raw: raw.clone(),
                cross_provider_fallback: Some("recent transcript".to_string()),
                mint_tag: None,
            }),
        });
        let restored: ConversationItem =
            serde_json::from_str(&serde_json::to_string(&item).unwrap()).unwrap();
        let request = ConversationRequest::from_items(vec![restored]);

        // Same route (Codex dialect): exact ordered raw replay, id intact.
        let replay = request.raw_responses_input_replacements(ResponsesReplayDialect::Codex);
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].value, raw);
        assert_eq!(
            replay[0].value["encrypted_content"], "opaque-state",
            "the codex route must receive the exact opaque item"
        );

        // Switched route (non-Codex): typed placeholder only, no splice.
        let placeholders = input_items_json(&request);
        assert_eq!(placeholders.len(), 1);
        assert_eq!(placeholders[0]["type"], "message");
        assert!(
            placeholders[0].to_string().contains("recent transcript"),
            "the cross-provider placeholder carries the retained transcript summary"
        );
        assert!(
            !placeholders[0].to_string().contains("opaque-state"),
            "the foreign route must never see the encrypted provider payload"
        );
    }

    // apex-ayl.76 (XSEARCH-REPLAY-DIALECT): on the Codex wire dialect, xAI
    // provider-native search history must replay as the bounded
    // provider-neutral placeholder — never the raw carrier, never the query
    // payload. Provenance: open-grok@049664b5 conversation.rs:14333-14364
    // (`codex_x_search_history_replays_as_bounded_provider_neutral_context`).
    // RED stage A: runtime red — the current projection emits the raw
    // CustomToolCall carrier (wires as `custom_tool_call`, undeclared).
    #[test]
    fn xsearch76_codex_dialect_keeps_bounded_summary_and_never_leaks() {
        let call: rs::CustomToolCall =
            serde_json::from_str(include_str!(
                "conversation/fixtures/xsearch_replay/carrier_xs_123.json"
            ))
            .unwrap();
        let request = ConversationRequest::from_items(vec![
            ConversationItem::assistant("visible answer based on earlier search"),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::XSearch(call),
            }),
        ]);
        let input = input_items_json(&request);
        let replayed = &input[1];
        assert_eq!(replayed["type"], "message");
        assert_eq!(replayed["role"], "assistant");
        assert!(
            replayed["content"].as_str().unwrap().chars().count() < 128,
            "cross-provider search context must remain bounded: {replayed:?}"
        );
        let wire = serde_json::to_string(&input).unwrap();
        for leak in [
            "custom_tool_call",
            "x_search",
            "xs_123",
            "Open Grok",
        ] {
            assert!(
                !wire.contains(leak),
                "Codex Responses input leaked {leak:?}: {wire}"
            );
        }
    }

    // apex-ayl.76 (XSEARCH-REPLAY-DIALECT): donor-parity triad for the
    // dialect-keyed provider-native history restore.
    // Provenance: open-grok@049664b5 conversation.rs:14224-14364 (triad) +
    // :2162-2186 (PROVIDER_NATIVE_SEARCH_REPLAY_SUMMARY +
    // x_search_call_wire_value). RED stage B: compile red —
    // `raw_responses_input_replacements(ResponsesReplayDialect)` does not
    // exist yet (today: `raw_codex_input_replacements()`, no dialect, no xAI
    // arm — the donor gap this bead closes).
    #[test]
    fn xsearch76_xai_dialect_splices_native_x_search_call_replay() {
        let call: rs::CustomToolCall =
            serde_json::from_str(include_str!(
                "conversation/fixtures/xsearch_replay/carrier_xs_123.json"
            ))
            .unwrap();
        let request = ConversationRequest::from_items(vec![
            ConversationItem::assistant("visible answer from the earlier search"),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::XSearch(call),
            }),
        ]);

        let replacements =
            request.raw_responses_input_replacements(ResponsesReplayDialect::Xai);
        assert_eq!(
            replacements.len(),
            1,
            "the xAI dialect restores its provider-native search item"
        );
        assert_eq!(replacements[0].input_item_index, 1);
        let golden: serde_json::Value = serde_json::from_str(include_str!(
            "conversation/fixtures/xsearch_replay/wire_x_search_call_golden.json"
        ))
        .unwrap();
        assert_eq!(
            replacements[0].value, golden,
            "donor-parity x_search_call wire value (byte-pinned)"
        );
        assert_eq!(golden["type"], "x_search_call");
        assert_eq!(golden["status"], "completed");
        assert_eq!(golden["action"]["query"], "Open Grok");

        // Body level: the flattened placeholder slot is spliced exactly, as
        // the client's patch_raw_input_replacements does post-serialization.
        let input = input_items_json(&request);
        let mut spliced = input;
        for r in &replacements {
            spliced[r.input_item_index] = r.value.clone();
        }
        assert_eq!(spliced[1], golden);

        // Acceptance: xAI provider-native search history never crosses to
        // the Codex dialect (no splice there — the placeholder stays).
        assert!(
            request
                .raw_responses_input_replacements(ResponsesReplayDialect::Codex)
                .is_empty(),
            "xAI provider-native search history must never cross to Codex"
        );
    }

    #[test]
    fn xsearch76_other_dialects_fail_closed_no_provider_native_replay() {
        let call: rs::CustomToolCall =
            serde_json::from_str(include_str!(
                "conversation/fixtures/xsearch_replay/carrier_xs_123.json"
            ))
            .unwrap();
        let codex_raw = serde_json::json!({
            "type": "compaction",
            "encrypted_content": "opaque-codex-history"
        });
        let request = ConversationRequest::from_items(vec![
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::XSearch(call),
            }),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                    id: "codex76".to_string(),
                    raw: codex_raw,
                    cross_provider_fallback: None,
                    mint_tag: None,
                }),
            }),
        ]);

        // xAI dialect: only the x_search splice — the Codex opaque item
        // never crosses to xAI.
        let xai = request.raw_responses_input_replacements(ResponsesReplayDialect::Xai);
        assert_eq!(xai.len(), 1, "Xai must select only its native item");
        assert_eq!(xai[0].input_item_index, 0);
        assert_eq!(xai[0].value["type"], "x_search_call");

        // Codex dialect: only the CodexRawInput splice — no x_search splice.
        let codex =
            request.raw_responses_input_replacements(ResponsesReplayDialect::Codex);
        assert_eq!(codex.len(), 1, "Codex must select only its native item");
        assert_eq!(codex[0].input_item_index, 1);
        assert_eq!(codex[0].value["type"], "compaction");

        // Other (Strict family) dialects: fail closed — no provider-native
        // splice at all (donor parity: DeepSeek/Meta/OpenAi arms).
        assert!(
            request
                .raw_responses_input_replacements(ResponsesReplayDialect::Other)
                .is_empty(),
            "non-Codex/non-xAI Responses must not replay provider-native history"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // apex-ayl.77 INGRESS-NORMALIZE-1 — WAVE B (compile-RED at RED state).
    // The D1 cut adds `sentinel_web_search_action_json`,
    // `is_sentinel_web_search_action`, and `strip_sentinel_web_search_actions`
    // (donor open-grok 049664b5 conversation.rs:4197-4234, ported 1:1).
    // These tests reference that API and therefore do NOT compile at the RED
    // state — the compile failure IS the recorded RED (house RED-2 pattern,
    // cf. .76 stage B). They must PASS at GREEN.
    // ─────────────────────────────────────────────────────────────────────────

    /// Byte-pin for the typed-boundary sentinel (donor
    /// `sentinel_web_search_action_json`, open-grok 049664b5
    /// conversation.rs:4197-4199): the exact value the sampler fills on
    /// ingress and the request-serialization strip sites remove pre-egress.
    #[test]
    fn ingress77_sentinel_json_value_is_search_empty_query() {
        assert_eq!(
            sentinel_web_search_action_json(),
            serde_json::json!({"type": "search", "query": ""})
        );
    }

    /// Donor-parity strip pin (donor test `strip_sentinel_web_search_actions_removes_only_the_sentinel`,
    /// open-grok 049664b5 conversation.rs:13501): the pre-egress strip
    /// removes the sentinel action from replayed web_search_call input items
    /// and leaves every genuine action and every non-web item untouched —
    /// no sentinel is ever visible on the wire.
    #[test]
    fn ingress77_strip_sentinel_web_search_actions_removes_only_the_sentinel() {
        let mut body = serde_json::json!({
            "input": [
                {
                    "type": "web_search_call",
                    "id": "ws_sentinel",
                    "action": sentinel_web_search_action_json(),
                    "status": "completed"
                },
                {
                    "type": "web_search_call",
                    "id": "ws_real",
                    "action": {"type": "search", "query": "genuine query", "sources": [{"type": "url", "url": "https://example.com"}]},
                    "status": "completed"
                },
                {
                    "type": "web_search_call",
                    "id": "ws_find",
                    "action": {"type": "find", "url": "https://example.com", "pattern": "needle"},
                    "status": "completed"
                },
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });
        strip_sentinel_web_search_actions(&mut body);
        let input = body["input"].as_array().unwrap();
        assert!(
            input[0].get("action").is_none(),
            "the sentinel action must be stripped pre-egress"
        );
        assert_eq!(
            input[1]["action"]["query"], "genuine query",
            "a genuine search action must survive the strip"
        );
        assert_eq!(
            input[2]["action"]["type"], "find",
            "a find action must survive the strip"
        );
        assert_eq!(
            input[3]["content"][0]["text"], "hi",
            "non-web items must be untouched by the strip"
        );
        // The typed classifier must agree with the JSON-level strip decision.
        let sentinel_typed: rs::WebSearchToolCallAction =
            serde_json::from_value(sentinel_web_search_action_json()).unwrap();
        assert!(is_sentinel_web_search_action(&sentinel_typed));
        let real_typed: rs::WebSearchToolCallAction =
            serde_json::from_value(input[1]["action"].clone()).unwrap();
        assert!(!is_sentinel_web_search_action(&real_typed));
    }
}

#[cfg(test)]
mod enc_affinity_mf6_tests {
    //! apex-mf6 (XW-ENC-AFFINITY-1) RED U1 + U4 — pre-cut these compile-fail
    //! (the gate / wrapper / walk are absent); post-cut they are the goldens.

    use super::*;

    fn reasoning_with_ciphertext(mint_tag: Option<&str>) -> ConversationItem {
        ConversationItem::Reasoning(ReasoningItemStore {
            item: rs::ReasoningItem {
                id: Some("encitem_bGl0ZWxsbTp0ZXN0".to_string()),
                summary: vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                    text: "cargo-check summary".to_string(),
                })],
                content: None,
                encrypted_content: Some("litellm_enc:ZXlKbGVI;synth-ciphertext".to_string()),
                status: None,
            },
            mint_tag: mint_tag.map(str::to_owned),
            source_backend: None,
            redacted_thinking: None,
        })
    }

    fn reasoning_no_ciphertext(mint_tag: Option<&str>) -> ConversationItem {
        ConversationItem::Reasoning(ReasoningItemStore {
            item: rs::ReasoningItem {
                id: Some("encitem_none".to_string()),
                summary: vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                    text: "summary only".to_string(),
                })],
                content: None,
                encrypted_content: None,
                status: None,
            },
            mint_tag: mint_tag.map(str::to_owned),
            source_backend: None,
            redacted_thinking: None,
        })
    }

    /// U1 — the gate table: {pin? x mint_tag?} 4 arms, golden per arm
    /// (design §3.2; N-3 exact-string, no case-folding).
    #[test]
    fn enc_gate_table_four_arms_u1() {
        // pin present x mint same pin (exact string) -> RETAIN
        assert_eq!(
            enc_affinity_gate(Some("East US 2"), Some("East US 2")),
            EncAffinityVerdict::Retain
        );
        // pin present x mint absent -> STRIP (unknown mint under a known pin)
        assert_eq!(
            enc_affinity_gate(Some("East US 2"), None),
            EncAffinityVerdict::Strip
        );
        // pin present x mint OTHER tag -> STRIP (exact-string mismatch)
        assert_eq!(
            enc_affinity_gate(Some("East US 2"), Some("Sweden Central")),
            EncAffinityVerdict::Strip
        );
        // N-3: no case-folding — a re-spelled pin degrades to the safe STRIP arm
        assert_eq!(
            enc_affinity_gate(Some("East US 2"), Some("east us 2")),
            EncAffinityVerdict::Strip
        );
        assert_eq!(
            enc_affinity_gate(Some("east us 2"), Some("East US 2")),
            EncAffinityVerdict::Strip
        );
        // pin absent x mint absent -> RETAIN-OPTIMISTIC (the untagged arm)
        assert_eq!(
            enc_affinity_gate(None, None),
            EncAffinityVerdict::RetainOptimistic
        );
        // pin absent x mint present -> STRIP (mint pinned elsewhere, deliberate unpin)
        assert_eq!(
            enc_affinity_gate(None, Some("East US 2")),
            EncAffinityVerdict::Strip
        );
    }

    /// U1 — the retain arms: pin-compatible ciphertext survives the
    /// send-time walk (the pre-cut D-ENC stripped it unconditionally —
    /// this is the behavior the cut restores).
    #[test]
    fn enc_gate_walk_retain_arm_u1() {
        let mut items = vec![
            ConversationItem::user("q"),
            reasoning_with_ciphertext(Some("East US 2")),
        ];
        let (stripped, retained, carriers) =
            apply_enc_affinity_gate(&mut items, Some("East US 2"));
        assert_eq!((stripped, retained, carriers), (0, 1, 0));
        if let ConversationItem::Reasoning(r) = &items[1] {
            assert!(
                r.item.encrypted_content.is_some(),
                "same-pin item must RETAIN its ciphertext"
            );
        } else {
            panic!("reasoning item missing");
        }
        // optimistic arm: untagged mint under an unpinned send also survives
        let mut items = vec![reasoning_with_ciphertext(None)];
        let (stripped, retained, carriers) = apply_enc_affinity_gate(&mut items, None);
        assert_eq!((stripped, retained, carriers), (0, 1, 0));
        if let ConversationItem::Reasoning(r) = &items[0] {
            assert!(r.item.encrypted_content.is_some());
        } else {
            panic!("reasoning item missing");
        }
    }

    /// U1 — the strip arms: known-mismatch ciphertext is removed
    /// field-level (id + summary intact), carriers untouched.
    #[test]
    fn enc_gate_walk_strip_arm_u1() {
        let mut items = vec![reasoning_with_ciphertext(None)];
        let (stripped, retained, carriers) =
            apply_enc_affinity_gate(&mut items, Some("East US 2"));
        assert_eq!((stripped, retained, carriers), (1, 0, 0));
        if let ConversationItem::Reasoning(r) = &items[0] {
            assert!(r.item.encrypted_content.is_none());
            assert_eq!(r.item.id.as_deref(), Some("encitem_bGl0ZWxsbTp0ZXN0"), "id survives the field strip");
            assert_eq!(
                r.summary.first().and_then(|p| match p {
                    rs::SummaryPart::SummaryText(t) => Some(t.text.as_str()),
                    _ => None,
                }),
                Some("cargo-check summary"),
                "summary survives the field strip"
            );
        } else {
            panic!("reasoning item missing");
        }
        // mint pinned elsewhere under an unpinned send -> STRIP
        let mut items = vec![reasoning_with_ciphertext(Some("East US 2"))];
        let (stripped, retained, carriers) = apply_enc_affinity_gate(&mut items, None);
        assert_eq!((stripped, retained, carriers), (1, 0, 0));
        if let ConversationItem::Reasoning(r) = &items[0] {
            assert!(r.item.encrypted_content.is_none());
        } else {
            panic!("reasoning item missing");
        }
    }

    /// U1 — no-ciphertext passthrough: items without encrypted_content are
    /// untouched (counts stay 0) and carriers are RETAIN-ONLY (counted,
    /// never mutated — the gate's STRIP arm never fires for carriers).
    #[test]
    fn enc_gate_walk_passthrough_and_carrier_retain_only_u1() {
        let carrier_raw = serde_json::json!({
            "type": "compaction",
            "encrypted_content": "litellm_enc:ZXlJbGVI;carrier-ciphertext",
        });
        let mut items = vec![
            reasoning_no_ciphertext(Some("East US 2")),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                    id: "codex_compaction_0".to_string(),
                    raw: carrier_raw.clone(),
                    cross_provider_fallback: None,
                    mint_tag: Some("East US 2".to_string()),
                }),
            }),
        ];
        let (stripped, retained, carriers) =
            apply_enc_affinity_gate(&mut items, Some("East US 2"));
        assert_eq!((stripped, retained, carriers), (0, 0, 1));
        // carrier ciphertext must survive even a known-mismatch (no-pin) send
        let mut items = vec![
            reasoning_no_ciphertext(None),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                    id: "codex_compaction_0".to_string(),
                    raw: carrier_raw.clone(),
                    cross_provider_fallback: None,
                    mint_tag: Some("Other Tag".to_string()),
                }),
            }),
        ];
        let (stripped, retained, carriers) = apply_enc_affinity_gate(&mut items, None);
        assert_eq!((stripped, retained, carriers), (0, 0, 1));
        if let ConversationItem::BackendToolCall(b) = &items[1] {
            if let BackendToolKind::CodexRawInput(raw) = &b.kind {
                assert!(
                    raw.raw.get("encrypted_content").is_some(),
                    "carrier ciphertext is RETAIN-ONLY: the gate never mutates it"
                );
            } else {
                panic!("carrier missing");
            }
        } else {
            panic!("carrier item missing");
        }
        // no reasoning item at all: pure passthrough
        let mut items = vec![ConversationItem::user("hello")];
        assert_eq!(apply_enc_affinity_gate(&mut items, Some("East US 2")), (0, 0, 0));
    }

    /// U3 support (store-side half lives in the sampler retry tests): the
    /// D3 bulk strip removes every reasoning ciphertext, excludes carriers,
    /// and is idempotent (the no-loop guard: the second call finds 0).
    #[test]
    fn enc_bulk_strip_carriers_excluded_idempotent_u3() {
        let carrier_raw = serde_json::json!({
            "type": "compaction",
            "encrypted_content": "litellm_enc:ZXlJbGVI;carrier-ciphertext",
        });
        let mut items = vec![
            reasoning_with_ciphertext(Some("East US 2")),
            ConversationItem::user("mid"),
            reasoning_with_ciphertext(None),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                    id: "codex_compaction_0".to_string(),
                    raw: carrier_raw,
                    cross_provider_fallback: None,
                    mint_tag: None,
                }),
            }),
            reasoning_no_ciphertext(Some("East US 2")),
        ];
        assert_eq!(strip_reasoning_encrypted_content(&mut items), 2);
        // carrier untouched
        if let ConversationItem::BackendToolCall(b) = &items[3] {
            if let BackendToolKind::CodexRawInput(raw) = &b.kind {
                assert!(raw.raw.get("encrypted_content").is_some());
            } else {
                panic!("carrier missing");
            }
        } else {
            panic!("carrier item missing");
        }
        // no-loop guard: nothing left to strip
        assert_eq!(strip_reasoning_encrypted_content(&mut items), 0);
    }

    /// U1/U3 — mint stamping: the pin the client sent (or none) lands on
    /// every reasoning item + carrier of the response.
    #[test]
    fn enc_mint_stamp_u1() {
        let carrier_raw = serde_json::json!({
            "type": "compaction",
            "encrypted_content": "litellm_enc:ZXlJbGVI;carrier-ciphertext",
        });
        let mut items = vec![
            reasoning_no_ciphertext(None),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::CodexRawInput(CodexRawInputItem {
                    id: "codex_compaction_0".to_string(),
                    raw: carrier_raw,
                    cross_provider_fallback: None,
                    mint_tag: None,
                }),
            }),
            ConversationItem::user("u"),
        ];
        stamp_reasoning_mint_tag(&mut items, Some("East US 2"));
        if let ConversationItem::Reasoning(r) = &items[0] {
            assert_eq!(r.mint_tag.as_deref(), Some("East US 2"));
        } else {
            panic!("reasoning item missing");
        }
        if let ConversationItem::BackendToolCall(b) = &items[1] {
            if let BackendToolKind::CodexRawInput(raw) = &b.kind {
                assert_eq!(raw.mint_tag.as_deref(), Some("East US 2"));
            } else {
                panic!("carrier missing");
            }
        } else {
            panic!("carrier item missing");
        }
        // untagged mint: the stamp records None (never an empty string)
        let mut items = vec![reasoning_no_ciphertext(Some("stale"))];
        stamp_reasoning_mint_tag(&mut items, None);
        if let ConversationItem::Reasoning(r) = &items[0] {
            assert_eq!(r.mint_tag, None);
        } else {
            panic!("reasoning item missing");
        }
    }

    /// U4 — mint_tag round-trip: persist Some -> reload preserves it;
    /// legacy JSONL (no mint_tag key, pre-mf6 shape) deserializes to None
    /// (the serde default).
    #[test]
    fn enc_mint_tag_roundtrip_u4() {
        let item = reasoning_with_ciphertext(Some("East US 2"));
        let json = serde_json::to_string(&item).expect("serialize stamped item");
        assert!(
            json.contains(r#""mint_tag":"East US 2""#),
            "stamped item must persist the mint_tag field: {json}"
        );
        let back: ConversationItem = serde_json::from_str(&json).expect("reload stamped");
        if let ConversationItem::Reasoning(r) = &back {
            assert_eq!(r.mint_tag.as_deref(), Some("East US 2"));
            assert_eq!(r.item.id.as_deref(), Some("encitem_bGl0ZWxsbTp0ZXN0"));
            assert!(r.item.encrypted_content.is_some());
        } else {
            panic!("not a reasoning item after reload");
        }

        // legacy (pre-mf6) jsonl: the exact pre-cut shape without mint_tag
        let legacy = serde_json::json!({
            "type": "reasoning",
            "id": "encitem_legacy",
            "summary": [{"type": "summary_text", "text": "old session"}],
            "encrypted_content": "litellm_enc:ZXlJbGVI;legacy",
            "content": null,
        });
        let legacy_str = legacy.to_string();
        let back: ConversationItem = serde_json::from_str(&legacy_str).expect("legacy load");
        if let ConversationItem::Reasoning(r) = &back {
            assert_eq!(r.mint_tag, None, "legacy jsonl must deserialize to mint_tag None");
            assert_eq!(r.item.id.as_deref(), Some("encitem_legacy"));
        } else {
            panic!("not a reasoning item after legacy reload");
        }
    }

    /// U4 — byte-identity: a mint-None re-serialization is byte-identical
    /// to the pre-mf6 bare shape (the T0 as_value anchor discipline — a
    /// `mint_tag: null` emission would RED the 6-pkg gate).
    #[test]
    fn enc_mint_tag_none_byte_identity_u4() {
        let item = reasoning_with_ciphertext(None);
        let json = serde_json::to_string(&item).expect("serialize mint-None item");
        assert!(
            !json.contains("mint_tag"),
            "mint-None must NOT emit the field (skip_serializing_if): {json}"
        );
        // field order + shape: mint-None item serializes exactly as the
        // pre-mf6 bare ReasoningItem with the "type" tag
        let expected: serde_json::Value = serde_json::to_value(&item).unwrap();
        let mut keys: Vec<&str> = expected
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["encrypted_content", "id", "summary", "type"],
            "mint-None key set must be the pre-mf6 key set: {keys:?}"
        );
    }

    #[test]
    fn responses_usage_projection_never_invents_ttl_split() {
        // U-PARITY-2 (F12 §4): the OpenAI `Usage` wire has no TTL split ⇒ the
        // `From<Usage>` projection reports 0 for both split fields — it "never
        // invents tokens" (usage.rs module doc), it only copies what the wire says.
        let usage = TokenUsage::from(crate::types::Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            total_tokens: 15,
            prompt_tokens_details: Some(crate::types::PromptTokensDetails {
                cached_tokens: 3,
                cache_write_tokens: 7,
                audio_tokens: 0,
            }),
            completion_tokens_details: None,
            cost_in_usd_ticks: None,
        });
        assert_eq!(usage.cached_prompt_tokens, 3);
        assert_eq!(usage.cache_creation_prompt_tokens, 7);
        assert_eq!(
            usage.cache_creation_5m_input_tokens, 0,
            "responses wire has no split ⇒ 5m must be 0"
        );
        assert_eq!(
            usage.cache_creation_1h_input_tokens, 0,
            "responses wire has no split ⇒ 1h must be 0"
        );
    }

    #[test]
    fn tool_exposure_defaults_immediate_and_round_trips() {
        // Old serialized form (no `exposure` key) must deserialize as Immediate.
        let old_json = r#"{ "name": "read_file", "description": "d", "parameters": {} }"#;
        let spec: ToolSpec = serde_json::from_str(old_json).unwrap();
        assert_eq!(spec.exposure, ToolExposure::Immediate);

        // New form round-trips both variants.
        let mut d = spec.clone();
        d.exposure = ToolExposure::Deferred;
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["exposure"], "deferred");
        let back: ToolSpec = serde_json::from_value(v).unwrap();
        assert_eq!(back.exposure, ToolExposure::Deferred);
        assert_eq!(serde_json::to_value(back.exposure).unwrap(), "deferred");
    }
}

#[cfg(test)]
mod kp_port_b_stamp_tests {
    use super::*;

    fn stamped_history(stamp: Option<ToolResultRepair>) -> Vec<ConversationItem> {
        let mut result = ConversationItem::tool_result_error(
            "c1",
            synthetic_dangling_result_text("alpha__lookup", DanglingToolCallReason::UserCancelled),
        );
        if let ConversationItem::ToolResult(item) = &mut result {
            item.repair = stamp;
        }
        vec![
            ConversationItem::user("look it up"),
            ConversationItem::assistant_tool_calls(vec![ToolCall {
                namespace: None,
                id: "c1".into(),
                name: "alpha__lookup".into(),
                arguments: "{}".into(),
            }]),
            result,
            ConversationItem::user("next prompt"),
        ]
    }

    fn request(items: Vec<ConversationItem>) -> ConversationRequest {
        ConversationRequest {
            items,
            model: Some("test".into()),
            max_output_tokens: Some(4096),
            ..Default::default()
        }
    }

    /// c13 (add31): the stamp is history-only; the Messages, Responses,
    /// ChatCompletions and GenerateContent request bodies are byte-identical
    /// with and without it.
    #[test]
    fn kp_port_b_c13_stamp_never_reaches_the_wire() {
        let plain = request(stamped_history(None));
        for stamp in [ToolResultRepair::UserCancelled, ToolResultRepair::HarnessHalted] {
            let stamped = request(stamped_history(Some(stamp)));
            let history = serde_json::to_string(&stamped.items).unwrap();
            assert!(
                history.contains(&format!("\"repair\":\"{stamp:?}\"")),
                "the stamp is persisted in history: {history}"
            );
            let messages_plain = serde_json::to_vec(&build_messages_request(&plain)).unwrap();
            let messages_stamped = serde_json::to_vec(&build_messages_request(&stamped)).unwrap();
            assert_eq!(
                String::from_utf8_lossy(&messages_stamped),
                String::from_utf8_lossy(&messages_plain),
                "Messages body is byte-identical ({stamp:?})"
            );
            assert!(!String::from_utf8_lossy(&messages_stamped).contains("repair"));
            let responses_plain = serde_json::to_vec(&rs::CreateResponse::from(&plain)).unwrap();
            let responses_stamped =
                serde_json::to_vec(&rs::CreateResponse::from(&stamped)).unwrap();
            assert_eq!(
                String::from_utf8_lossy(&responses_stamped),
                String::from_utf8_lossy(&responses_plain),
                "Responses body is byte-identical ({stamp:?})"
            );
            assert!(!String::from_utf8_lossy(&responses_stamped).contains("repair"));
            let chat_plain = serde_json::to_vec(&ChatCompletionRequest::from(plain.clone())).unwrap();
            let chat_stamped =
                serde_json::to_vec(&ChatCompletionRequest::from(stamped.clone())).unwrap();
            assert_eq!(
                String::from_utf8_lossy(&chat_stamped),
                String::from_utf8_lossy(&chat_plain),
                "ChatCompletions body is byte-identical ({stamp:?})"
            );
            assert!(!String::from_utf8_lossy(&chat_stamped).contains("repair"));
            let gemini_plain = serde_json::to_vec(&build_generate_content_request(&plain)).unwrap();
            let gemini_stamped =
                serde_json::to_vec(&build_generate_content_request(&stamped)).unwrap();
            assert_eq!(
                String::from_utf8_lossy(&gemini_stamped),
                String::from_utf8_lossy(&gemini_plain),
                "GenerateContent body is byte-identical ({stamp:?})"
            );
            assert!(!String::from_utf8_lossy(&gemini_stamped).contains("repair"));
            for (name, body) in [
                ("Messages", &messages_plain),
                ("Responses", &responses_plain),
                ("ChatCompletions", &chat_plain),
                ("GenerateContent", &gemini_plain),
            ] {
                assert!(
                    String::from_utf8_lossy(body).contains("Tool execution was cancelled by the user"),
                    "{name}: the synthetic result still goes out"
                );
            }
        }
    }

    /// add31: unstamped items keep their persisted bytes, and a stamped item
    /// decodes under the old shape (no `repair` field, no
    /// `deny_unknown_fields`) exactly as an older binary reads it.
    #[test]
    fn kp_port_b_stamp_is_backward_compatible() {
        #[derive(Deserialize)]
        struct OldToolResultItem {
            tool_call_id: String,
            content: Arc<str>,
            #[serde(default)]
            images: Vec<serde_json::Value>,
            #[serde(default)]
            is_error: bool,
        }
        let plain = &stamped_history(None)[2];
        let plain_json = serde_json::to_value(plain).unwrap();
        assert!(
            !serde_json::to_string(&plain_json).unwrap().contains("repair"),
            "an unstamped item serializes without the field: {plain_json}"
        );
        let stamped = &stamped_history(Some(ToolResultRepair::HarnessHalted))[2];
        let stamped_json = serde_json::to_value(stamped).unwrap();
        // The item payload, whether the enum is externally or internally tagged.
        let inner = |value: &serde_json::Value| -> serde_json::Value {
            match value.as_object() {
                Some(object) if object.len() == 1 && object.values().all(|v| v.is_object()) => {
                    object.values().next().unwrap().clone()
                }
                _ => value.clone(),
            }
        };
        let payload = inner(&stamped_json);
        let old: OldToolResultItem = serde_json::from_value(payload).unwrap();
        assert_eq!(old.tool_call_id, "c1");
        assert!(old.content.starts_with("Tool execution was cancelled by the user"));
        assert!(old.images.is_empty() && old.is_error);
        let reread: ConversationItem = serde_json::from_value(stamped_json.clone()).unwrap();
        assert!(matches!(
            reread,
            ConversationItem::ToolResult(ToolResultItem { repair: Some(ToolResultRepair::HarnessHalted), .. })
        ));
        let mut future = plain_json.clone();
        let external = future
            .as_object()
            .is_some_and(|object| object.len() == 1 && object.values().all(|v| v.is_object()));
        let target = if external {
            future.as_object_mut().unwrap().values_mut().next().unwrap()
        } else {
            &mut future
        };
        target
            .as_object_mut()
            .unwrap()
            .insert("a_future_field".into(), serde_json::json!(1));
        assert!(
            serde_json::from_value::<ConversationItem>(future).is_ok(),
            "unknown fields are ignored (no deny_unknown_fields)"
        );
    }

    /// add31: only the result the resolver marks synthesized is stamped.
    #[test]
    fn kp_port_b_repair_stamps_only_the_synthesized_fallback() {
        let mut conversation = vec![ConversationItem::assistant_tool_calls(vec![
            ToolCall { namespace: None, id: "c1".into(), name: "a".into(), arguments: "{}".into() },
            ToolCall { namespace: None, id: "c2".into(), name: "b".into(), arguments: "{}".into() },
        ])];
        let repaired = repair_dangling_tool_calls_stamped(&mut conversation, |id, name| {
            if id == "c1" {
                (
                    "Tool execution was cancelled by the user (supplied answer)".into(),
                    None,
                )
            } else {
                (
                    synthetic_dangling_result_text(name, DanglingToolCallReason::UserCancelled),
                    Some(ToolResultRepair::UserCancelled),
                )
            }
        });
        assert_eq!(repaired, 2);
        let stamps: Vec<_> = conversation
            .iter()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(result) => Some((result.tool_call_id.clone(), result.repair)),
                _ => None,
            })
            .collect();
        assert_eq!(
            stamps,
            vec![("c1".into(), None), ("c2".into(), Some(ToolResultRepair::UserCancelled))],
            "provenance, never the text prefix"
        );
        let mut legacy = vec![ConversationItem::assistant_tool_calls(vec![ToolCall {
            namespace: None,
            id: "c3".into(),
            name: "a".into(),
            arguments: "{}".into(),
        }])];
        repair_dangling_tool_calls(&mut legacy, DanglingToolCallReason::UserCancelled);
        assert!(matches!(&legacy[1], ConversationItem::ToolResult(result) if result.repair.is_none()));
    }
}

#[cfg(test)]
mod m2_tool_search_tests;
