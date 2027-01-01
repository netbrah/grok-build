//! Stateless `Step[]` lowering and pure state-decision kernels for the Google
//! Gemini Interactions API (`/v1beta/interactions`).
//!
//! Pure kernels isolated here (zero I/O, serde, clock, or async):
//! - Kernel #1: [`resolve_interactions_thinking_level`] (`I4`)
//! - Kernel #2: [`resolve_interactions_tool_config`] (`I5`, `I6`, `I7`)
//! - Kernel #3: [`project_interactions_thought`] (`I10`, `I11`)
//! - Kernel #4: [`project_server_tool_carrier`] (`I12`, `H2`)
//! - Kernel #7: [`select_turn3_top_level_tools`] (`I13`, `I14`)

use std::borrow::Cow;
use std::collections::HashSet;

use crate::conversation::{
    BackendToolCallItem, BackendToolKind, ContentPart, ConversationItem, ConversationRequest,
    ConversationToolChoice,
};
use crate::gemini::SKIP_THOUGHT_SIGNATURE_VALIDATOR;
use crate::interactions::{
    InteractionContent, InteractionGenerationConfig, InteractionTool, InteractionToolChoice,
    InteractionToolChoiceMode, InteractionsRequest, InteractionsThinkingLevel, Step,
    ThinkingSummaries,
};
use crate::types::{ApiBackend, ReasoningEffort};

use super::gemini::{rewrite_const_as_enum, same_gemini_model};

/// Canonical function name for Gemini Interactions client-side `tool_search` declarations.
///
/// The model invokes this name via a regular `Step::FunctionCall`, which `stream_interactions`
/// routes into `ConversationItem::Discovery` (`ToolSearchKind::InteractionsCall`, Shape B).
pub const INTERACTIONS_CLIENT_TOOL_SEARCH_NAME: &str = "tool_search";

/// Default `limit` documented on the Interactions client `tool_search` schema.
const INTERACTIONS_CLIENT_TOOL_SEARCH_DEFAULT_LIMIT: usize = 8;

/// Canonical model slug for `/v1beta/interactions`.
///
/// Enforces `I3` (`NoDeprecatedArgon`): deprecated `gemini-4-argon` is rejected
/// with HTTP 404 for new keys/projects, so alias it to `gemini-4-carbon` while
/// preserving any resource prefix (e.g. `models/`).
pub fn canonical_interactions_model_slug(model_slug: &str) -> Cow<'_, str> {
    let trimmed = model_slug.trim();
    let (prefix, leaf) = match trimmed.rsplit_once('/') {
        Some((p, l)) => (Some(p), l),
        None => (None, trimmed),
    };
    let lower = leaf.to_ascii_lowercase();
    if lower == "gemini-4-argon" || lower.starts_with("gemini-4-argon-") {
        let suffix = leaf.get("gemini-4-argon".len()..).unwrap_or_default();
        let replacement = format!("gemini-4-carbon{suffix}");
        return match prefix {
            Some(p) => Cow::Owned(format!("{p}/{replacement}")),
            None => Cow::Owned(replacement),
        };
    }
    Cow::Borrowed(trimmed)
}

/// Bitmask / flags describing which tool classes are present in an Interactions request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InteractionsToolMask {
    pub has_function: bool,
    pub has_code_execution: bool,
    pub has_google_search: bool,
    pub has_url_context: bool,
    pub has_mcp_server: bool,
    pub has_client_tool_search: bool,
    pub has_server_tool_search: bool,
    pub has_defer_loading: bool,
}

impl InteractionsToolMask {
    pub const fn has_builtin(self) -> bool {
        self.has_code_execution || self.has_google_search || self.has_url_context
    }
}

/// Pure decision output for Kernel #2 (`I5`, `I6`, `I7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractionsToolConfigDecision {
    pub tool_choice: InteractionToolChoiceMode,
    pub stream_function_call_arguments: bool,
    pub tool_search_valid: bool,
}

/// Policy for cross-model thought signatures (`CROSS_MODEL_SIG`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CrossModelSigPolicy {
    /// Pass prior Interactions `Step::Thought` signature across Google-to-Google
    /// model switches (live-verified on `/interactions` cross-model replay).
    #[default]
    Passthrough,
    /// Omit foreign-model `Step::Thought` (never emit empty signature).
    StripOmit,
    /// Emit explicit `skip_thought_signature_validator` sentinel.
    SkipSentinel,
}

/// Policy when a turn carrying a `function_call` has no valid Interactions signature
/// (e.g., `GC -> I` while `GC_SIG_COMPAT = false`, or non-Google -> Google history).
///
/// Enforces `I15` (`NoUnsignedFunctionCall`): omitting `Step::Thought` (`strip_omit`)
/// before a `function_call` is rejected with HTTP 400 (`missing a thought_signature`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ForeignFcPolicy {
    /// Emit `Step::Thought` with `skip_thought_signature_validator` before the call.
    #[default]
    SkipSentinel,
    /// Drop or compact the unsigned function-call turn rather than sending it unsigned.
    DropOrCompact,
}

/// Parameterized thought-replay policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThoughtReplayPolicy {
    /// Conservative default: `false` (strip `GenerateContent` thought signatures on `GC -> I`).
    pub gc_sig_compat: bool,
    /// Default: `true` (strip human-readable `thought.summary` while preserving `thought.signature`;
    /// live-verified wire-valid since signature validation does not bind to `summary`).
    pub strip_summary: bool,
    /// Default: `CrossModelSigPolicy::Passthrough` for Google-to-Google Interactions switches.
    pub cross_model_sig: CrossModelSigPolicy,
    /// Default: `ForeignFcPolicy::SkipSentinel` (`I15 NoUnsignedFunctionCall`).
    pub foreign_fc_policy: ForeignFcPolicy,
}

impl Default for ThoughtReplayPolicy {
    fn default() -> Self {
        Self {
            gc_sig_compat: false,
            strip_summary: true,
            cross_model_sig: CrossModelSigPolicy::Passthrough,
            foreign_fc_policy: ForeignFcPolicy::SkipSentinel,
        }
    }
}

/// Pure decision output for Kernel #3 (`I10`, `I11`, `I15`, `I17`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThoughtAction {
    /// Emit `Step::Thought` with the preserved non-empty signature and optional summary.
    ReplayWithSignature { include_summary: bool },
    /// Emit `Step::Thought` with the `skip_thought_signature_validator` sentinel.
    ReplayWithSkipSentinel { include_summary: bool },
    /// Drop or compact the turn (never emit an unsigned `function_call`).
    DropOrCompactTurn,
    /// Omit `Step::Thought` (only legal when the turn carries no `function_call`, never emits `""`).
    Omit,
}

/// Carrier discriminator for Kernel #4 (`I12`, `H2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeminiServerToolKind {
    GenerateContentCodeExecution,
    InteractionsServerTool,
}

/// Parameterized server-tool replay regime (`SERVER_TOOL_REPLAY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServerToolReplayRegime {
    /// Conservative default: preserve `*_call`/`*_result` verbatim with `id` + `signature`.
    #[default]
    VerbatimWithSig,
    StripSig,
    OmitSteps,
}

/// Pure decision output for Kernel #4 (`I12`, `H2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerToolDecision {
    ReplayVerbatimWithSig,
    ReplayStripSig,
    DropForeign,
    Omit,
}

/// Opaque tool identifier for Kernel #7 (`I13`, `I14`).
pub type ToolId = String;

/// Parameterized Turn-3 client tool-search promotion mode (`TURN3_PROMOTE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Turn3PromoteMode {
    /// Conservative default: keep discovered tools in Turn-2 `function_result.result` only.
    #[default]
    HistoryOnly,
    PromoteTopLevel,
}

/// Kernel #1 (`I4`): resolve `thinking_level` within the target model's supported bounds.
///
/// Supported level sets (from Google Interactions model tables):
/// - `gemini-helium`: 5 levels (`minimal`, `low`, `medium`, `high`, `xhigh`)
/// - `gemini-4-neon`, `gemini-4-hydrogen`: 4 levels (`low`, `medium`, `high`, `xhigh`)
/// - `gemini-4-carbon`, `gemini-4-argon` (aliased to Carbon), `gemini-3.8-flash`: 3 levels (`low`, `medium`, `high`)
/// - Other Gemini 3 flash models (excluding `3.8-flash`): 4 levels (`minimal`, `low`, `medium`, `high`)
/// - Conservative fallback for unknown slugs: 3 levels (`low`, `medium`, `high`)
pub fn resolve_interactions_thinking_level(
    model_slug: &str,
    requested: ReasoningEffort,
) -> InteractionsThinkingLevel {
    let leaf = model_slug
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();

    let supports_minimal = leaf.contains("helium")
        || (leaf.contains("gemini-3") && leaf.contains("flash") && !leaf.contains("3.8-flash"));
    let supports_xhigh =
        leaf.contains("helium") || leaf.contains("neon") || leaf.contains("hydrogen");

    match requested {
        ReasoningEffort::None | ReasoningEffort::Minimal => {
            if supports_minimal {
                InteractionsThinkingLevel::Minimal
            } else {
                InteractionsThinkingLevel::Low
            }
        }
        ReasoningEffort::Low => InteractionsThinkingLevel::Low,
        ReasoningEffort::Medium => InteractionsThinkingLevel::Medium,
        ReasoningEffort::High => InteractionsThinkingLevel::High,
        ReasoningEffort::Xhigh | ReasoningEffort::Max | ReasoningEffort::Ultra => {
            if supports_xhigh {
                InteractionsThinkingLevel::Xhigh
            } else {
                InteractionsThinkingLevel::High
            }
        }
    }
}

/// Kernel #2 (`I5`, `I6`, `I7`): resolve `tool_choice`, `stream_function_call_arguments`,
/// and `tool_search` declaration legality.
pub fn resolve_interactions_tool_config(
    stream: bool,
    mask: InteractionsToolMask,
    requested_choice: InteractionToolChoiceMode,
    has_file_ref: bool,
    want_stream_args: bool,
    ts_counts_non_func: bool,
) -> InteractionsToolConfigDecision {
    // I7: client tool_search cannot use defer_loading=true and cannot coexist with server tool_search.
    let tool_search_valid =
        !(mask.has_client_tool_search && (mask.has_defer_loading || mask.has_server_tool_search));

    // I5: stream_function_call_arguments is legal only when streaming, tool_choice != none,
    // no file_reference params, and no non-function tools (builtins, MCP servers, server tool_search,
    // and conservatively client tool_search while ts_counts_non_func is true).
    let has_non_function_tool = mask.has_builtin()
        || mask.has_mcp_server
        || mask.has_server_tool_search
        || (ts_counts_non_func && mask.has_client_tool_search);

    let stream_function_call_arguments = want_stream_args
        && stream
        && requested_choice != InteractionToolChoiceMode::None
        && !has_file_ref
        && !has_non_function_tool;

    // I6: combining built-in tools with custom functions or client tool_search
    // (or enabling streamed args) requires `validated` instead of `auto`.
    let must_upgrade_auto = (mask.has_builtin()
        && (mask.has_function || mask.has_client_tool_search))
        || stream_function_call_arguments;
    let tool_choice = if must_upgrade_auto && requested_choice == InteractionToolChoiceMode::Auto {
        InteractionToolChoiceMode::Validated
    } else {
        requested_choice
    };

    InteractionsToolConfigDecision {
        tool_choice,
        stream_function_call_arguments,
        tool_search_valid,
    }
}

/// Whether `slug` identifies a Google Gemini model (leaf `gemini` / `gemini-*` / `*-gemini-*`).
/// Used to guard `CrossModelSigPolicy::Passthrough` and switch-time `project_reasoning` so
/// non-Gemini ciphertexts can never pass.
pub(super) fn is_gemini_model_slug(slug: &str) -> bool {
    let leaf = slug
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    leaf == "gemini" || leaf.starts_with("gemini-") || leaf.contains("-gemini-")
}

/// Kernel #3 (`I10`, `I11`, `I15`, `I17`): decide how a historical reasoning/thought item
/// is projected onto an Interactions request.
pub fn project_interactions_thought(
    owner: Option<&str>,
    src_backend: Option<ApiBackend>,
    target_model: &str,
    has_sig: bool,
    has_summary: bool,
    turn_has_function_call: bool,
    policy: ThoughtReplayPolicy,
) -> ThoughtAction {
    // I17: when strip_summary is true, emitted thoughts always omit summary while preserving signature.
    let include_summary = has_summary && !policy.strip_summary;

    // I10: when gc_sig_compat is false (conservative default), a signature minted on
    // GenerateContent (or any non-Interactions backend) is never forwarded to Interactions.
    let backend_compatible = match src_backend {
        Some(ApiBackend::Interactions) => true,
        Some(ApiBackend::GenerateContent) => policy.gc_sig_compat,
        Some(_) | None => false,
    };

    let canonical_target = canonical_interactions_model_slug(target_model);
    let canonical_owner = owner.map(canonical_interactions_model_slug);
    let owner_is_gemini = canonical_owner
        .as_deref()
        .is_some_and(is_gemini_model_slug);
    let same_model = canonical_owner
        .as_deref()
        .is_some_and(|o| same_gemini_model(o, canonical_target.as_ref()));

    if backend_compatible && has_sig && owner_is_gemini {
        if same_model || policy.cross_model_sig == CrossModelSigPolicy::Passthrough {
            return ThoughtAction::ReplayWithSignature { include_summary };
        }
    }

    // I15 (`NoUnsignedFunctionCall`): a turn carrying a `function_call` MUST NOT omit
    // its preceding `Step::Thought` (`strip_omit` fails HTTP 400). Use the configured
    // foreign-fc policy (`SkipSentinel` or `DropOrCompactTurn`).
    if turn_has_function_call {
        return match policy.foreign_fc_policy {
            ForeignFcPolicy::SkipSentinel => ThoughtAction::ReplayWithSkipSentinel {
                include_summary: false,
            },
            ForeignFcPolicy::DropOrCompact => ThoughtAction::DropOrCompactTurn,
        };
    }

    // I11: never emit an empty `signature: ""`. Either omit (for text-only turns)
    // or emit the explicit skip sentinel when that policy is active.
    match policy.cross_model_sig {
        CrossModelSigPolicy::SkipSentinel => ThoughtAction::ReplayWithSkipSentinel {
            include_summary: false,
        },
        CrossModelSigPolicy::StripOmit | CrossModelSigPolicy::Passthrough => ThoughtAction::Omit,
    }
}

/// Kernel #4 (`I12`, `H2`): decide whether a Gemini server-tool carrier is retained,
/// stripped, omitted, or dropped as foreign.
pub fn project_server_tool_carrier(
    carrier: GeminiServerToolKind,
    owner: &str,
    target_backend: ApiBackend,
    target_model: &str,
    regime: ServerToolReplayRegime,
) -> ServerToolDecision {
    let canonical_owner = canonical_interactions_model_slug(owner);
    let canonical_target = canonical_interactions_model_slug(target_model);
    if !same_gemini_model(canonical_owner.as_ref(), canonical_target.as_ref()) {
        return ServerToolDecision::DropForeign;
    }

    match (carrier, target_backend) {
        (GeminiServerToolKind::GenerateContentCodeExecution, ApiBackend::GenerateContent) => {
            ServerToolDecision::ReplayVerbatimWithSig
        }
        (GeminiServerToolKind::InteractionsServerTool, ApiBackend::Interactions) => match regime {
            ServerToolReplayRegime::VerbatimWithSig => ServerToolDecision::ReplayVerbatimWithSig,
            ServerToolReplayRegime::StripSig => ServerToolDecision::ReplayStripSig,
            ServerToolReplayRegime::OmitSteps => ServerToolDecision::Omit,
        },
        _ => ServerToolDecision::DropForeign,
    }
}

