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

    // I6: combining built-in tools with custom functions (or enabling streamed args)
    // requires `validated` instead of `auto`.
    let must_upgrade_auto =
        (mask.has_builtin() && mask.has_function) || stream_function_call_arguments;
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

    let same_model = owner.is_some_and(|o| same_gemini_model(o, target_model));

    if backend_compatible && has_sig {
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
    if !same_gemini_model(owner, target_model) {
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
    )
}

/// Lower a [`ConversationRequest`] for SSE streaming (`stream: true`, `store: false`).
pub fn build_interactions_stream_request(req: &ConversationRequest) -> InteractionsRequest {
    build_interactions_request_with_options(
        req,
        true,
        ThoughtReplayPolicy::default(),
        ServerToolReplayRegime::default(),
    )
}

fn build_interactions_request_with_options(
    req: &ConversationRequest,
    stream: bool,
    thought_policy: ThoughtReplayPolicy,
    server_tool_regime: ServerToolReplayRegime,
) -> InteractionsRequest {
    let items = super::messages::clean_orphaned_items(&req.items);
    let raw_model = req.model.as_deref().unwrap_or_default();
    let model = canonical_interactions_model_slug(raw_model).into_owned();

    // Forward-owner lookup: per index, the model_id and whether the nearest forward
    // Assistant carries any client function calls (`I15 NoUnsignedFunctionCall`).
    let forward_assistant: Vec<(Option<&str>, bool)> = {
        let mut lookup = vec![(None, false); items.len()];
        let mut next: (Option<&str>, bool) = (None, false);
        for (idx, item) in items.iter().enumerate().rev() {
            if let Some(slot) = lookup.get_mut(idx) {
                *slot = next;
            }
            if let ConversationItem::Assistant(a) = item {
                next = (a.model_id.as_deref(), !a.tool_calls.is_empty());
            }
        }
        lookup
    };

    let mut leading_system: Vec<String> = Vec::new();
    let mut steps: Vec<Step> = Vec::new();
    let mut seen_non_system = false;
    let mut thought_emitted_for_next_assistant = false;

    for (idx, item) in items.iter().enumerate() {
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
                let content = content_parts_to_interactions(&u.content);
                if !content.is_empty() {
                    steps.push(Step::UserInput { content });
                }
            }
            ConversationItem::Reasoning(r) => {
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
                let src_backend = owner.map(|_| ApiBackend::Interactions);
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
                    }
                    ThoughtAction::Omit | ThoughtAction::DropOrCompactTurn => {}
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
                // I15 (`NoUnsignedFunctionCall`): if this assistant turn carries client
                // `function_call` steps without a preceding `Step::Thought`, apply Kernel #3
                // so a sentinel thought is injected rather than sending an unsigned call.
                if !a.tool_calls.is_empty() && !thought_emitted_for_next_assistant {
                    let action = project_interactions_thought(
                        a.model_id.as_deref(),
                        None,
                        &model,
                        false,
                        false,
                        true,
                        thought_policy,
                    );
                    if let ThoughtAction::ReplayWithSkipSentinel { .. } = action {
                        steps.push(Step::Thought {
                            signature: Some(SKIP_THOUGHT_SIGNATURE_VALIDATOR.to_owned()),
                            summary: Vec::new(),
                        });
                    }
                }
                thought_emitted_for_next_assistant = false;
                if !a.content.is_empty() {
                    steps.push(Step::ModelOutput {
                        content: vec![InteractionContent::text(a.content.as_ref())],
                    });
                }
                for tc in &a.tool_calls {
                    steps.push(Step::FunctionCall {
                        id: (!tc.id.is_empty()).then(|| tc.id.to_string()),
                        name: tc.name.clone(),
                        arguments: parse_tool_call_arguments(&tc.arguments, &tc.name),
                        signature: None,
                    });
                }
            }
            ConversationItem::ToolResult(t) => {
                seen_non_system = true;
                let fn_name = function_name_for_result(&items, &t.tool_call_id);
                let result = function_result_payload(&t.content, t.is_error);
                steps.push(Step::FunctionResult {
                    call_id: t.tool_call_id.clone(),
                    name: (!fn_name.is_empty()).then_some(fn_name),
                    result,
                    is_error: t.is_error.then_some(true),
                    signature: None,
                });
                // Any attached images on the tool result ride as a trailing user_input step
                // so multimodal tool outputs remain visible in stateless replay.
                let media: Vec<InteractionContent> = t
                    .images
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Image { url } => Some(image_content_or_fallback(url)),
                        ContentPart::Text { text } if !text.is_empty() => {
                            Some(InteractionContent::text(text.as_ref()))
                        }
                        ContentPart::Text { .. } => None,
                    })
                    .collect();
                if !media.is_empty() {
                    steps.push(Step::UserInput { content: media });
                }
            }
            ConversationItem::Discovery { item } => {
                seen_non_system = true;
                let summary = item.text_summary();
                if !summary.is_empty() {
                    steps.push(Step::ModelOutput {
                        content: vec![InteractionContent::text(summary)],
                    });
                }
            }
        }
    }

    let system_instruction = (!leading_system.is_empty()).then(|| leading_system.join("\n\n"));

    let mut tools: Vec<InteractionTool> = Vec::new();
    let mut mask = InteractionsToolMask::default();
    let mut has_file_ref = false;

    for spec in &req.tools {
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
        let decision = resolve_interactions_tool_config(
            stream,
            mask,
            requested_mode,
            has_file_ref,
            false,
            true,
        );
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
            ConversationItem::Reasoning(
                crate::rs::ReasoningItem {
                    id: Some(String::new()),
                    summary: vec![crate::rs::SummaryPart::SummaryText(
                        crate::rs::SummaryTextContent {
                            text: "thinking".to_owned(),
                        },
                    )],
                    content: None,
                    encrypted_content: Some("sig_t1".to_owned()),
                    status: None,
                }
                .into(),
            ),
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
            ConversationItem::Reasoning(
                crate::rs::ReasoningItem {
                    id: Some(String::new()),
                    summary: vec![crate::rs::SummaryPart::SummaryText(
                        crate::rs::SummaryTextContent {
                            text: "human readable thought".to_owned(),
                        },
                    )],
                    content: None,
                    encrypted_content: Some("SIG_REAL".to_owned()),
                    status: None,
                }
                .into(),
            ),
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
    }
}