/// Kernel #7 (`I13`, `I14`): select deterministic top-level `tools[]` for Turn-3+
/// stateless replay under `TURN3_PROMOTE`.
pub fn select_turn3_top_level_tools(
    base_tools: &[ToolId],
    discovered: &[ToolId],
    mode: Turn3PromoteMode,
) -> Vec<ToolId> {
    let mut seen: HashSet<&str> = HashSet::with_capacity(base_tools.len() + discovered.len());
    let mut out = Vec::with_capacity(base_tools.len() + discovered.len());
    for tool in base_tools {
        if seen.insert(tool.as_str()) {
            out.push(tool.clone());
        }
    }
    if mode == Turn3PromoteMode::PromoteTopLevel {
        for tool in discovered {
            if seen.insert(tool.as_str()) {
                out.push(tool.clone());
            }
        }
    }
    out
}

/// Lower a backend-agnostic [`ConversationRequest`] into a stateless `/v1beta/interactions`
/// [`InteractionsRequest`] (`store: false`, no `previous_interaction_id`).
pub fn build_interactions_request(req: &ConversationRequest) -> InteractionsRequest {
    build_interactions_request_with_options(
        req,
        false,
        ThoughtReplayPolicy::default(),
        ServerToolReplayRegime::default(),
        Turn3PromoteMode::default(),
    )
}

/// Lower a [`ConversationRequest`] for SSE streaming (`stream: true`, `store: false`).
pub fn build_interactions_stream_request(req: &ConversationRequest) -> InteractionsRequest {
    build_interactions_request_with_options(
        req,
        true,
        ThoughtReplayPolicy::default(),
        ServerToolReplayRegime::default(),
        Turn3PromoteMode::default(),
    )
}

fn interactions_client_tool_search_declaration() -> InteractionTool {
    InteractionTool::ToolSearch {
        execution: Some(super::tool_search::CLIENT_EXECUTION.to_owned()),
        name: Some(INTERACTIONS_CLIENT_TOOL_SEARCH_NAME.to_owned()),
        description: Some(
            "Searches over deferred tool metadata and returns matching tool definitions for subsequent turns."
                .to_owned(),
        ),
        parameters: Some(serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query for deferred tools."
                },
                "limit": {
                    "type": "integer",
                    "description": format!(
                        "Maximum number of tools to return. Defaults to {INTERACTIONS_CLIENT_TOOL_SEARCH_DEFAULT_LIMIT}."
                    )
                }
            },
            "required": ["query"]
        })),
    }
}

/// Run the same Assistant<->ToolResult orphan filtering as `messages::clean_orphaned_items`,
/// while preserving forward `model_id` owner attribution computed over `raw_items` BEFORE
/// empty `Assistant { content: "", tool_calls: [], model_id: Some(...) }` shells are dropped.
///
/// On a text-free client `tool_search` turn, `stream_interactions` emits
/// `[Reasoning(sig), Discovery(InteractionsCall), Assistant("", [], Some(model))]` and
/// `turn.rs` appends `Discovery(InteractionsOutput)`. Preserving pre-cleanup forward owner
/// ensures Turn-2 `Step::Thought` replays the genuine Turn-1 signature instead of falling
/// back to the skip sentinel (or dropping the pair under `ForeignFcPolicy::DropOrCompact`).
fn clean_orphaned_items_with_owners(
    raw_items: &[ConversationItem],
) -> (Vec<ConversationItem>, Vec<Option<&str>>) {
    use super::tool_search::ToolSearchKind;

    let mut raw_owners: Vec<Option<&str>> = vec![None; raw_items.len()];
    let mut next_owner: Option<&str> = None;
    for (idx, item) in raw_items.iter().enumerate().rev() {
        raw_owners[idx] = next_owner;
        match item {
            ConversationItem::Assistant(a) => {
                if let Some(model_id) = a.model_id.as_deref() {
                    next_owner = Some(model_id);
                }
            }
            ConversationItem::Discovery { item: disc }
                if disc.kind() == ToolSearchKind::InteractionsOutput =>
            {
                next_owner = None;
            }
            ConversationItem::User(_) | ConversationItem::ToolResult(_) => {
                next_owner = None;
            }
            _ => {}
        }
    }

    let mut call_ids: HashSet<&str> = HashSet::new();
    let mut result_ids: HashSet<&str> = HashSet::new();
    for item in raw_items {
        match item {
            ConversationItem::Assistant(a) => {
                for tc in &a.tool_calls {
                    call_ids.insert(&tc.id);
                }
            }
            ConversationItem::ToolResult(t) => {
                result_ids.insert(&t.tool_call_id);
            }
            _ => {}
        }
    }
    let paired: HashSet<&str> = call_ids.intersection(&result_ids).copied().collect();

    let mut items = Vec::with_capacity(raw_items.len());
    let mut owners = Vec::with_capacity(raw_items.len());
    for (item, owner) in raw_items.iter().zip(raw_owners) {
        match item {
            ConversationItem::Assistant(a) => {
                let kept_calls: Vec<crate::ToolCall> = a
                    .tool_calls
                    .iter()
                    .filter(|tc| paired.contains(tc.id.as_ref()))
                    .cloned()
                    .collect();
                if kept_calls.is_empty() && a.content.is_empty() {
                    continue;
                }
                items.push(ConversationItem::Assistant(super::AssistantItem {
                    tool_calls: kept_calls,
                    ..a.clone()
                }));
                owners.push(owner);
            }
            ConversationItem::ToolResult(t) => {
                if paired.contains(t.tool_call_id.as_str()) {
                    items.push(item.clone());
                    owners.push(owner);
                }
            }
            _ => {
                items.push(item.clone());
                owners.push(owner);
            }
        }
    }
    (items, owners)
}

fn build_interactions_request_with_options(
    req: &ConversationRequest,
    stream: bool,
    thought_policy: ThoughtReplayPolicy,
    server_tool_regime: ServerToolReplayRegime,
    turn3_promote_mode: Turn3PromoteMode,
) -> InteractionsRequest {
    use super::tool_search::{ToolSearchKind, ToolSearchStatus};
    use std::collections::HashMap;

    let (items, pre_clean_owners) = clean_orphaned_items_with_owners(&req.items);
    let raw_model = req.model.as_deref().unwrap_or_default();
    let model = canonical_interactions_model_slug(raw_model).into_owned();

    // H5 (`PairingKept`): only replay Interactions client discovery pairs whose CALL
    // is followed by a matching OUTPUT on the same `call_id`.
    let paired_interactions_discovery_ids: HashSet<String> = {
        let mut seen_calls: HashSet<&str> = HashSet::new();
        let mut paired: HashSet<String> = HashSet::new();
        for item in &items {
            if let ConversationItem::Discovery { item: disc } = item {
                match disc.kind() {
                    ToolSearchKind::InteractionsCall => {
                        if let Some(cid) = disc.call_id() {
                            seen_calls.insert(cid);
                        }
                    }
                    ToolSearchKind::InteractionsOutput => {
                        if let Some(cid) = disc.call_id()
                            && seen_calls.contains(cid)
                        {
                            paired.insert(cid.to_owned());
                        }
                    }
                    _ => {}
                }
            }
        }
        paired
    };

    // Forward-owner lookup: per index, the model_id and whether the nearest forward
    // Assistant (or paired InteractionsCall) in the same turn carries any client function calls
    // (`I15 NoUnsignedFunctionCall`). Preserves `pre_clean_owners` from `&req.items` across
    // dropped empty-Assistant shells (e.g. text-free Turn-1 client `tool_search` turns), resets
    // across User / ToolResult / InteractionsOutput turn boundaries, and skips `model_id: None`
    // neutral assistants when propagating owner (matching `projection::forward_owner_models`).
    let forward_assistant: Vec<(Option<&str>, bool)> = {
        let mut lookup = vec![(None, false); items.len()];
        let mut next: (Option<&str>, bool) = (None, false);
        for (idx, item) in items.iter().enumerate().rev() {
            let owner = pre_clean_owners
                .get(idx)
                .copied()
                .flatten()
                .or(next.0);
            if let Some(slot) = lookup.get_mut(idx) {
                *slot = (owner, next.1);
            }
            match item {
                ConversationItem::Assistant(a) => {
                    let turn_has_fc = !a.tool_calls.is_empty();
                    if let Some(model_id) = a.model_id.as_deref() {
                        next = (Some(model_id), turn_has_fc);
                    } else if turn_has_fc {
                        next.1 = true;
                    }
                }
                ConversationItem::Discovery { item: disc }
                    if disc.kind() == ToolSearchKind::InteractionsCall
                        && disc
                            .call_id()
                            .is_some_and(|cid| paired_interactions_discovery_ids.contains(cid)) =>
                {
                    next.1 = true;
                }
                ConversationItem::Discovery { item: disc }
                    if disc.kind() == ToolSearchKind::InteractionsOutput =>
                {
                    next = (None, false);
                }
                ConversationItem::User(_) | ConversationItem::ToolResult(_) => {
                    next = (None, false);
                }
                _ => {}
            }
        }
        lookup
    };

    let mut leading_system: Vec<String> = Vec::new();
    let mut steps: Vec<Step> = Vec::new();
    let mut seen_non_system = false;
    let mut thought_emitted_for_next_assistant = false;
    let mut drop_next_assistant_fc_turn = false;
    let mut dropped_call_ids: HashSet<String> = HashSet::new();
    let mut pending_tool_result_media: Vec<InteractionContent> = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        if !matches!(item, ConversationItem::ToolResult(_))
            && !pending_tool_result_media.is_empty()
        {
            steps.push(Step::UserInput {
                content: std::mem::take(&mut pending_tool_result_media),
            });
        }
        match item {
            ConversationItem::System(s) => {
                if !s.content.is_empty() {
                    if !seen_non_system {
                        leading_system.push(s.content.to_string());
                    } else {
                        steps.push(Step::SystemInput {
                            content: vec![InteractionContent::text(s.content.as_ref())],
                        });
                    }
                }
            }
            ConversationItem::User(u) => {
                seen_non_system = true;
                thought_emitted_for_next_assistant = false;
                drop_next_assistant_fc_turn = false;
                let content = content_parts_to_interactions(&u.content);
                if !content.is_empty() {
                    steps.push(Step::UserInput { content });
                }
            }
            ConversationItem::Reasoning(r) => {
                if r.redacted_thinking.is_some() {
                    continue;
                }
                seen_non_system = true;
                let (owner, turn_has_fc) = forward_assistant.get(idx).copied().unwrap_or((None, false));
                let sig = r
                    .encrypted_content
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let summary_parts: Vec<InteractionContent> = r
                    .summary
                    .iter()
                    .filter_map(|p| {
                        let crate::rs::SummaryPart::SummaryText(t) = p;
                        (!t.text.is_empty()).then(|| InteractionContent::text(t.text.as_str()))
                    })
                    .collect();
                let src_backend = r.source_backend.clone();
                let action = project_interactions_thought(
                    owner,
                    src_backend,
                    &model,
                    sig.is_some(),
                    !summary_parts.is_empty(),
                    turn_has_fc,
                    thought_policy,
                );
                match action {
                    ThoughtAction::ReplayWithSignature { include_summary } => {
                        if let Some(sig) = sig {
                            steps.push(Step::Thought {
                                signature: Some(sig.to_owned()),
                                summary: if include_summary {
                                    summary_parts
                                } else {
                                    Vec::new()
                                },
                            });
                            thought_emitted_for_next_assistant = true;
                            drop_next_assistant_fc_turn = false;
                        }
                    }
                    ThoughtAction::ReplayWithSkipSentinel { include_summary } => {
                        steps.push(Step::Thought {
                            signature: Some(SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_owned()),
                            summary: if include_summary {
                                summary_parts
                            } else {
                                Vec::new()
                            },
                        });
                        thought_emitted_for_next_assistant = true;
                        drop_next_assistant_fc_turn = false;
                    }
                    ThoughtAction::DropOrCompactTurn => {
                        drop_next_assistant_fc_turn = true;
                    }
                    ThoughtAction::Omit => {}
                }
            }
            ConversationItem::BackendToolCall(BackendToolCallItem { kind }) => {
                seen_non_system = true;
                match kind {
                    BackendToolKind::GeminiInteractionsServerTool(native) => {
                        match project_server_tool_carrier(
                            GeminiServerToolKind::InteractionsServerTool,
                            &native.model_id,
                            ApiBackend::Interactions,
                            &model,
                            server_tool_regime,
                        ) {
                            ServerToolDecision::ReplayVerbatimWithSig => {
                                steps.extend(native.steps.iter().cloned());
                            }
                            ServerToolDecision::ReplayStripSig => {
                                steps.extend(native.steps.iter().map(Step::without_signature));
                            }
                            ServerToolDecision::DropForeign | ServerToolDecision::Omit => {}
                        }
                    }
                    BackendToolKind::GeminiCodeExecution(native) => {
                        // H2: GeminiCodeExecution (generateContent Part[]) is strictly foreign on Interactions.
                        let decision = project_server_tool_carrier(
                            GeminiServerToolKind::GenerateContentCodeExecution,
                            &native.model_id,
                            ApiBackend::Interactions,
                            &model,
                            server_tool_regime,
                        );
                        debug_assert_eq!(decision, ServerToolDecision::DropForeign);
                    }
                    _ => {
                        let summary = BackendToolCallItem { kind: kind.clone() }.text_summary();
                        if !summary.is_empty() {
                            steps.push(Step::ModelOutput {
                                content: vec![InteractionContent::text(summary)],
                            });
                        }
                    }
                }
            }
            ConversationItem::Assistant(a) => {
                seen_non_system = true;
                let mut skip_tool_calls = false;
                // I15 (`NoUnsignedFunctionCall`): if this assistant turn carries client
                // `function_call` steps without a preceding `Step::Thought`, apply Kernel #3
                // so a sentinel thought is injected or the unsigned tool-call turn is dropped.
                if !a.tool_calls.is_empty() {
                    if drop_next_assistant_fc_turn {
                        skip_tool_calls = true;
                    } else if !thought_emitted_for_next_assistant {
                        let action = project_interactions_thought(
                            a.model_id.as_deref(),
                            None,
                            &model,
                            false,
                            false,
                            true,
                            thought_policy,
                        );
                        match action {
                            ThoughtAction::ReplayWithSkipSentinel { .. } => {
                                steps.push(Step::Thought {
                                    signature: Some(SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_owned()),
                                    summary: Vec::new(),
                                });
                            }
                            ThoughtAction::DropOrCompactTurn => {
                                skip_tool_calls = true;
                            }
                            ThoughtAction::ReplayWithSignature { .. } | ThoughtAction::Omit => {}
                        }
                    }
                }
                thought_emitted_for_next_assistant = false;
                drop_next_assistant_fc_turn = false;
                if !a.content.is_empty() {
                    steps.push(Step::ModelOutput {
                        content: vec![InteractionContent::text(a.content.as_ref())],
                    });
                }
                if skip_tool_calls {
                    for tc in &a.tool_calls {
                        if !tc.id.is_empty() {
                            dropped_call_ids.insert(tc.id.to_string());
                        }
                    }
                } else {
                    for tc in &a.tool_calls {
                        steps.push(Step::FunctionCall {
                            id: (!tc.id.is_empty()).then(|| tc.id.to_string()),
                            name: tc.name.clone(),
                            arguments: parse_tool_call_arguments(&tc.arguments, &tc.name),
                            signature: None,
                        });
                    }
                }
            }
            ConversationItem::ToolResult(t) => {
                seen_non_system = true;
                if dropped_call_ids.contains(&t.tool_call_id) {
                    continue;
                }
                let fn_name = function_name_for_result(&items, &t.tool_call_id);
                let result = function_result_payload(&t.content, t.is_error);
                steps.push(Step::FunctionResult {
                    call_id: t.tool_call_id.clone(),
                    name: (!fn_name.is_empty()).then_some(fn_name),
                    result,
                    is_error: t.is_error.then_some(true),
                    signature: None,
                });
                // Defer any attached tool-result images until after contiguous parallel
                // `function_result` steps so we never wedge `user_input` between siblings.
                pending_tool_result_media.extend(t.images.iter().filter_map(|p| match p {
                    ContentPart::Image { url } => Some(image_content_or_fallback(url)),
                    ContentPart::Text { text } if !text.is_empty() => {
                        Some(InteractionContent::text(text.as_ref()))
                    }
                    ContentPart::Text { .. } => None,
                }));
            }
            ConversationItem::Discovery { item } => {
                seen_non_system = true;
                match item.kind() {
                    ToolSearchKind::InteractionsCall => {
                        let Some(cid) = item.call_id() else {
                            continue;
                        };
                        if !paired_interactions_discovery_ids.contains(cid) {
                            continue;
                        }
                        if drop_next_assistant_fc_turn {
                            dropped_call_ids.insert(cid.to_owned());
                            continue;
                        }
                        if !thought_emitted_for_next_assistant {
                            let (owner, _) = forward_assistant
                                .get(idx)
                                .copied()
                                .unwrap_or((None, false));
                            match project_interactions_thought(
                                owner,
                                None,
                                &model,
                                false,
                                false,
                                true,
                                thought_policy,
                            ) {
                                ThoughtAction::ReplayWithSkipSentinel { .. } => {
                                    steps.push(Step::Thought {
                                        signature: Some(
                                            SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_owned(),
                                        ),
                                        summary: Vec::new(),
                                    });
                                    thought_emitted_for_next_assistant = true;
                                }
                                ThoughtAction::DropOrCompactTurn => {
                                    dropped_call_ids.insert(cid.to_owned());
                                    continue;
                                }
                                ThoughtAction::ReplayWithSignature { .. }
                                | ThoughtAction::Omit => {}
                            }
                        }
                        let name = item
                            .interactions_tool_name()
                            .unwrap_or(INTERACTIONS_CLIENT_TOOL_SEARCH_NAME)
                            .to_owned();
                        let arguments = item
                            .raw()
                            .get("arguments")
                            .filter(|v| v.is_object())
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!({}));
                        steps.push(Step::FunctionCall {
                            id: Some(cid.to_owned()),
                            name,
                            arguments,
                            signature: item.interactions_signature().map(str::to_owned),
                        });
                    }
                    ToolSearchKind::InteractionsOutput => {
                        thought_emitted_for_next_assistant = false;
                        drop_next_assistant_fc_turn = false;
                        let Some(cid) = item.call_id() else {
                            continue;
                        };
                        if !paired_interactions_discovery_ids.contains(cid)
                            || dropped_call_ids.contains(cid)
                        {
                            continue;
                        }
                        let name = item
                            .interactions_tool_name()
                            .unwrap_or(INTERACTIONS_CLIENT_TOOL_SEARCH_NAME)
                            .to_owned();
                        // NIT-4: client tool_search returns an unwrapped JSON array
                        // `[{"type":"function",...}]` directly in `function_result.result`,
                        // with `rewrite_const_as_enum` applied to each tool's `parameters` (NIT-2).
                        let mut result = item.interactions_result_tools_value();
                        if let Some(arr) = result.as_array_mut() {
                            for tool in arr {
                                if let Some(params) = tool.get_mut("parameters") {
                                    *params = rewrite_const_as_enum(params);
                                }
                            }
                        }
                        steps.push(Step::FunctionResult {
                            call_id: cid.to_owned(),
                            name: Some(name),
                            result,
                            is_error: (item.status() == ToolSearchStatus::Error).then_some(true),
                            signature: None,
                        });
                    }
                    ToolSearchKind::Call
                    | ToolSearchKind::Output
                    | ToolSearchKind::ServerToolUse
                    | ToolSearchKind::ToolSearchToolResult => {
                        let summary = item.text_summary();
                        if !summary.is_empty() {
                            steps.push(Step::ModelOutput {
                                content: vec![InteractionContent::text(summary)],
                            });
                        }
                    }
                }
            }
        }
    }
    if !pending_tool_result_media.is_empty() {
        steps.push(Step::UserInput {
            content: pending_tool_result_media,
        });
    }

    let system_instruction = (!leading_system.is_empty()).then(|| leading_system.join("\n\n"));

    let emit_client_tool_search = req.tool_search == crate::ToolSearchMode::Client
        && req
            .search_admission
            .is_some_and(crate::SearchAdmission::admitted);

    let mut base_tool_ids: Vec<ToolId> = Vec::with_capacity(req.tools.len() + 1);
    let mut base_specs_by_name: HashMap<&str, &crate::conversation::ToolSpec> =
        HashMap::with_capacity(req.tools.len());

    if emit_client_tool_search {
        base_tool_ids.push(INTERACTIONS_CLIENT_TOOL_SEARCH_NAME.to_owned());
    }
    for spec in &req.tools {
        // I7: client tool_search forbids `defer_loading: true`; deferred tools are omitted
        // from eager `tools[]` and returned dynamically via Turn-2 `function_result.result`.
        if emit_client_tool_search && spec.exposure == crate::ToolExposure::Deferred {
            continue;
        }
        base_tool_ids.push(spec.name.clone());
        base_specs_by_name.entry(spec.name.as_str()).or_insert(spec);
    }

    // Collect discovered tool definitions from paired, completed InteractionsOutput items
    // so Kernel #7 (`select_turn3_top_level_tools`) can deterministically deduplicate base
    // tools and (under `PromoteTopLevel`) promote discovered tools without duplication.
    let mut discovered_tool_ids: Vec<ToolId> = Vec::new();
    let mut discovered_defs_by_name: HashMap<String, serde_json::Value> = HashMap::new();
    for item in &items {
        let ConversationItem::Discovery { item: disc } = item else {
            continue;
        };
        if disc.kind() != ToolSearchKind::InteractionsOutput || !disc.is_completed() {
            continue;
        }
        let Some(cid) = disc.call_id() else {
            continue;
        };
        if !paired_interactions_discovery_ids.contains(cid) || dropped_call_ids.contains(cid) {
            continue;
        }
        for tool in disc.tools() {
            for def in tool.callable_definitions() {
                if let Some(name) = def
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if !discovered_defs_by_name.contains_key(name) {
                        discovered_tool_ids.push(name.to_owned());
                        discovered_defs_by_name.insert(name.to_owned(), def.clone());
                    }
                }
            }
        }
    }

    // Kernel #7 (`I13`, `I14`): deterministic top-level `tools[]` selection (`TURN3_PROMOTE`).
    let selected_tool_ids =
        select_turn3_top_level_tools(&base_tool_ids, &discovered_tool_ids, turn3_promote_mode);

    let mut tools: Vec<InteractionTool> = Vec::with_capacity(selected_tool_ids.len() + 3);
    let mut mask = InteractionsToolMask::default();
    let mut has_file_ref = false;

    for id in &selected_tool_ids {
        if emit_client_tool_search && id.as_str() == INTERACTIONS_CLIENT_TOOL_SEARCH_NAME {
            mask.has_client_tool_search = true;
            tools.push(interactions_client_tool_search_declaration());
        } else if let Some(spec) = base_specs_by_name.get(id.as_str()) {
            mask.has_function = true;
            let params = rewrite_const_as_enum(&spec.parameters);
            if schema_mentions_file_reference(&params) {
                has_file_ref = true;
            }
            tools.push(InteractionTool::Function {
                name: spec.name.clone(),
                description: spec.description.clone(),
                parameters: Some(params),
                defer_loading: None,
            });
        } else if let Some(def) = discovered_defs_by_name.get(id.as_str()) {
            mask.has_function = true;
            let raw_params = def
                .get("parameters")
                .cloned()
                .filter(|v| v.is_object())
                .unwrap_or_else(|| serde_json::json!({"type": "object"}));
            let params = rewrite_const_as_enum(&raw_params);
            if schema_mentions_file_reference(&params) {
                has_file_ref = true;
            }
            let description = def
                .get("description")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            tools.push(InteractionTool::Function {
                name: id.as_str().to_owned(),
                description,
                parameters: Some(params),
                defer_loading: None,
            });
        }
    }

    if let Some(server_tools) = req.server_tools.as_deref() {
        for slug in server_tools {
            match slug.as_str() {
                "code_execution" => {
                    if !mask.has_code_execution {
                        mask.has_code_execution = true;
                        tools.push(InteractionTool::CodeExecution);
                    }
                }
                "google_search" => {
                    if !mask.has_google_search {
                        mask.has_google_search = true;
                        tools.push(InteractionTool::GoogleSearch);
                    }
                }
                "url_context" => {
                    if !mask.has_url_context {
                        mask.has_url_context = true;
                        tools.push(InteractionTool::UrlContext);
                    }
                }
                _ => {}
            }
        }
    }

    let mut gen_cfg = InteractionGenerationConfig {
        max_output_tokens: req.max_output_tokens,
        stop_sequences: req.stop_sequences.clone().unwrap_or_default(),
        ..Default::default()
    };

    if let Some(effort) = req.reasoning_effort {
        gen_cfg.thinking_level = Some(resolve_interactions_thinking_level(&model, effort));
        gen_cfg.thinking_summaries = Some(ThinkingSummaries::Auto);
    }

    if !tools.is_empty() {
        let (requested_mode, forced_fn) = match req.tool_choice.as_ref() {
            Some(ConversationToolChoice::Auto) | None => (InteractionToolChoiceMode::Auto, None),
            Some(ConversationToolChoice::None) => (InteractionToolChoiceMode::None, None),
            Some(ConversationToolChoice::Required) => (InteractionToolChoiceMode::Any, None),
            Some(ConversationToolChoice::Function(name)) => {
                (InteractionToolChoiceMode::Any, Some(name.clone()))
            }
        };
        let mut decision = resolve_interactions_tool_config(
            stream,
            mask,
            requested_mode,
            has_file_ref,
            false,
            true,
        );
        // N2 (`I7 ToolSearchDeclLegal`): actively enforce `decision.tool_search_valid` in
        // production lowering so `client` tool_search never ships alongside `defer_loading`
        // or server-side `tool_search`.
        if !decision.tool_search_valid {
            for tool in &mut tools {
                if let InteractionTool::Function { defer_loading, .. } = tool {
                    *defer_loading = None;
                }
            }
            tools.retain(|t| {
                !matches!(
                    t,
                    InteractionTool::ToolSearch { execution, .. }
                        if execution.as_deref() != Some(super::tool_search::CLIENT_EXECUTION)
                )
            });
            mask.has_defer_loading = false;
            mask.has_server_tool_search = false;
            decision = resolve_interactions_tool_config(
                stream,
                mask,
                requested_mode,
                has_file_ref,
                false,
                true,
            );
        }
        debug_assert!(decision.tool_search_valid);
        if let Some(fn_name) = forced_fn {
            gen_cfg.tool_choice = Some(InteractionToolChoice::allowed_function(fn_name));
        } else if req.tool_choice.is_some()
            || decision.tool_choice != InteractionToolChoiceMode::Auto
        {
            gen_cfg.tool_choice = Some(InteractionToolChoice::Mode(decision.tool_choice));
        }
        if decision.stream_function_call_arguments {
            gen_cfg.stream_function_call_arguments = Some(true);
        }
    }

    let generation_config = (!gen_cfg.is_empty()).then_some(gen_cfg);

    let response_format = if tools.is_empty() {
        req.json_schema.as_ref().map(|schema| {
            serde_json::json!({
                "type": "text",
                "mime_type": "application/json",
                "schema": rewrite_const_as_enum(schema),
            })
        })
    } else {
        None
    };

    InteractionsRequest {
        model,
        input: steps,
        store: false,
        stream,
        system_instruction,
        tools,
        generation_config,
        response_format,
    }
}

fn content_parts_to_interactions(parts: &[ContentPart]) -> Vec<InteractionContent> {
    parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => {
                (!text.is_empty()).then(|| InteractionContent::text(text.as_ref()))
            }
            ContentPart::Image { url } => Some(image_content_or_fallback(url)),
        })
        .collect()
}

fn image_content_or_fallback(url: &str) -> InteractionContent {
    if let Some(rest) = url.strip_prefix("data:") {
        if let Some((mime_type, data)) = rest.split_once(";base64,") {
            if !mime_type.is_empty() && !data.is_empty() {
                return InteractionContent::Image {
                    data: Some(data.to_owned()),
                    uri: None,
                    mime_type: Some(mime_type.to_owned()),
                };
            }
        }
        return InteractionContent::text(format!("[invalid image: {url}]"));
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return InteractionContent::Image {
            data: None,
            uri: Some(url.to_owned()),
            mime_type: None,
        };
    }
    InteractionContent::text(format!("[invalid image: {url}]"))
}

fn parse_tool_call_arguments(arguments: &str, tool_name: &str) -> serde_json::Value {
    if arguments.trim().is_empty() {
        return serde_json::json!({});
    }
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(value) if value.is_object() => value,
        Ok(value) => {
            tracing::warn!(
                tool = %tool_name,
                %value,
                "interactions tool_call arguments parsed to a non-object JSON value; substituting empty object"
            );
            serde_json::json!({})
        }
        Err(err) => {
            tracing::warn!(
                tool = %tool_name,
                "unparseable interactions tool_call arguments; substituting empty object: {err}"
            );
            serde_json::json!({})
        }
    }
}

fn function_name_for_result(items: &[ConversationItem], tool_call_id: &str) -> String {
    items
        .iter()
        .find_map(|item| match item {
            ConversationItem::Assistant(a) => a
                .tool_calls
                .iter()
                .find(|tc| tc.id.as_ref() == tool_call_id)
                .map(|tc| tc.name.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

fn function_result_payload(content: &str, is_error: bool) -> serde_json::Value {
    let parsed = serde_json::from_str::<serde_json::Value>(content).ok();
    if is_error {
        return serde_json::json!({
            "error": parsed.unwrap_or_else(|| serde_json::Value::String(content.to_owned()))
        });
    }
    match parsed {
        Some(serde_json::Value::Object(map)) => serde_json::Value::Object(map),
        Some(other) => serde_json::json!({ "output": other }),
        None => serde_json::json!({ "output": content }),
    }
}

fn schema_mentions_file_reference(schema: &serde_json::Value) -> bool {
    match schema {
        serde_json::Value::String(s) => s == "file_reference",
        serde_json::Value::Array(arr) => arr.iter().any(schema_mentions_file_reference),
        serde_json::Value::Object(map) => map
            .iter()
            .any(|(k, v)| k == "file_reference" || schema_mentions_file_reference(v)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{
        AssistantItem, BackendToolCallItem, BackendToolKind, ConversationItem,
        ConversationToolChoice, GeminiCodeExecutionItem, GeminiInteractionsServerToolItem,
        ToolCall, ToolResultItem, ToolSpec,
    };
    use crate::interactions::{
        InteractionErrorBody, InteractionTool, InteractionToolChoice, InteractionUsage, Step,
    };
    use proptest::prelude::*;
    use serde_json::json;
    use std::sync::Arc;

    // -------------------------------------------------------------------------
    // Wire schema tests (`I1`, `I3`, optional signatures, usage, errors)
    // -------------------------------------------------------------------------

    #[test]
    fn wire_request_enforces_stateless_and_omits_previous_interaction_id() {
        let mut req = ConversationRequest::from_items(vec![ConversationItem::user("hello")]);
        req.model = Some("gemini-helium".to_owned());
        let wire = build_interactions_request(&req);
        let value = serde_json::to_value(&wire).expect("serialize request");
        assert_eq!(value.get("store"), Some(&json!(false)));
        assert!(value.get("previous_interaction_id").is_none());
        assert_eq!(value.get("model"), Some(&json!("gemini-helium")));
    }

    #[test]
    fn wire_request_aliases_deprecated_gemini_4_argon_to_carbon() {
        assert_eq!(
            canonical_interactions_model_slug("gemini-4-argon"),
            "gemini-4-carbon"
        );
        assert_eq!(
            canonical_interactions_model_slug("models/gemini-4-argon"),
            "models/gemini-4-carbon"
        );
        let mut req = ConversationRequest::from_items(vec![ConversationItem::user("hi")]);
        req.model = Some("gemini-4-argon".to_owned());
        let wire = build_interactions_request(&req);
        assert_eq!(wire.model, "gemini-4-carbon");
    }

    #[test]
    fn wire_function_call_and_result_round_trip_optional_signature() {
        let fc = Step::FunctionCall {
            id: Some("call_1".to_owned()),
            name: "read_file".to_owned(),
            arguments: json!({"path": "a.rs"}),
            signature: Some("sig_fc_1".to_owned()),
        };
        let fr = Step::FunctionResult {
            call_id: "call_1".to_owned(),
            name: Some("read_file".to_owned()),
            result: json!({"content": "ok"}),
            is_error: Some(false),
            signature: Some("sig_fr_1".to_owned()),
        };
        let fc_json = serde_json::to_value(&fc).expect("serialize fc");
        let fr_json = serde_json::to_value(&fr).expect("serialize fr");
        assert_eq!(fc_json.get("type"), Some(&json!("function_call")));
        assert_eq!(fc_json.get("signature"), Some(&json!("sig_fc_1")));
        assert_eq!(fr_json.get("type"), Some(&json!("function_result")));
        assert_eq!(fr_json.get("signature"), Some(&json!("sig_fr_1")));
        assert_eq!(serde_json::from_value::<Step>(fc_json).unwrap(), fc);
        assert_eq!(serde_json::from_value::<Step>(fr_json).unwrap(), fr);
    }

    #[test]
    fn wire_usage_prefers_total_fields_and_falls_back_to_legacy_names() {
        let primary: InteractionUsage = serde_json::from_value(json!({
            "total_input_tokens": 79,
            "initial_input_tokens": 79,
            "input_tokens_by_modality": [{"modality": "text", "tokens": 79}],
            "total_cached_tokens": 40,
            "total_output_tokens": 66,
            "output_tokens_by_modality": [{"modality": "text", "tokens": 66}],
            "total_tool_use_tokens": 111,
            "tool_use_tokens_by_modality": [{"modality": "text", "tokens": 111}],
            "total_thought_tokens": 0,
            "total_tokens": 256
        }))
        .unwrap();
        let u = primary.to_token_usage();
        assert_eq!(u.prompt_tokens, 190);
        assert_eq!(u.cached_prompt_tokens, 40);
        assert_eq!(u.reasoning_tokens, 0);
        assert_eq!(u.completion_tokens, 66);
        assert_eq!(u.total_tokens, 256);

        let fallback: InteractionUsage = serde_json::from_value(json!({
            "input_tokens": 50,
            "tool_use_input_tokens": 10,
            "output_tokens": 20,
            "thoughts_tokens": 5,
            "total_tokens": 85
        }))
        .unwrap();
        let uf = fallback.to_token_usage();
        assert_eq!(uf.prompt_tokens, 60);
        assert_eq!(uf.reasoning_tokens, 5);
        assert_eq!(uf.completion_tokens, 25);
        assert_eq!(uf.total_tokens, 85);
    }

    #[test]
    fn wire_error_body_parses_first_party_shape() {
        let body: InteractionErrorBody = serde_json::from_value(json!({
            "error": {
                "message": "Your prepayment credits are depleted.",
                "code": "payment_required"
            }
        }))
        .unwrap();
        assert_eq!(body.error.code.as_deref(), Some("payment_required"));
        assert_eq!(
            body.error.message.as_deref(),
            Some("Your prepayment credits are depleted.")
        );
    }

    // -------------------------------------------------------------------------
    // Kernel #1 tests (`I4`: resolve_interactions_thinking_level)
    // -------------------------------------------------------------------------

    #[test]
    fn kernel1_thinking_level_bounds_per_model() {
        // gemini-helium: 5 levels minimal..=xhigh
        assert_eq!(
            resolve_interactions_thinking_level("gemini-helium", ReasoningEffort::Minimal),
            InteractionsThinkingLevel::Minimal
        );
        assert_eq!(
            resolve_interactions_thinking_level("gemini-helium", ReasoningEffort::None),
            InteractionsThinkingLevel::Minimal
        );
        assert_eq!(
            resolve_interactions_thinking_level("gemini-helium", ReasoningEffort::Low),
            InteractionsThinkingLevel::Low
        );
        assert_eq!(
            resolve_interactions_thinking_level("gemini-helium", ReasoningEffort::Medium),
            InteractionsThinkingLevel::Medium
        );
        assert_eq!(
            resolve_interactions_thinking_level("gemini-helium", ReasoningEffort::High),
            InteractionsThinkingLevel::High
        );
        assert_eq!(
            resolve_interactions_thinking_level("gemini-helium", ReasoningEffort::Xhigh),
            InteractionsThinkingLevel::Xhigh
        );
        assert_eq!(
            resolve_interactions_thinking_level("gemini-helium", ReasoningEffort::Max),
            InteractionsThinkingLevel::Xhigh
        );

        // gemini-4-neon / gemini-4-hydrogen: 4 levels low..=xhigh (no minimal)
        for m in ["gemini-4-neon", "gemini-4-hydrogen"] {
            assert_eq!(
                resolve_interactions_thinking_level(m, ReasoningEffort::Minimal),
                InteractionsThinkingLevel::Low
            );
            assert_eq!(
                resolve_interactions_thinking_level(m, ReasoningEffort::Xhigh),
                InteractionsThinkingLevel::Xhigh
            );
        }

        // gemini-4-carbon / gemini-4-argon / gemini-3.8-flash: 3 levels low..=high
        for m in ["gemini-4-carbon", "gemini-4-argon", "gemini-3.8-flash"] {
            assert_eq!(
                resolve_interactions_thinking_level(m, ReasoningEffort::Minimal),
                InteractionsThinkingLevel::Low
            );
            assert_eq!(
                resolve_interactions_thinking_level(m, ReasoningEffort::Low),
                InteractionsThinkingLevel::Low
            );
            assert_eq!(
                resolve_interactions_thinking_level(m, ReasoningEffort::Medium),
                InteractionsThinkingLevel::Medium
            );
            assert_eq!(
                resolve_interactions_thinking_level(m, ReasoningEffort::High),
                InteractionsThinkingLevel::High
            );
            assert_eq!(
                resolve_interactions_thinking_level(m, ReasoningEffort::Xhigh),
                InteractionsThinkingLevel::High
            );
        }
    }

    // -------------------------------------------------------------------------
    // Kernel #2 tests (`I5`, `I6`, `I7`: resolve_interactions_tool_config)
    // -------------------------------------------------------------------------

    #[test]
    fn kernel2_tool_config_enforces_stream_args_validated_and_ts_legality() {
        let fn_only = InteractionsToolMask {
            has_function: true,
            ..Default::default()
        };
        // Legal streaming args with pure function tools upgrades auto -> validated
        let d = resolve_interactions_tool_config(
            true,
            fn_only,
            InteractionToolChoiceMode::Auto,
            false,
            true,
            true,
        );
        assert!(d.stream_function_call_arguments);
        assert_eq!(d.tool_choice, InteractionToolChoiceMode::Validated);
        assert!(d.tool_search_valid);

        // Builtin tool present -> stream_args forbidden, builtin+fn upgrades auto -> validated
        let builtin_fn = InteractionsToolMask {
            has_function: true,
            has_code_execution: true,
            ..Default::default()
        };
        let d_bi = resolve_interactions_tool_config(
            true,
            builtin_fn,
            InteractionToolChoiceMode::Auto,
            false,
            true,
            true,
        );
        assert!(!d_bi.stream_function_call_arguments);
        assert_eq!(d_bi.tool_choice, InteractionToolChoiceMode::Validated);

        // Client tool_search with conservative ts_counts_non_func=true -> stream_args forbidden
        let cli_ts = InteractionsToolMask {
            has_function: true,
            has_client_tool_search: true,
            ..Default::default()
        };
        let d_ts = resolve_interactions_tool_config(
            true,
            cli_ts,
            InteractionToolChoiceMode::Validated,
            false,
            true,
            true,
        );
        assert!(!d_ts.stream_function_call_arguments);
        assert!(d_ts.tool_search_valid);

        // Non-streaming or tool_choice=none or file_ref -> stream_args forbidden
        assert!(
            !resolve_interactions_tool_config(
                false,
                fn_only,
                InteractionToolChoiceMode::Validated,
                false,
                true,
                true,
            )
            .stream_function_call_arguments
        );
        assert!(
            !resolve_interactions_tool_config(
                true,
                fn_only,
                InteractionToolChoiceMode::None,
                false,
                true,
                true,
            )
            .stream_function_call_arguments
        );
        assert!(
            !resolve_interactions_tool_config(
                true,
                fn_only,
                InteractionToolChoiceMode::Validated,
                true,
                true,
                true,
            )
            .stream_function_call_arguments
        );

        // I7: client tool_search + defer_loading=true is invalid
        let bad_defer = InteractionsToolMask {
            has_client_tool_search: true,
            has_defer_loading: true,
            ..Default::default()
        };
        assert!(
            !resolve_interactions_tool_config(
                true,
                bad_defer,
                InteractionToolChoiceMode::Auto,
                false,
                false,
                true,
            )
            .tool_search_valid
        );

        // I7: client tool_search + server tool_search is invalid
        let bad_dual = InteractionsToolMask {
            has_client_tool_search: true,
            has_server_tool_search: true,
            ..Default::default()
        };
        assert!(
            !resolve_interactions_tool_config(
                true,
                bad_dual,
                InteractionToolChoiceMode::Auto,
                false,
                false,
                true,
            )
            .tool_search_valid
        );
    }

    // -------------------------------------------------------------------------
    // Kernel #3 tests (`I10`, `I11`: project_interactions_thought)
    // -------------------------------------------------------------------------

    #[test]
    fn kernel3_thought_projection_enforces_backend_and_non_empty_sig() {
        let default_policy = ThoughtReplayPolicy::default();
        // Default policy: Passthrough for Google-to-Google Interactions + strip_summary=true (I17)
        // + gc_sig_compat=false (I10) + foreign_fc_policy=SkipSentinel (I15).
        assert_eq!(
            project_interactions_thought(
                Some("gemini-helium"),
                Some(ApiBackend::Interactions),
                "gemini-helium",
                true,
                true,
                false,
                default_policy,
            ),
            ThoughtAction::ReplayWithSignature {
                include_summary: false
            }
        );
        // Cross-model Google-to-Google Interactions passthrough preserves signature
        assert_eq!(
            project_interactions_thought(
                Some("gemini-4-carbon"),
                Some(ApiBackend::Interactions),
                "gemini-helium",
                true,
                true,
                true,
                default_policy,
            ),
            ThoughtAction::ReplayWithSignature {
                include_summary: false
            }
        );

        // Explicit strip_summary=false + StripOmit regime
        let keep_summary_strip_omit = ThoughtReplayPolicy {
            gc_sig_compat: false,
            strip_summary: false,
            cross_model_sig: CrossModelSigPolicy::StripOmit,
            foreign_fc_policy: ForeignFcPolicy::SkipSentinel,
        };
        assert_eq!(
            project_interactions_thought(
                Some("gemini-helium"),
                Some(ApiBackend::Interactions),
                "gemini-helium",
                true,
                true,
                false,
                keep_summary_strip_omit,
            ),
            ThoughtAction::ReplayWithSignature {
                include_summary: true
            }
        );

        // I10: Same model + GenerateContent backend with GC_SIG_COMPAT=false -> never leaks GC sig!
        // On text-only turn -> Omit; on function_call turn (I15) -> SkipSentinel (never unsigned call!)
        assert_eq!(
            project_interactions_thought(
                Some("gemini-4-carbon"),
                Some(ApiBackend::GenerateContent),
                "gemini-4-carbon",
                true,
                true,
                false,
                default_policy,
            ),
            ThoughtAction::Omit
        );
        assert_eq!(
            project_interactions_thought(
                Some("gemini-4-carbon"),
                Some(ApiBackend::GenerateContent),
                "gemini-4-carbon",
                true,
                true,
                true,
                default_policy,
            ),
            ThoughtAction::ReplayWithSkipSentinel {
                include_summary: false
            }
        );

        // I15: DropOrCompact policy on unsigned function_call turn -> DropOrCompactTurn
        let drop_fc_pol = ThoughtReplayPolicy {
            foreign_fc_policy: ForeignFcPolicy::DropOrCompact,
            ..Default::default()
        };
        assert_eq!(
            project_interactions_thought(
                Some("gemini-4-carbon"),
                Some(ApiBackend::GenerateContent),
                "gemini-4-carbon",
                true,
                true,
                true,
                drop_fc_pol,
            ),
            ThoughtAction::DropOrCompactTurn
        );

        // I11: Empty/stripped signature on text-only turn -> Omit (never emit empty sig!)
        assert_eq!(
            project_interactions_thought(
                Some("gemini-helium"),
                Some(ApiBackend::Interactions),
                "gemini-helium",
                false,
                true,
                false,
                default_policy,
            ),
            ThoughtAction::Omit
        );

        // Cross-model text-only turn under StripOmit -> Omit
        assert_eq!(
            project_interactions_thought(
                Some("gemini-helium"),
                Some(ApiBackend::Interactions),
                "gemini-4-carbon",
                true,
                true,
                false,
                keep_summary_strip_omit,
            ),
            ThoughtAction::Omit
        );

        // SkipSentinel emits sentinel when foreign/missing sig under SkipSentinel policy
        let sentinel_pol = ThoughtReplayPolicy {
            cross_model_sig: CrossModelSigPolicy::SkipSentinel,
            ..Default::default()
        };
        assert_eq!(
            project_interactions_thought(
                Some("gemini-helium"),
                Some(ApiBackend::Interactions),
                "gemini-4-carbon",
                true,
                true,
                false,
                sentinel_pol,
            ),
            ThoughtAction::ReplayWithSkipSentinel {
                include_summary: false
            }
        );
    }

    // -------------------------------------------------------------------------
    // Kernel #4 tests (`I12`, `H2`: project_server_tool_carrier)
    // -------------------------------------------------------------------------

    #[test]
    fn kernel4_server_tool_carrier_partitions_backends_and_regimes() {
        // H2: GeminiCodeExecution never rides on Interactions, even same model
        assert_eq!(
            project_server_tool_carrier(
                GeminiServerToolKind::GenerateContentCodeExecution,
                "gemini-4-carbon",
                ApiBackend::Interactions,
                "gemini-4-carbon",
                ServerToolReplayRegime::VerbatimWithSig,
            ),
            ServerToolDecision::DropForeign
        );
        // H2: GeminiInteractionsServerTool never rides on GenerateContent, even same model
        assert_eq!(
            project_server_tool_carrier(
                GeminiServerToolKind::InteractionsServerTool,
                "gemini-4-carbon",
                ApiBackend::GenerateContent,
                "gemini-4-carbon",
                ServerToolReplayRegime::VerbatimWithSig,
            ),
            ServerToolDecision::DropForeign
        );
        // Same backend + same model obeys regime
        assert_eq!(
            project_server_tool_carrier(
                GeminiServerToolKind::InteractionsServerTool,
                "gemini-helium",
                ApiBackend::Interactions,
                "gemini-helium",
                ServerToolReplayRegime::VerbatimWithSig,
            ),
            ServerToolDecision::ReplayVerbatimWithSig
        );
        assert_eq!(
            project_server_tool_carrier(
                GeminiServerToolKind::InteractionsServerTool,
                "gemini-helium",
                ApiBackend::Interactions,
                "gemini-helium",
                ServerToolReplayRegime::StripSig,
            ),
            ServerToolDecision::ReplayStripSig
        );
        assert_eq!(
            project_server_tool_carrier(
                GeminiServerToolKind::InteractionsServerTool,
                "gemini-helium",
                ApiBackend::Interactions,
                "gemini-helium",
                ServerToolReplayRegime::OmitSteps,
            ),
            ServerToolDecision::Omit
        );
        // Foreign model -> DropForeign
        assert_eq!(
            project_server_tool_carrier(
                GeminiServerToolKind::InteractionsServerTool,
                "gemini-helium",
                ApiBackend::Interactions,
                "gemini-4-carbon",
                ServerToolReplayRegime::VerbatimWithSig,
            ),
            ServerToolDecision::DropForeign
        );
    }

    // -------------------------------------------------------------------------
    // Kernel #7 tests (`I13`, `I14`: select_turn3_top_level_tools)
    // -------------------------------------------------------------------------

    #[test]
    fn kernel7_turn3_top_level_tools_history_only_and_promote_dedup() {
        let base = vec!["tool_search".to_owned(), "read_file".to_owned()];
        let disc = vec![
            "read_file".to_owned(),
            "get_billing".to_owned(),
            "get_billing".to_owned(),
            "list_invoices".to_owned(),
        ];
        // HistoryOnly keeps base_tools only (never promotes discovered)
        assert_eq!(
            select_turn3_top_level_tools(&base, &disc, Turn3PromoteMode::HistoryOnly),
            vec!["tool_search".to_owned(), "read_file".to_owned()]
        );
        // PromoteTopLevel appends new discovered tools without duplicates in deterministic order
        assert_eq!(
            select_turn3_top_level_tools(&base, &disc, Turn3PromoteMode::PromoteTopLevel),
            vec![
                "tool_search".to_owned(),
                "read_file".to_owned(),
                "get_billing".to_owned(),
                "list_invoices".to_owned(),
            ]
        );
    }

    // -------------------------------------------------------------------------
    // Lowering integration tests (`build_interactions_request`)
    // -------------------------------------------------------------------------

    #[test]
    fn lowering_builds_stateless_steps_tools_thought_and_server_tools() {
        let mut req = ConversationRequest::from_items(vec![
            ConversationItem::system("Be concise."),
            ConversationItem::user("Run python"),
            ConversationItem::Reasoning(crate::conversation::ReasoningItemStore {
                item: crate::rs::ReasoningItem {
                    id: Some(String::new()),
                    summary: vec![crate::rs::SummaryPart::SummaryText(
                        crate::rs::SummaryTextContent {
                            text: "thinking".to_owned(),
                        },
                    )],
                    content: None,
                    encrypted_content: Some("sig_t1".to_owned()),
                    status: None,
                },
                mint_tag: None,
                source_backend: Some(ApiBackend::Interactions),
                redacted_thinking: None,
            }),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::GeminiCodeExecution(GeminiCodeExecutionItem {
                    id: "gc_1".to_owned(),
                    model_id: "gemini-helium".to_owned(),
                    parts: vec![crate::gemini::Part::text("foreign gc")],
                }),
            }),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::GeminiInteractionsServerTool(
                    GeminiInteractionsServerToolItem {
                        id: "ist_1".to_owned(),
                        model_id: "gemini-helium".to_owned(),
                        steps: vec![Step::CodeExecutionCall {
                            id: Some("ce_1".to_owned()),
                            arguments: json!({"language": "python", "code": "print(1)"}),
                            signature: Some("sig_ce".to_owned()),
                        }],
                    },
                ),
            }),
            ConversationItem::Assistant(AssistantItem {
                content: Arc::from("Calling helper"),
                tool_calls: vec![ToolCall {
                    namespace: None,
                    id: Arc::from("call_1"),
                    name: "helper".to_owned(),
                    arguments: Arc::from(r#"{"x":1}"#),
                }],
                model_id: Some("gemini-helium".to_owned()),
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::ToolResult(ToolResultItem {
                tool_call_id: "call_1".to_owned(),
                content: Arc::from("42"),
                is_error: false,
                images: vec![],
                repair: None,
            }),
        ]);
        req.model = Some("gemini-helium".to_owned());
        req.reasoning_effort = Some(ReasoningEffort::Xhigh);
        req.tools = vec![ToolSpec {
            name: "helper".to_owned(),
            description: Some("help".to_owned()),
            parameters: json!({"type": "object", "properties": {"x": {"const": 1}}}),
            exposure: Default::default(),
            namespace: None,
        }];
        req.server_tools = Some(vec!["code_execution".to_owned()]);
        req.tool_choice = Some(ConversationToolChoice::Auto);

        let wire = build_interactions_request(&req);
        assert!(!wire.store);
        assert_eq!(wire.system_instruction.as_deref(), Some("Be concise."));
        assert_eq!(
            wire.generation_config.as_ref().and_then(|g| g.thinking_level),
            Some(InteractionsThinkingLevel::Xhigh)
        );
        // Combined builtin + function -> validated tool_choice, stream_function_call_arguments disabled
        assert_eq!(
            wire.generation_config
                .as_ref()
                .and_then(|g| g.tool_choice.clone()),
            Some(InteractionToolChoice::validated())
        );
        assert_ne!(
            wire.generation_config
                .as_ref()
                .and_then(|g| g.stream_function_call_arguments),
            Some(true)
        );
        // Foreign GeminiCodeExecution must NOT be replayed; GeminiInteractionsServerTool MUST be replayed with sig
        assert!(wire.input.iter().any(|s| matches!(
            s,
            Step::CodeExecutionCall {
                signature: Some(sig),
                ..
            } if sig == "sig_ce"
        )));
        assert!(wire.input.iter().any(|s| matches!(
            s,
            Step::FunctionCall { name, .. } if name == "helper"
        )));
        assert!(wire.input.iter().any(|s| matches!(
            s,
            Step::FunctionResult { call_id, .. } if call_id == "call_1"
        )));
        // Tool list includes function (const rewritten to enum) and code_execution
        assert!(wire.tools.iter().any(|t| matches!(t, InteractionTool::CodeExecution)));
        assert!(wire.tools.iter().any(|t| matches!(
            t,
            InteractionTool::Function { name, parameters: Some(p), .. }
                if name == "helper" && p.to_string().contains("\"enum\"")
        )));
    }

    #[test]
    fn lowering_never_emits_empty_thought_signature() {
        let mut req = ConversationRequest::from_items(vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(
                crate::rs::ReasoningItem {
                    id: Some(String::new()),
                    summary: vec![crate::rs::SummaryPart::SummaryText(
                        crate::rs::SummaryTextContent {
                            text: "stripped".to_owned(),
                        },
                    )],
                    content: None,
                    encrypted_content: None,
                    status: None,
                }
                .into(),
            ),
            ConversationItem::Assistant(AssistantItem {
                content: Arc::from("answer"),
                tool_calls: vec![],
                model_id: Some("gemini-helium".to_owned()),
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::user("next"),
        ]);
        req.model = Some("gemini-helium".to_owned());
        let wire = build_interactions_request(&req);
        for step in &wire.input {
            if let Step::Thought { signature, .. } = step {
                assert!(
                    signature.as_deref().is_some_and(|s| !s.is_empty()),
                    "I11 violation: empty signature emitted on Thought step"
                );
            }
        }
    }

    #[test]
    fn lowering_enforces_i15_no_unsigned_function_call_and_i17_strip_summary_default() {
        // I15: assistant with function_call and no preceding Reasoning gets SkipSentinel thought
        let mut req_no_reasoning = ConversationRequest::from_items(vec![
            ConversationItem::user("check"),
            ConversationItem::Assistant(AssistantItem {
                content: Arc::from(""),
                tool_calls: vec![ToolCall {
                    namespace: None,
                    id: Arc::from("call_u1"),
                    name: "get_weather".to_owned(),
                    arguments: Arc::from(r#"{"city":"Tokyo"}"#),
                }],
                model_id: Some("gpt-5".to_owned()),
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::ToolResult(ToolResultItem {
                tool_call_id: "call_u1".to_owned(),
                content: Arc::from("sunny"),
                is_error: false,
                images: vec![],
                repair: None,
            }),
        ]);
        req_no_reasoning.model = Some("gemini-helium".to_owned());
        let wire = build_interactions_request(&req_no_reasoning);
        let fc_idx = wire
            .input
            .iter()
            .position(|s| matches!(s, Step::FunctionCall { .. }))
            .expect("function_call step present");
        assert!(fc_idx > 0);
        assert!(matches!(
            wire.input.get(fc_idx - 1),
            Some(Step::Thought {
                signature: Some(sig),
                summary,
            }) if sig == SKIP_THOUGHT_SIGNATURE_VALIDATOR && summary.is_empty()
        ));

        // I17: default strip_summary=true omits summary while preserving real signature
        let mut req_with_summary = ConversationRequest::from_items(vec![
            ConversationItem::user("hi"),
            ConversationItem::Reasoning(crate::conversation::ReasoningItemStore {
                item: crate::rs::ReasoningItem {
                    id: Some(String::new()),
                    summary: vec![crate::rs::SummaryPart::SummaryText(
                        crate::rs::SummaryTextContent {
                            text: "human readable thought".to_owned(),
                        },
                    )],
                    content: None,
                    encrypted_content: Some("SIG_REAL".to_owned()),
                    status: None,
                },
                mint_tag: None,
                source_backend: Some(ApiBackend::Interactions),
                redacted_thinking: None,
            }),
            ConversationItem::Assistant(AssistantItem {
                content: Arc::from("ok"),
                tool_calls: vec![],
                model_id: Some("gemini-4-carbon".to_owned()),
                model_fingerprint: None,
                reasoning_effort: None,
            }),
        ]);
        req_with_summary.model = Some("gemini-helium".to_owned());
        let wire_s = build_interactions_request(&req_with_summary);
        assert!(wire_s.input.iter().any(|s| matches!(
            s,
            Step::Thought {
                signature: Some(sig),
                summary,
            } if sig == "SIG_REAL" && summary.is_empty()
        )));
    }

    // -------------------------------------------------------------------------
    // Proptests for pure kernels #1, #2, #3, #4, #7
    // -------------------------------------------------------------------------

    fn arb_effort() -> impl Strategy<Value = ReasoningEffort> {
        prop_oneof![
            Just(ReasoningEffort::None),
            Just(ReasoningEffort::Minimal),
            Just(ReasoningEffort::Low),
            Just(ReasoningEffort::Medium),
            Just(ReasoningEffort::High),
            Just(ReasoningEffort::Xhigh),
            Just(ReasoningEffort::Max),
            Just(ReasoningEffort::Ultra),
        ]
    }

    fn arb_choice() -> impl Strategy<Value = InteractionToolChoiceMode> {
        prop_oneof![
            Just(InteractionToolChoiceMode::Auto),
            Just(InteractionToolChoiceMode::Any),
            Just(InteractionToolChoiceMode::None),
            Just(InteractionToolChoiceMode::Validated),
        ]
    }

    proptest! {
        #[test]
        fn prop_kernel1_thinking_level_always_in_model_bounds(
            model in prop_oneof![
                Just("gemini-helium"),
                Just("gemini-4-neon"),
                Just("gemini-4-hydrogen"),
                Just("gemini-4-carbon"),
                Just("gemini-4-argon"),
                Just("gemini-3.8-flash"),
            ],
            effort in arb_effort(),
        ) {
            let level = resolve_interactions_thinking_level(model, effort);
            match model {
                "gemini-helium" => {
                    if effort == ReasoningEffort::Xhigh {
                        prop_assert_eq!(level, InteractionsThinkingLevel::Xhigh);
                    }
                }
                "gemini-4-neon" | "gemini-4-hydrogen" => {
                    prop_assert_ne!(level, InteractionsThinkingLevel::Minimal);
                }
                "gemini-4-carbon" | "gemini-4-argon" | "gemini-3.8-flash" => {
                    prop_assert_ne!(level, InteractionsThinkingLevel::Minimal);
                    prop_assert_ne!(level, InteractionsThinkingLevel::Xhigh);
                }
                _ => unreachable!(),
            }
        }

        #[test]
        fn prop_kernel2_invariants_i5_i6_i7(
            stream in any::<bool>(),
            has_function in any::<bool>(),
            has_code_execution in any::<bool>(),
            has_google_search in any::<bool>(),
            has_url_context in any::<bool>(),
            has_mcp_server in any::<bool>(),
            has_client_tool_search in any::<bool>(),
            has_server_tool_search in any::<bool>(),
            has_defer_loading in any::<bool>(),
            requested_choice in arb_choice(),
            has_file_ref in any::<bool>(),
            want_stream_args in any::<bool>(),
            ts_counts_non_func in any::<bool>(),
        ) {
            let mask = InteractionsToolMask {
                has_function,
                has_code_execution,
                has_google_search,
                has_url_context,
                has_mcp_server,
                has_client_tool_search,
                has_server_tool_search,
                has_defer_loading,
            };
            let d = resolve_interactions_tool_config(
                stream,
                mask,
                requested_choice,
                has_file_ref,
                want_stream_args,
                ts_counts_non_func,
            );
            // I5
            if d.stream_function_call_arguments {
                prop_assert!(stream);
                prop_assert!(want_stream_args);
                prop_assert_ne!(requested_choice, InteractionToolChoiceMode::None);
                prop_assert!(!has_file_ref);
                prop_assert!(!mask.has_builtin());
                prop_assert!(!has_mcp_server);
                prop_assert!(!has_server_tool_search);
                if ts_counts_non_func {
                    prop_assert!(!has_client_tool_search);
                }
            }
            // I6
            if mask.has_builtin() && has_function {
                prop_assert_ne!(d.tool_choice, InteractionToolChoiceMode::Auto);
            }
            // I7
            if has_client_tool_search && (has_defer_loading || has_server_tool_search) {
                prop_assert!(!d.tool_search_valid);
            }
        }

        #[test]
        fn prop_kernel7_no_duplicate_tools(
            base in prop::collection::vec("[a-z_]{1,8}", 0..6),
            disc in prop::collection::vec("[a-z_]{1,8}", 0..6),
            promote in any::<bool>(),
        ) {
            let mode = if promote {
                Turn3PromoteMode::PromoteTopLevel
            } else {
                Turn3PromoteMode::HistoryOnly
            };
            let out = select_turn3_top_level_tools(&base, &disc, mode);
            let unique: std::collections::HashSet<&String> = out.iter().collect();
            prop_assert_eq!(out.len(), unique.len());
            if !promote {
                for item in &out {
                    prop_assert!(base.contains(item));
                }
            } else {
                for item in &disc {
                    prop_assert!(out.contains(item));
                }
            }
        }

        #[test]
        fn prop_kernel3_thought_invariants_i10_i11_i15_i17(
            owner in prop_oneof![
                Just(None),
                Just(Some("gemini-4-carbon")),
                Just(Some("gemini-4-argon")),
                Just(Some("gemini-helium")),
                Just(Some("claude-opus-4-6")),
                Just(Some("gpt-5.4")),
                Just(Some("grok-4")),
            ],
            src_backend in prop_oneof![
                Just(None),
                Just(Some(ApiBackend::Interactions)),
                Just(Some(ApiBackend::GenerateContent)),
                Just(Some(ApiBackend::Messages)),
                Just(Some(ApiBackend::Responses)),
                Just(Some(ApiBackend::ChatCompletions)),
            ],
            target_model in prop_oneof![
                Just("gemini-4-carbon"),
                Just("gemini-4-argon"),
                Just("gemini-helium"),
            ],
            has_sig in any::<bool>(),
            has_summary in any::<bool>(),
            turn_has_fc in any::<bool>(),
            gc_sig_compat in any::<bool>(),
            strip_summary in any::<bool>(),
            cross_model_sig in prop_oneof![
                Just(CrossModelSigPolicy::Passthrough),
                Just(CrossModelSigPolicy::StripOmit),
                Just(CrossModelSigPolicy::SkipSentinel),
            ],
            foreign_fc_policy in prop_oneof![
                Just(ForeignFcPolicy::SkipSentinel),
                Just(ForeignFcPolicy::DropOrCompact),
            ],
        ) {
            let policy = ThoughtReplayPolicy {
                gc_sig_compat,
                strip_summary,
                cross_model_sig,
                foreign_fc_policy,
            };
            let action = project_interactions_thought(
                owner,
                src_backend.clone(),
                target_model,
                has_sig,
                has_summary,
                turn_has_fc,
                policy,
            );
            let owner_is_gemini = owner.is_some_and(|o| o.contains("gemini"));
            if let ThoughtAction::ReplayWithSignature { include_summary } = action {
                // I10 + I11: never replay signature without sig, without Gemini owner, or from foreign backend.
                prop_assert!(has_sig);
                prop_assert!(owner_is_gemini);
                let backend_ok = matches!(src_backend, Some(ApiBackend::Interactions))
                    || (matches!(src_backend, Some(ApiBackend::GenerateContent)) && gc_sig_compat);
                prop_assert!(backend_ok);
                // I17: strip_summary=true always suppresses summary.
                if strip_summary {
                    prop_assert!(!include_summary);
                }
            }
            if let ThoughtAction::ReplayWithSkipSentinel { include_summary } = action {
                if strip_summary {
                    prop_assert!(!include_summary);
                }
            }
            // I15: function_call turns must never omit preceding thought.
            if turn_has_fc {
                prop_assert_ne!(action, ThoughtAction::Omit);
            }
        }

        #[test]
        fn prop_kernel4_server_tool_carrier_invariants_i12_h2(
            carrier in prop_oneof![
                Just(GeminiServerToolKind::GenerateContentCodeExecution),
                Just(GeminiServerToolKind::InteractionsServerTool),
            ],
            owner in prop_oneof![
                Just("gemini-4-carbon"),
                Just("gemini-4-argon"),
                Just("gemini-helium"),
                Just("claude-opus-4-6"),
            ],
            target_backend in prop_oneof![
                Just(ApiBackend::Interactions),
                Just(ApiBackend::GenerateContent),
                Just(ApiBackend::Responses),
                Just(ApiBackend::Messages),
            ],
            target_model in prop_oneof![
                Just("gemini-4-carbon"),
                Just("gemini-4-argon"),
                Just("gemini-helium"),
            ],
            regime in prop_oneof![
                Just(ServerToolReplayRegime::VerbatimWithSig),
                Just(ServerToolReplayRegime::StripSig),
                Just(ServerToolReplayRegime::OmitSteps),
            ],
        ) {
            let decision = project_server_tool_carrier(
                carrier,
                owner,
                target_backend.clone(),
                target_model,
                regime,
            );
            let canonical_same = same_gemini_model(
                canonical_interactions_model_slug(owner).as_ref(),
                canonical_interactions_model_slug(target_model).as_ref(),
            );
            if !canonical_same {
                prop_assert_eq!(decision, ServerToolDecision::DropForeign);
            } else {
                match (carrier, target_backend) {
                    (GeminiServerToolKind::GenerateContentCodeExecution, ApiBackend::GenerateContent) => {
                        prop_assert_eq!(decision, ServerToolDecision::ReplayVerbatimWithSig);
                    }
                    (GeminiServerToolKind::InteractionsServerTool, ApiBackend::Interactions) => {
                        let expected = match regime {
                            ServerToolReplayRegime::VerbatimWithSig => ServerToolDecision::ReplayVerbatimWithSig,
                            ServerToolReplayRegime::StripSig => ServerToolDecision::ReplayStripSig,
                            ServerToolReplayRegime::OmitSteps => ServerToolDecision::Omit,
                        };
                        prop_assert_eq!(decision, expected);
                    }
                    _ => prop_assert_eq!(decision, ServerToolDecision::DropForeign),
                }
            }
        }
    }

    #[test]
    fn b1_lowering_never_leaks_foreign_or_generate_content_signatures() {
        // 1. Non-Gemini (claude-opus-4-6) reasoning ciphertext on text-only turn must be omitted.
        let mut req = ConversationRequest::from_items(vec![
            ConversationItem::user("hello"),
            ConversationItem::Reasoning(
                crate::rs::ReasoningItem {
                    id: Some("rs_claude".to_owned()),
                    summary: vec![crate::rs::SummaryPart::SummaryText(
                        crate::rs::SummaryTextContent {
                            text: "claude thought".to_owned(),
                        },
                    )],
                    content: None,
                    encrypted_content: Some("CLAUDE_FOREIGN_SIG".to_owned()),
                    status: None,
                }
                .into(),
            ),
            ConversationItem::Assistant(crate::conversation::AssistantItem {
                content: "hi".into(),
                tool_calls: vec![],
                model_id: Some("claude-opus-4-6".to_owned()),
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::user("switch to gemini"),
        ]);
        req.model = Some("gemini-helium".to_owned());
        let out = build_interactions_request(&req);
        assert!(
            !out.input.iter().any(|s| matches!(
                s,
                Step::Thought { signature: Some(sig), .. } if sig == "CLAUDE_FOREIGN_SIG"
            )),
            "foreign claude ciphertext must never leak into Step::Thought: {:?}",
            out.input
        );

        // 2. Same-model GenerateContent/untagged reasoning ciphertext on FC turn must NOT leak
        //    under gc_sig_compat=false; must inject SKIP_THOUGHT_SIGNATURE_VALIDATOR (I10 + I15).
        let mut gc_req = ConversationRequest::from_items(vec![
            ConversationItem::user("run tool"),
            ConversationItem::Reasoning(
                crate::rs::ReasoningItem {
                    id: Some("rs_gc".to_owned()),
                    summary: vec![],
                    content: None,
                    encrypted_content: Some("GC_NATIVE_SIG".to_owned()),
                    status: None,
                }
                .into(),
            ),
            ConversationItem::Assistant(crate::conversation::AssistantItem {
                content: "".into(),
                tool_calls: vec![crate::conversation::ToolCall {
                    namespace: None,
                    id: "call_gc".into(),
                    name: "read_file".to_owned(),
                    arguments: r#"{"path":"a"}"#.into(),
                }],
                model_id: Some("gemini-4-carbon".to_owned()),
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::tool_result("call_gc", "ok"),
        ]);
        gc_req.model = Some("gemini-4-carbon".to_owned());
        let gc_out = build_interactions_request(&gc_req);
        assert!(
            !gc_out.input.iter().any(|s| matches!(
                s,
                Step::Thought { signature: Some(sig), .. } if sig == "GC_NATIVE_SIG"
            )),
            "untagged/GenerateContent sig must not pass onto Interactions under gc_sig_compat=false: {:?}",
            gc_out.input
        );
        assert!(
            gc_out.input.iter().any(|s| matches!(
                s,
                Step::Thought { signature: Some(sig), .. } if sig == SKIP_THOUGHT_SIGNATURE_VALIDATOR
            )),
            "I15 requires skip sentinel before function_call when foreign/GC sig is rejected: {:?}",
            gc_out.input
        );
    }

    #[test]
    fn b2_argon_canonicalization_preserves_turn2_server_tool_replay() {
        assert_eq!(
            project_server_tool_carrier(
                GeminiServerToolKind::InteractionsServerTool,
                "gemini-4-argon",
                ApiBackend::Interactions,
                "gemini-4-carbon",
                ServerToolReplayRegime::VerbatimWithSig,
            ),
            ServerToolDecision::ReplayVerbatimWithSig
        );

        let mut req = ConversationRequest::from_items(vec![
            ConversationItem::user("compute 2+2"),
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::GeminiInteractionsServerTool(
                    crate::conversation::GeminiInteractionsServerToolItem {
                        id: "ist_argon".to_owned(),
                        model_id: "gemini-4-argon".to_owned(),
                        steps: vec![
                            Step::CodeExecutionCall {
                                id: Some("ce_1".to_owned()),
                                arguments: serde_json::json!({"code":"print(4)"}),
                                signature: None,
                            },
                            Step::CodeExecutionResult {
                                call_id: Some("ce_1".to_owned()),
                                result: serde_json::json!({"stdout":"4"}),
                                is_error: None,
                                signature: None,
                            },
                        ],
                    },
                ),
            }),
            ConversationItem::Assistant(crate::conversation::AssistantItem {
                content: "4".into(),
                tool_calls: vec![],
                model_id: Some("gemini-4-argon".to_owned()),
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::user("next"),
        ]);
        req.model = Some("gemini-4-argon".to_owned());
        let out = build_interactions_request(&req);
        assert_eq!(out.model, "gemini-4-carbon");
        assert!(
            out.input
                .iter()
                .any(|s| matches!(s, Step::CodeExecutionCall { .. })),
            "aliased gemini-4-argon server-tool step must survive Turn-2 replay: {:?}",
            out.input
        );
    }

    #[test]
    fn b6_drop_or_compact_skips_unsigned_fc_and_paired_tool_result() {
        let mut req = ConversationRequest::from_items(vec![
            ConversationItem::user("first"),
            ConversationItem::Reasoning(
                crate::rs::ReasoningItem {
                    id: Some("rs_foreign".to_owned()),
                    summary: vec![],
                    content: None,
                    encrypted_content: Some("FOREIGN_SIG".to_owned()),
                    status: None,
                }
                .into(),
            ),
            ConversationItem::Assistant(crate::conversation::AssistantItem {
                content: "".into(),
                tool_calls: vec![crate::conversation::ToolCall {
                    namespace: None,
                    id: "call_drop_1".into(),
                    name: "read_file".to_owned(),
                    arguments: r#"{"path":"x"}"#.into(),
                }],
                model_id: Some("claude-opus-4-6".to_owned()),
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::tool_result("call_drop_1", "contents"),
            ConversationItem::user("second"),
        ]);
        req.model = Some("gemini-4-carbon".to_owned());
        let policy = ThoughtReplayPolicy {
            foreign_fc_policy: ForeignFcPolicy::DropOrCompact,
            ..ThoughtReplayPolicy::default()
        };
        let out = build_interactions_request_with_options(
            &req,
            false,
            policy,
            ServerToolReplayRegime::default(),
            Turn3PromoteMode::default(),
        );
        assert!(
            !out.input
                .iter()
                .any(|s| matches!(s, Step::FunctionCall { .. })),
            "I15 DropOrCompact must not emit unsigned FunctionCall: {:?}",
            out.input
        );
        assert!(
            !out.input
                .iter()
                .any(|s| matches!(s, Step::FunctionResult { .. })),
            "DropOrCompact must co-skip paired FunctionResult: {:?}",
            out.input
        );
    }

    #[test]
    fn nit_forward_assistant_resets_across_user_and_keeps_owner_across_none_model() {
        // Orphaned Reasoning before a User turn must NOT inherit the subsequent turn's FC flag.
        let mut req = ConversationRequest::from_items(vec![
            ConversationItem::Reasoning(
                crate::rs::ReasoningItem {
                    id: Some("rs_orphan".to_owned()),
                    summary: vec![],
                    content: None,
                    encrypted_content: None,
                    status: None,
                }
                .into(),
            ),
            ConversationItem::user("fresh turn"),
            ConversationItem::Assistant(crate::conversation::AssistantItem {
                content: "".into(),
                tool_calls: vec![crate::conversation::ToolCall {
                    namespace: None,
                    id: "call_later".into(),
                    name: "read_file".to_owned(),
                    arguments: r#"{"path":"y"}"#.into(),
                }],
                model_id: Some("gemini-4-carbon".to_owned()),
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::tool_result("call_later", "ok"),
        ]);
        req.model = Some("gemini-4-carbon".to_owned());
        let out = build_interactions_request(&req);
        // Orphaned Reasoning before User must be omitted (not emit a skip sentinel before UserInput).
        assert!(
            matches!(out.input.first(), Some(Step::UserInput { .. })),
            "orphaned reasoning before User must not inherit next turn's turn_has_fc: {:?}",
            out.input
        );
    }

    #[test]
    fn nit_parallel_tool_result_images_deferred_after_contiguous_function_results() {
        let mut req = ConversationRequest::from_items(vec![
            ConversationItem::user("inspect two files"),
            ConversationItem::Assistant(crate::conversation::AssistantItem {
                content: "".into(),
                tool_calls: vec![
                    crate::conversation::ToolCall {
                        namespace: None,
                        id: "c1".into(),
                        name: "read_file".to_owned(),
                        arguments: r#"{"path":"a.png"}"#.into(),
                    },
                    crate::conversation::ToolCall {
                        namespace: None,
                        id: "c2".into(),
                        name: "read_file".to_owned(),
                        arguments: r#"{"path":"b.txt"}"#.into(),
                    },
                ],
                model_id: Some("gemini-4-carbon".to_owned()),
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::ToolResult(crate::conversation::ToolResultItem {
                tool_call_id: "c1".to_owned(),
                content: "image attached".into(),
                images: vec![ContentPart::Image {
                    url: "data:image/png;base64,iVBORw0KGgo=".into(),
                }],
                is_error: false,
                repair: None,
            }),
            ConversationItem::tool_result("c2", "plain text"),
        ]);
        req.model = Some("gemini-4-carbon".to_owned());
        let out = build_interactions_request(&req);
        let fr_positions: Vec<usize> = out
            .input
            .iter()
            .enumerate()
            .filter_map(|(i, s)| matches!(s, Step::FunctionResult { .. }).then_some(i))
            .collect();
        assert_eq!(fr_positions.len(), 2);
        assert_eq!(
            fr_positions[1],
            fr_positions[0] + 1,
            "contiguous parallel FunctionResult steps must not have UserInput wedged between them: {:?}",
            out.input
        );
        assert!(
            matches!(out.input.get(fr_positions[1] + 1), Some(Step::UserInput { .. })),
            "deferred image UserInput must follow the contiguous FunctionResult run: {:?}",
            out.input
        );
    }

    // -------------------------------------------------------------------------
    // Wave 3 PR-B RED->GREEN tests (Client tool_search, K2 NIT-5, projection hardening)
    // -------------------------------------------------------------------------

    #[test]
    fn pr_b_tool_search_mode_opens_client_on_interactions_and_rejects_server() {
        use crate::ToolSearchMode;
        assert_eq!(
            ToolSearchMode::from_legacy_flag(true, ApiBackend::Interactions),
            ToolSearchMode::Client
        );
        assert_eq!(
            ToolSearchMode::from_legacy_flag(false, ApiBackend::Interactions),
            ToolSearchMode::Off
        );
        assert!(ToolSearchMode::Client.legacy_admission_bit(ApiBackend::Interactions));
        assert!(!ToolSearchMode::Server.legacy_admission_bit(ApiBackend::Interactions));
        assert!(
            ToolSearchMode::Client
                .reject_unsupported("gemini-helium", ApiBackend::Interactions)
                .is_ok()
        );
        assert!(
            ToolSearchMode::Off
                .reject_unsupported("gemini-helium", ApiBackend::Interactions)
                .is_ok()
        );
        assert!(
            ToolSearchMode::Server
                .reject_unsupported("gemini-helium", ApiBackend::Interactions)
                .is_err()
        );
    }

    #[test]
    fn pr_b_kernel2_nit5_builtin_plus_client_tool_search_upgrades_auto_to_validated() {
        let mask = InteractionsToolMask {
            has_google_search: true,
            has_client_tool_search: true,
            ..Default::default()
        };
        let decision = resolve_interactions_tool_config(
            true,
            mask,
            InteractionToolChoiceMode::Auto,
            false,
            true,
            true,
        );
        assert!(decision.tool_search_valid);
        assert!(!decision.stream_function_call_arguments);
        assert_eq!(
            decision.tool_choice,
            InteractionToolChoiceMode::Validated,
            "NIT-5: built-in + client tool_search must upgrade Auto -> Validated even without static functions"
        );
    }

    #[test]
    fn pr_b_lowering_emits_client_tool_search_omits_deferred_and_enforces_i5_i6_i7() {
        let mut req = ConversationRequest::from_items(vec![ConversationItem::user("find tools")]);
        req.model = Some("gemini-helium".to_owned());
        req.tool_search = crate::ToolSearchMode::Client;
        req.tools = vec![
            ToolSpec {
                name: "eager_tool".to_owned(),
                description: Some("always available".to_owned()),
                parameters: json!({"type": "object"}),
                exposure: crate::ToolExposure::Immediate,
                namespace: None,
            },
            ToolSpec {
                name: "deferred_tool".to_owned(),
                description: Some("loaded via tool_search".to_owned()),
                parameters: json!({"type": "object"}),
                exposure: crate::ToolExposure::Deferred,
                namespace: None,
            },
        ];
        req.search_admission = Some(crate::SearchAdmission::for_row(true, &req.tools));
        req.server_tools = Some(vec!["code_execution".to_owned()]);

        let out = build_interactions_stream_request(&req);
        assert!(
            out.tools.iter().any(|t| matches!(
                t,
                InteractionTool::ToolSearch {
                    execution: Some(exec),
                    name: Some(name),
                    parameters: Some(_),
                    ..
                } if exec == "client" && name == "tool_search"
            )),
            "admitted Interactions Client row must emit client ToolSearch declaration: {:?}",
            out.tools
        );
        assert!(
            out.tools
                .iter()
                .any(|t| matches!(t, InteractionTool::Function { name, defer_loading: None, .. } if name == "eager_tool")),
            "immediate function tool must be emitted without defer_loading"
        );
        assert!(
            !out.tools
                .iter()
                .any(|t| matches!(t, InteractionTool::Function { name, .. } if name == "deferred_tool")),
            "I7: deferred tool must not be emitted with defer_loading on client tool_search"
        );
        assert!(
            out.tools
                .iter()
                .all(|t| !matches!(t, InteractionTool::Function { defer_loading: Some(true), .. })),
            "I7: no tool may carry defer_loading: true alongside client tool_search"
        );
        let gen_cfg = out.generation_config.as_ref().expect("generation_config");
        assert_eq!(gen_cfg.stream_function_call_arguments, None);
        assert_eq!(
            gen_cfg.tool_choice,
            Some(InteractionToolChoice::Mode(InteractionToolChoiceMode::Validated))
        );
    }

    #[test]
    fn pr_b_projection_server_tool_carrier_symmetric_drop_across_backends() {
        use crate::conversation::projection::{
            Boundary, DropReason, TargetRoute, project_switch_history,
        };
        let ist = ConversationItem::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::GeminiInteractionsServerTool(GeminiInteractionsServerToolItem {
                id: "inter_ce_1".to_owned(),
                model_id: "gemini-4-carbon".to_owned(),
                steps: vec![Step::CodeExecutionCall {
                    id: Some("ce_1".to_owned()),
                    arguments: json!({"code": "1+1"}),
                    signature: None,
                }],
            }),
        });
        let gce = ConversationItem::BackendToolCall(BackendToolCallItem {
            kind: BackendToolKind::GeminiCodeExecution(GeminiCodeExecutionItem {
                id: "gc_ce_1".to_owned(),
                model_id: "gemini-4-carbon".to_owned(),
                parts: vec![],
            }),
        });
        let history = vec![ConversationItem::user("hi"), ist, gce];

        let closed_adm = crate::SearchAdmission::for_row(false, &[] as &[ToolSpec]);
        // Target: Interactions same model -> keeps IST, drops GCE
        let to_inter = TargetRoute::new(ApiBackend::Interactions, Boundary::VLLenient, closed_adm);
        let proj_inter = project_switch_history(
            &history,
            "gemini-4-carbon",
            Boundary::VLLenient,
            None,
            &to_inter,
        );
        assert_eq!(proj_inter.drops.len(), 1);
        assert_eq!(proj_inter.drops[0].index, 2);
        assert_eq!(proj_inter.drops[0].reason, DropReason::ForeignGeminiCodeExecution);
        assert!(proj_inter.items.iter().any(|i| matches!(
            i,
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::GeminiInteractionsServerTool(_)
            })
        )));

        // Target: GenerateContent same model -> drops IST, keeps GCE
        let to_gc = TargetRoute::new(ApiBackend::GenerateContent, Boundary::VLLenient, closed_adm);
        let proj_gc = project_switch_history(
            &history,
            "gemini-4-carbon",
            Boundary::VLLenient,
            None,
            &to_gc,
        );
        assert_eq!(proj_gc.drops.len(), 1);
        assert_eq!(proj_gc.drops[0].index, 1);
        assert_eq!(proj_gc.drops[0].reason, DropReason::ForeignGeminiCodeExecution);
        assert!(proj_gc.items.iter().any(|i| matches!(
            i,
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::GeminiCodeExecution(_)
            })
        )));

        // Target: Interactions different Gemini model -> drops both IST and GCE
        let proj_other_gemini = project_switch_history(
            &history,
            "gemini-helium",
            Boundary::VLLenient,
            None,
            &to_inter,
        );
        assert_eq!(proj_other_gemini.drops.len(), 2);
    }

    #[test]
    fn pr_b_projection_reasoning_preserves_interactions_google_switches_and_strips_cross_backend() {
        use crate::conversation::projection::{Boundary, TargetRoute, project_switch_history};

        let inter_reasoning = ConversationItem::Reasoning(crate::conversation::ReasoningItemStore {
            item: crate::rs::ReasoningItem {
                id: Some("r_inter".to_owned()),
                summary: vec![crate::rs::SummaryPart::SummaryText(
                    crate::rs::SummaryTextContent {
                        text: "thought".to_owned(),
                    },
                )],
                content: None,
                encrypted_content: Some("INTER_SIG_V03".to_owned()),
                status: None,
            },
            mint_tag: None,
            source_backend: Some(ApiBackend::Interactions),
            redacted_thinking: None,
        });
        let gc_reasoning = ConversationItem::Reasoning(crate::conversation::ReasoningItemStore {
            item: crate::rs::ReasoningItem {
                id: Some("r_gc".to_owned()),
                summary: vec![],
                content: None,
                encrypted_content: Some("GC_SIG_LEGACY".to_owned()),
                status: None,
            },
            mint_tag: None,
            source_backend: None,
            redacted_thinking: None,
        });
        let owner_assistant = ConversationItem::Assistant(AssistantItem {
            content: "ok".into(),
            tool_calls: vec![],
            model_id: Some("gemini-4-carbon".to_owned()),
            model_fingerprint: None,
            reasoning_effort: None,
        });

        let closed_adm = crate::SearchAdmission::for_row(false, &[] as &[ToolSpec]);
        let to_inter = TargetRoute::new(ApiBackend::Interactions, Boundary::VLLenient, closed_adm);
        let to_gc = TargetRoute::new(ApiBackend::GenerateContent, Boundary::VLLenient, closed_adm);

        // 1. Google-to-Google same-backend Interactions -> Interactions cross-model (V03/V07): PRESERVE
        let hist_inter = vec![inter_reasoning.clone(), owner_assistant.clone()];
        let proj_v03 = project_switch_history(
            &hist_inter,
            "gemini-helium",
            Boundary::VLLenient,
            None,
            &to_inter,
        );
        let ConversationItem::Reasoning(r_v03) = &proj_v03.items[0] else {
            panic!("expected reasoning");
        };
        assert_eq!(
            r_v03.encrypted_content.as_deref(),
            Some("INTER_SIG_V03"),
            "V03/V07: Google-to-Google Interactions->Interactions must preserve encrypted_content"
        );
        assert_eq!(r_v03.source_backend, Some(ApiBackend::Interactions));

        // 2. Cross-backend same-model GenerateContent -> Interactions: STRIP + clear source_backend
        let hist_gc = vec![gc_reasoning, owner_assistant.clone()];
        let proj_gc_to_i = project_switch_history(
            &hist_gc,
            "gemini-4-carbon",
            Boundary::VLLenient,
            None,
            &to_inter,
        );
        let ConversationItem::Reasoning(r_gc_to_i) = &proj_gc_to_i.items[0] else {
            panic!("expected reasoning");
        };
        assert_eq!(
            r_gc_to_i.encrypted_content, None,
            "I10: GenerateContent->Interactions must strip encrypted_content even on same model slug"
        );
        assert_eq!(r_gc_to_i.source_backend, None);

        // 3. Cross-backend same-model Interactions -> GenerateContent: STRIP + clear source_backend
        let proj_i_to_gc = project_switch_history(
            &hist_inter,
            "gemini-4-carbon",
            Boundary::VLLenient,
            None,
            &to_gc,
        );
        let ConversationItem::Reasoning(r_i_to_gc) = &proj_i_to_gc.items[0] else {
            panic!("expected reasoning");
        };
        assert_eq!(
            r_i_to_gc.encrypted_content, None,
            "Interactions->GenerateContent must strip encrypted_content even on same model slug"
        );
        assert_eq!(r_i_to_gc.source_backend, None);
    }

    // -------------------------------------------------------------------------
    // Kernel #5 tests (`H1`, `H5`, `P4`: 3-way discovery partition + Messages demote)
    // -------------------------------------------------------------------------

    #[test]
    fn kernel5_discovery_kind_three_way_partition_and_has_non_raw_messages_discovery() {
        use crate::conversation::messages::has_non_raw_messages_discovery;
        use crate::conversation::projection::{
            Boundary, DropReason, TargetRoute, discovery_kind_belongs_on_target,
            project_switch_history,
        };
        use crate::conversation::tool_search::{ToolSearchItem, ToolSearchKind};

        let all_backends = [
            ApiBackend::Responses,
            ApiBackend::Messages,
            ApiBackend::Interactions,
            ApiBackend::ChatCompletions,
            ApiBackend::GenerateContent,
        ];

        // Pair-atomicity (H5) & 3-way partition (H1) across all 6 kinds x 5 backends:
        for backend in &all_backends {
            // Responses/M2 client pair: belongs on Responses, Messages (H4/C8), and neutral {CC, GC}; dropped on Interactions
            let expect_resp = !matches!(backend, ApiBackend::Interactions);
            assert_eq!(
                discovery_kind_belongs_on_target(ToolSearchKind::Call, backend),
                expect_resp
            );
            assert_eq!(
                discovery_kind_belongs_on_target(ToolSearchKind::Output, backend),
                expect_resp
            );

            // Messages pair: belongs on Messages + neutral {CC, GC}; dropped on Responses & Interactions
            let expect_msgs = !matches!(backend, ApiBackend::Responses | ApiBackend::Interactions);
            assert_eq!(
                discovery_kind_belongs_on_target(ToolSearchKind::ServerToolUse, backend),
                expect_msgs
            );
            assert_eq!(
                discovery_kind_belongs_on_target(ToolSearchKind::ToolSearchToolResult, backend),
                expect_msgs
            );

            // Interactions pair: belongs on Interactions + neutral {CC, GC}; dropped on Responses & Messages
            let expect_inter = !matches!(backend, ApiBackend::Responses | ApiBackend::Messages);
            assert_eq!(
                discovery_kind_belongs_on_target(ToolSearchKind::InteractionsCall, backend),
                expect_inter
            );
            assert_eq!(
                discovery_kind_belongs_on_target(ToolSearchKind::InteractionsOutput, backend),
                expect_inter
            );
        }

        // P4: has_non_raw_messages_discovery MUST return true for InteractionsCall & InteractionsOutput
        let i_call = ToolSearchItem::interactions_call(
            "call_i_1",
            INTERACTIONS_CLIENT_TOOL_SEARCH_NAME,
            json!({"query": "weather"}),
            None,
        );
        let i_out = ToolSearchItem::interactions_answer(
            "call_i_1",
            INTERACTIONS_CLIENT_TOOL_SEARCH_NAME,
            vec![json!({
                "type": "function",
                "name": "get_weather",
                "description": "Fetch weather",
                "parameters": {"type": "object"}
            })],
        );
        assert!(has_non_raw_messages_discovery(&[ConversationItem::Discovery {
            item: i_call.clone(),
        }]));
        assert!(has_non_raw_messages_discovery(&[ConversationItem::Discovery {
            item: i_out.clone(),
        }]));

        // Neutral roundtrip I -> CC -> I keeps Interactions pair lossless; I -> CC -> M drops both halves!
        let closed_adm = crate::SearchAdmission::for_row(false, &[] as &[ToolSpec]);
        let hist = vec![
            ConversationItem::user("find weather"),
            ConversationItem::Discovery { item: i_call.clone() },
            ConversationItem::Discovery { item: i_out.clone() },
        ];
        let to_cc = TargetRoute::new(ApiBackend::ChatCompletions, Boundary::VLLenient, closed_adm);
        let proj_cc = project_switch_history(&hist, "grok-4", Boundary::VLLenient, None, &to_cc);
        assert!(proj_cc.drops.is_empty(), "neutral CC hop must keep Interactions pair");

        let to_inter = TargetRoute::new(ApiBackend::Interactions, Boundary::VLLenient, closed_adm);
        let proj_back_i = project_switch_history(
            &proj_cc.items,
            "gemini-helium",
            Boundary::VLLenient,
            None,
            &to_inter,
        );
        assert!(proj_back_i.drops.is_empty(), "I -> CC -> I roundtrip must be lossless");

        let to_msgs = TargetRoute::new(ApiBackend::Messages, Boundary::Vertex, closed_adm);
        let proj_m = project_switch_history(
            &proj_cc.items,
            "claude-opus-4-6",
            Boundary::Vertex,
            None,
            &to_msgs,
        );
        assert_eq!(proj_m.drops.len(), 2);
        assert!(
            proj_m
                .drops
                .iter()
                .all(|d| d.reason == DropReason::ForeignHostedToolSearch),
            "I -> CC -> M must drop both Interactions discovery halves as ForeignHostedToolSearch"
        );

        // H1 (`HCS3_m_shape_a_leak`): Interactions items NEVER splice raw into Responses Codex input!
        let mut resp_req = ConversationRequest::from_items(hist);
        resp_req.responses_dialect = Some(crate::ResponsesReplayDialect::Codex);
        let replacements =
            resp_req.raw_responses_input_replacements(crate::ResponsesReplayDialect::Codex);
        assert!(
            replacements.is_empty(),
            "Shape B must never splice InteractionsCall/InteractionsOutput raw onto Responses: {replacements:?}"
        );

        // Lone InteractionsCall is meaningful output (never resampled as empty)
        let lone_resp = crate::ConversationResponse {
            items: vec![ConversationItem::Discovery { item: i_call }],
            stop_reason: Some(crate::StopReason::ToolCalls),
            usage: None,
            cost_usd_ticks: None,
            message_chunks_emitted: 0,
            doom_loop_signals: Vec::new(),
            stop_message: None,
            message_id: None,
            raw_stop_reason: None,
            stop_sequence: None,
        };
        assert_eq!(lone_resp.empty_reason(), None);
    }

    #[test]
    fn pr_b_turn2_interactions_discovery_lowers_unwrapped_array_nit4_and_kernel7_n1() {
        use crate::conversation::tool_search::ToolSearchItem;

        let discovered_fn = json!({
            "type": "function",
            "name": "get_billing_history",
            "description": "Retrieve billing history",
            "parameters": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "string" },
                    "api_version": { "const": "v1" }
                },
                "required": ["account_id"]
            }
        });
        let duplicate_base_fn = json!({
            "type": "function",
            "name": "eager_tool",
            "description": "Duplicate of base tool",
            "parameters": { "type": "object" }
        });

        let i_call = ToolSearchItem::interactions_call(
            "call_search_1",
            INTERACTIONS_CLIENT_TOOL_SEARCH_NAME,
            json!({"query": "billing", "limit": 5}),
            None,
        );
        let i_out = ToolSearchItem::interactions_answer(
            "call_search_1",
            INTERACTIONS_CLIENT_TOOL_SEARCH_NAME,
            vec![discovered_fn.clone(), duplicate_base_fn],
        );

        let mut req = ConversationRequest::from_items(vec![
            ConversationItem::user("check my billing"),
            ConversationItem::Reasoning(crate::conversation::ReasoningItemStore {
                item: crate::rs::ReasoningItem {
                    id: Some("r1".to_owned()),
                    summary: vec![],
                    content: None,
                    encrypted_content: Some("SIG_TURN1".to_owned()),
                    status: None,
                },
                mint_tag: None,
                source_backend: Some(ApiBackend::Interactions),
                redacted_thinking: None,
            }),
            ConversationItem::Discovery { item: i_call },
            // Text-free Turn-1 Assistant shell emitted by stream_interactions carrying model_id
            ConversationItem::Assistant(crate::conversation::AssistantItem {
                content: "".into(),
                tool_calls: vec![],
                model_id: Some("gemini-helium".to_owned()),
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::Discovery { item: i_out },
        ]);
        req.model = Some("gemini-helium".to_owned());
        req.tool_search = crate::ToolSearchMode::Client;
        req.tools = vec![ToolSpec {
            name: "eager_tool".to_owned(),
            description: Some("always loaded".to_owned()),
            parameters: json!({"type": "object"}),
            exposure: crate::ToolExposure::Immediate,
            namespace: None,
        }];
        req.search_admission = Some(crate::SearchAdmission::for_row(true, &req.tools));

        // 1. Default Turn3PromoteMode::HistoryOnly:
        let out_hist = build_interactions_request(&req);
        // NIT-3: client tool_search `limit` schema must use "integer" (matching as_u64).
        let ts_decl_params = out_hist
            .tools
            .iter()
            .find_map(|t| match t {
                InteractionTool::ToolSearch { parameters, .. } => parameters.as_ref(),
                _ => None,
            })
            .expect("client tool_search declaration must carry parameters");
        assert_eq!(
            ts_decl_params["properties"]["limit"]["type"],
            json!("integer"),
            "NIT-3: client tool_search limit parameter type must be integer"
        );
        // B1: Turn-2 Step::Thought must preserve genuine "SIG_TURN1" (NOT skip sentinel)
        // even when Turn-1 Assistant had empty content/tool_calls.
        let thought_sig = out_hist
            .input
            .iter()
            .find_map(|s| match s {
                Step::Thought { signature, .. } => signature.as_deref(),
                _ => None,
            })
            .expect("Turn 2 must replay Step::Thought");
        assert_eq!(
            thought_sig, "SIG_TURN1",
            "B1: genuine Turn-1 thought signature must survive empty-Assistant cleanup"
        );
        // Verify Step::FunctionCall + Step::FunctionResult with BARE JSON array (NIT-4!)
        // and rewrite_const_as_enum applied to dynamic Function[].parameters (NIT-2!).
        let fr = out_hist
            .input
            .iter()
            .find_map(|s| match s {
                Step::FunctionResult {
                    call_id,
                    name,
                    result,
                    ..
                } if call_id == "call_search_1" => Some((name.as_deref(), result)),
                _ => None,
            })
            .expect("paired InteractionsOutput must lower to Step::FunctionResult");
        assert_eq!(fr.0, Some(INTERACTIONS_CLIENT_TOOL_SEARCH_NAME));
        assert!(
            fr.1.is_array(),
            "NIT-4: Interactions client tool_search FunctionResult.result MUST be an unwrapped JSON array, not {:#?}",
            fr.1
        );
        let lowered_fn = &fr.1.as_array().unwrap()[0];
        assert_eq!(lowered_fn["name"], "get_billing_history");
        assert_eq!(
            lowered_fn["parameters"]["properties"]["api_version"],
            json!({ "enum": ["v1"] }),
            "NIT-2: rewrite_const_as_enum must normalize const inside dynamic FunctionResult.result"
        );
        // B1 under DropOrCompact: genuine same-model Turn-1 signature must NOT trigger
        // DropOrCompactTurn and must keep Thought("SIG_TURN1") + FunctionCall + FunctionResult.
        let out_drop = build_interactions_request_with_options(
            &req,
            false,
            ThoughtReplayPolicy {
                foreign_fc_policy: ForeignFcPolicy::DropOrCompact,
                ..ThoughtReplayPolicy::default()
            },
            ServerToolReplayRegime::default(),
            Turn3PromoteMode::HistoryOnly,
        );
        assert!(
            out_drop.input.iter().any(|s| matches!(
                s,
                Step::Thought { signature: Some(sig), .. } if sig == "SIG_TURN1"
            )),
            "B1 DropOrCompact: genuine Turn-1 thought signature must be preserved"
        );
        assert!(
            out_drop.input.iter().any(|s| matches!(
                s,
                Step::FunctionCall { id: Some(cid), .. } if cid == "call_search_1"
            )),
            "B1 DropOrCompact: same-model InteractionsCall must not be dropped"
        );
        assert!(
            out_drop.input.iter().any(|s| matches!(
                s,
                Step::FunctionResult { call_id, .. } if call_id == "call_search_1"
            )),
            "B1 DropOrCompact: same-model InteractionsOutput must not be dropped"
        );
        // Under HistoryOnly, discovered tool stays in history only (not promoted to top-level tools[])
        assert!(
            !out_hist.tools.iter().any(|t| matches!(
                t,
                InteractionTool::Function { name, .. } if name == "get_billing_history"
            )),
            "HistoryOnly must not promote discovered tools to top-level tools[]"
        );

        // 2. Turn3PromoteMode::PromoteTopLevel (Kernel #7 live in production lowering, N1):
        let out_prom = build_interactions_request_with_options(
            &req,
            false,
            ThoughtReplayPolicy::default(),
            ServerToolReplayRegime::default(),
            Turn3PromoteMode::PromoteTopLevel,
        );
        let fn_names: Vec<&str> = out_prom
            .tools
            .iter()
            .filter_map(|t| match t {
                InteractionTool::Function { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            fn_names,
            vec!["eager_tool", "get_billing_history"],
            "I13/I14: PromoteTopLevel must promote discovered tools without duplicating base tools"
        );
    }

    #[test]
    fn pr_b_r2_b1_preserves_turn1_thought_sig_across_empty_assistant_cleanup_and_drop_or_compact() {
        use crate::conversation::tool_search::ToolSearchItem;

        let i_call = ToolSearchItem::interactions_call(
            "call_b1_1",
            INTERACTIONS_CLIENT_TOOL_SEARCH_NAME,
            json!({"query": "eta", "limit": 4}),
            None,
        );
        let i_out = ToolSearchItem::interactions_answer(
            "call_b1_1",
            INTERACTIONS_CLIENT_TOOL_SEARCH_NAME,
            vec![json!({
                "type": "function",
                "name": "lookup_eta",
                "description": "Look up ETA",
                "parameters": {
                    "type": "object",
                    "properties": { "kind": { "const": "parcel" } }
                }
            })],
        );

        let mut req = ConversationRequest::from_items(vec![
            ConversationItem::user("check eta"),
            ConversationItem::Reasoning(crate::conversation::ReasoningItemStore {
                item: crate::rs::ReasoningItem {
                    id: Some("r_b1".to_owned()),
                    summary: vec![],
                    content: None,
                    encrypted_content: Some("SIG_B1_REAL".to_owned()),
                    status: None,
                },
                mint_tag: None,
                source_backend: Some(ApiBackend::Interactions),
                redacted_thinking: None,
            }),
            ConversationItem::Discovery { item: i_call },
            ConversationItem::Assistant(crate::conversation::AssistantItem {
                content: "".into(),
                tool_calls: vec![],
                model_id: Some("gemini-4-carbon".to_owned()),
                model_fingerprint: None,
                reasoning_effort: None,
            }),
            ConversationItem::Discovery { item: i_out },
        ]);
        // Cross-model Interactions -> Interactions switch (V03/V07) must also preserve SIG_B1_REAL
        req.model = Some("gemini-helium".to_owned());
        req.tool_search = crate::ToolSearchMode::Client;

        let out_default = build_interactions_request(&req);
        let sig = out_default
            .input
            .iter()
            .find_map(|s| match s {
                Step::Thought { signature, .. } => signature.as_deref(),
                _ => None,
            })
            .expect("Turn 2 must replay Step::Thought");
        assert_eq!(
            sig, "SIG_B1_REAL",
            "B1: genuine Turn-1 signature must NOT be overwritten with skip_thought_signature_validator"
        );

        let out_drop = build_interactions_request_with_options(
            &req,
            false,
            ThoughtReplayPolicy {
                foreign_fc_policy: ForeignFcPolicy::DropOrCompact,
                ..ThoughtReplayPolicy::default()
            },
            ServerToolReplayRegime::default(),
            Turn3PromoteMode::HistoryOnly,
        );
        assert!(
            out_drop.input.iter().any(|s| matches!(
                s,
                Step::Thought { signature: Some(sig), .. } if sig == "SIG_B1_REAL"
            )) && out_drop.input.iter().any(|s| matches!(
                s,
                Step::FunctionCall { id: Some(cid), .. } if cid == "call_b1_1"
            )) && out_drop.input.iter().any(|s| matches!(
                s,
                Step::FunctionResult { call_id, .. } if call_id == "call_b1_1"
            )),
            "B1 DropOrCompact: genuine Turn-1 thought + discovery pair must be retained"
        );
    }

    #[test]
    fn pr_b_i15_enforced_on_interactions_discovery_call_skip_sentinel_and_drop_or_compact() {
        use crate::conversation::tool_search::ToolSearchItem;

        let i_call = ToolSearchItem::interactions_call(
            "call_unsigned_ts",
            INTERACTIONS_CLIENT_TOOL_SEARCH_NAME,
            json!({"query": "files"}),
            None,
        );
        let i_out = ToolSearchItem::interactions_answer(
            "call_unsigned_ts",
            INTERACTIONS_CLIENT_TOOL_SEARCH_NAME,
            vec![json!({"type": "function", "name": "read_file", "parameters": {"type": "object"}})],
        );
        let mut req = ConversationRequest::from_items(vec![
            ConversationItem::user("find file tools"),
            ConversationItem::Discovery { item: i_call },
            ConversationItem::Discovery { item: i_out },
        ]);
        req.model = Some("gemini-4-carbon".to_owned());

        // Default SkipSentinel injects sentinel Step::Thought immediately before FunctionCall
        let out_sentinel = build_interactions_request(&req);
        let fc_idx = out_sentinel
            .input
            .iter()
            .position(|s| matches!(s, Step::FunctionCall { id: Some(id), .. } if id == "call_unsigned_ts"))
            .expect("FunctionCall emitted under SkipSentinel");
        assert!(
            matches!(
                out_sentinel.input.get(fc_idx.saturating_sub(1)),
                Some(Step::Thought { signature: Some(sig), .. }) if sig == SKIP_THOUGHT_SIGNATURE_VALIDATOR
            ),
            "I15: unsigned InteractionsCall must be preceded by sentinel Step::Thought: {:?}",
            out_sentinel.input
        );

        // DropOrCompact skips both the unsigned InteractionsCall and its paired InteractionsOutput
        let drop_policy = ThoughtReplayPolicy {
            foreign_fc_policy: ForeignFcPolicy::DropOrCompact,
            ..Default::default()
        };
        let out_drop = build_interactions_request_with_options(
            &req,
            false,
            drop_policy,
            ServerToolReplayRegime::default(),
            Turn3PromoteMode::default(),
        );
        assert!(
            !out_drop
                .input
                .iter()
                .any(|s| matches!(s, Step::FunctionCall { .. } | Step::FunctionResult { .. })),
            "I15 DropOrCompact must drop unsigned InteractionsCall and co-skip InteractionsOutput: {:?}",
            out_drop.input
        );
    }

    proptest! {
        #[test]
        fn prop_kernel5_three_way_discovery_partition_is_pair_atomic_and_closed(
            backend_idx in 0usize..5,
            kind_idx in 0usize..6,
        ) {
            use crate::conversation::projection::discovery_kind_belongs_on_target;
            use crate::conversation::tool_search::ToolSearchKind;

            let backends = [
                ApiBackend::Responses,
                ApiBackend::Messages,
                ApiBackend::Interactions,
                ApiBackend::ChatCompletions,
                ApiBackend::GenerateContent,
            ];
            let pairs = [
                (ToolSearchKind::Call, ToolSearchKind::Output),
                (ToolSearchKind::ServerToolUse, ToolSearchKind::ToolSearchToolResult),
                (ToolSearchKind::InteractionsCall, ToolSearchKind::InteractionsOutput),
            ];
            let backend = &backends[backend_idx];
            let (call_k, out_k) = pairs[kind_idx % 3];

            // H5: call and output halves of every family always agree
            prop_assert_eq!(
                discovery_kind_belongs_on_target(call_k, backend),
                discovery_kind_belongs_on_target(out_k, backend)
            );
            // H1: each discovery wire accepts ONLY its own family (never the other two)
            match backend {
                ApiBackend::Responses => {
                    prop_assert_eq!(
                        discovery_kind_belongs_on_target(call_k, backend),
                        call_k == ToolSearchKind::Call
                    );
                }
                ApiBackend::Messages => {
                    prop_assert_eq!(
                        discovery_kind_belongs_on_target(call_k, backend),
                        matches!(call_k, ToolSearchKind::ServerToolUse | ToolSearchKind::Call)
                    );
                }
                ApiBackend::Interactions => {
                    prop_assert_eq!(
                        discovery_kind_belongs_on_target(call_k, backend),
                        call_k == ToolSearchKind::InteractionsCall
                    );
                }
                ApiBackend::ChatCompletions | ApiBackend::GenerateContent => {
                    prop_assert!(discovery_kind_belongs_on_target(call_k, backend));
                }
            }
        }
    }
}
