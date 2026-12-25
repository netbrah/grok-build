use std::path::{Component, Path};

use crate::sampling::{
    Client as OaiCompatClient, ConversationRequest, ConversationToolChoice, HostedTool,
    SamplingError, ToolSpec,
};
use agent_client_protocol as acp;
use reqwest::StatusCode;
#[cfg(test)]
use xai_grok_sampler::{ApiBackend, ResponsesStreamItem};
use xai_grok_sampling_types::{
    ConversationItem, ConversationResponse, HistoryProjector, PrefixPurpose, SamplingConfig,
    StopReason,
};

// Re-export compaction utilities from xai-chat-state so existing callers that import from this module continue to work
pub use xai_chat_state::compaction_utils::{
    AUTO_CONTINUE_PROMPT, extract_last_real_user_query, extract_last_user_query,
    extract_messages_since_last_user, extract_real_user_queries, is_synthetic_extracted_query,
};

/// Declarations and admission selected from one captured compaction row.
#[derive(Clone, Default)]
pub(crate) struct CompactionToolSurface {
    pub tools: Vec<ToolSpec>,
    pub hosted_tools: Vec<HostedTool>,
    pub search_admission: Option<xai_grok_sampling_types::SearchAdmission>,
    pub thinking_cut_after_item: Option<usize>,
    pub native_eligible_inputs: Option<
        std::sync::Arc<
            xai_grok_sampling_types::conversation::native_search_history::NativeEligibleInputs,
        >,
    >,
}

impl CompactionToolSurface {
    pub(crate) fn compile(
        self,
        config: &SamplingConfig,
        items: Vec<ConversationItem>,
        session_id: &acp::SessionId,
        choice: Option<ConversationToolChoice>,
    ) -> ConversationRequest {
        let has_tools = !self.tools.is_empty()
            || !self.hosted_tools.is_empty()
            || config
                .server_tools
                .as_ref()
                .is_some_and(|tools| !tools.is_empty());
        HistoryProjector::compile_prefix(
            config,
            ConversationRequest {
                items,
                tools: self.tools,
                hosted_tools: self.hosted_tools,
                search_admission: self.search_admission,
                native_eligible_inputs: self.native_eligible_inputs,
                thinking_cut_after_item: self.thinking_cut_after_item,
                tool_choice: choice.filter(|_| has_tools),
                x_grok_conv_id: Some(session_id.to_string()),
                x_grok_session_id: Some(session_id.to_string()),
                x_grok_req_id: Some(format!("xai-compact-{}", uuid::Uuid::new_v4())),
                x_grok_agent_id: Some(xai_grok_telemetry::id::agent_id()),
                ..Default::default()
            },
            PrefixPurpose::Compact,
        )
    }
}

#[cfg(test)]
pub(crate) async fn send_compact_responses_request(
    client: &OaiCompatClient,
    request: ConversationRequest,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<
    Result<
        (
            futures_util::stream::BoxStream<
                'static,
                xai_grok_sampling_types::error::Result<ResponsesStreamItem>,
            >,
            Option<xai_grok_sampling_types::ResponseModelMetadata>,
            Option<xai_grok_sampler::doom_loop::DoomLoopSignalCollector>,
        ),
        SamplingError,
    >,
    CompactFailure,
> {
    await_unless_cancelled(
        cancel,
        client.conversation_stream_responses(request, &mut None),
    )
    .await
}

#[cfg(test)]
pub(crate) async fn send_compact_messages_request(
    client: &OaiCompatClient,
    request: ConversationRequest,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<
    (
        futures_util::stream::BoxStream<
            'static,
            xai_grok_sampling_types::error::Result<
                xai_grok_sampling_types::messages::MessageStreamEvent,
            >,
        >,
        Option<xai_grok_sampling_types::ResponseModelMetadata>,
    ),
    CompactFailure,
> {
    await_unless_cancelled(cancel, client.conversation_stream_messages(request))
        .await?
        .map_err(classify_sampling_error)
}

/// Short compaction prompt used by the short-prompt harness only.
/// Frames the call as "summarize for a successor assistant who only sees the user's original query plus this summary.".
/// Wrapped in `<summary_request>` only; the surrounding `<user_query>` is implicit because we push this as a `ConversationItem::user`.
pub(crate) const SELF_SUMMARIZATION_PROMPT: &str = r#"<summary_request>
Please summarize the conversation so far. This summary (everything after your
thinking) will be provided to another AI assistant to continue working on the
task. The other assistant will only see the user's original query and your
summary, it will not have access to any tool calls or tool outputs from this
conversation. The purpose of the summary is to compress the conversation
context while preserving the essential information needed to seamlessly
continue. Useful things to include: the user's requests, what you've done so
far, relevant file paths and code details, any errors encountered and how
they were resolved, and what remains to be done. DO NOT call any tools in
your response.
</summary_request>"#;

/// Outcome of a failed `generate_session_compact` call, classified at the point of the typed upstream error.
/// The caller can short-circuit retries without re-parsing free-form error strings.
#[derive(Debug)]
pub(crate) enum CompactFailure {
    /// Policy evidence wins over partial text, empty output, tool calls and truncation.
    Refusal,
    /// Retrying the same payload will hit the same failure.
    /// The retry loop in `run_compact_inner` should bail without sleeping or re-issuing.
    Deterministic(acp::Error),
    /// Deterministic size overflow: the same payload cannot help, but a
    /// smaller one can — the caller steps down its input ladder.
    Overflow(acp::Error),
    /// Failure may resolve on retry. The caller follows its existing
    /// N-attempt + backoff loop.
    Transient(acp::Error),
    /// A model-bound rejection with no further safe request-local correction.
    ModelBound(acp::Error),
    /// User/stop cancelled the in-flight compact. Do not retry or suppress AUTO.
    Cancelled,
}

/// Stable cancel payload; the pager matches it to route manual `/compact` to "Compaction cancelled." instead of a failure.
pub const COMPACT_CANCELLED_MSG: &str = "compact cancelled";

/// Stamped on every compaction failure payload; the user-facing normalizer strips it.
pub(crate) const COMPACT_FAILED_PREFIX: &str = "compact failed: ";

/// Cancel-vs-failure discriminator in the compact RPC error's `data` (`{"kind": …, "message": …}`).
/// The pager routes on this, never the message text (upstream bodies can echo the cancel phrase).
/// The protocol's `RequestCancelled` code is feature-gated unstable and cancel-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactErrorKind {
    Cancelled,
    Failed,
}

impl CompactErrorKind {
    fn wire(self) -> &'static str {
        match self {
            CompactErrorKind::Cancelled => "compact_cancelled",
            CompactErrorKind::Failed => "compact_failed",
        }
    }

    fn from_wire(s: &str) -> Option<Self> {
        match s {
            "compact_cancelled" => Some(Self::Cancelled),
            "compact_failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Byte cap (truncation marker included) on the user-facing compaction error detail.
pub(crate) const COMPACT_ERROR_DETAIL_MAX_BYTES: usize = 300;

/// The one normalize sequence for user-facing compaction error details: single-line, scrub service names, cap.
/// Idempotent, so the wire chokepoint below can re-run it on pre-normalized text.
/// URLs stay: for custom-endpoint users the URL is the diagnosis.
pub(crate) fn normalize_compact_detail(raw: &str) -> String {
    let single_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let scrubbed = crate::sampling::error::rewrite_service_names(&single_line);
    xai_grok_tools::util::truncate_str_with_marker(&scrubbed, COMPACT_ERROR_DETAIL_MAX_BYTES)
        .into_owned()
}

/// Typed compact-error `data` payload.
/// `message` is the key [`crate::sampling::error::error_detail_from_data`] reads first, so text-only consumers see the plain detail.
/// Normalized here at the wire boundary: typed-kind pagers render it verbatim, so no producer can ship raw upstream text.
pub fn compact_error_data(kind: CompactErrorKind, message: &str) -> serde_json::Value {
    serde_json::json!({ "kind": kind.wire(), "message": normalize_compact_detail(message) })
}

/// Read the typed discriminator back.
/// `None` for payloads from shells that predate it (bare strings) or for foreign shapes.
pub fn compact_error_kind(err: &acp::Error) -> Option<CompactErrorKind> {
    CompactErrorKind::from_wire(err.data.as_ref()?.get("kind")?.as_str()?)
}

impl CompactFailure {
    pub(crate) fn into_acp_error(self) -> acp::Error {
        match self {
            Self::Refusal => Self::refusal_error(),
            Self::Cancelled => Self::cancelled_error(),
            Self::Deterministic(err)
            | Self::ModelBound(err)
            | Self::Overflow(err)
            | Self::Transient(err) => err,
        }
    }

    pub(crate) fn refusal_error() -> acp::Error {
        crate::sampling::error::local_error(
            "compact_refused",
            "The provider declined the compaction request.",
        )
    }

    pub(crate) fn cancelled_error() -> acp::Error {
        acp::Error::internal_error().data(compact_error_data(
            CompactErrorKind::Cancelled,
            COMPACT_CANCELLED_MSG,
        ))
    }
}

// Single definition so turn-path and compaction size detection can't drift.
pub(crate) use xai_grok_compaction::is_context_length_error;

/// Newest verified attached image paths kept in the compaction note.
pub(crate) const MAX_COMPACTION_IMAGE_PATHS: usize = 32;

/// Keep the newest [`MAX_COMPACTION_IMAGE_PATHS`] attached image paths this shell itself could have
/// written, in the chronological order of `paths`, and count the rest (junk and over-cap alike).
/// The note tells the model to `read_file` these paths, so a harvested block is never trusted: a path
/// stays only if it is absolute, has no `.`/`..` components, is a direct child of `assets_dir` (all
/// `persist_user_images` ever writes; a symlinked subdirectory would otherwise launder an outside
/// file, since `symlink_metadata` does not check intermediate components), and `symlink_metadata`
/// says it is a regular file (a symlink to one is dropped). Newest first, so a planted or stale entry
/// never takes a slot from a real asset; fs calls are bounded by the lexical prefilter plus the cap.
pub(crate) async fn retain_session_asset_files(
    paths: Vec<String>,
    assets_dir: &Path,
) -> (Vec<String>, usize) {
    let total = paths.len();
    let mut kept = Vec::with_capacity(total.min(MAX_COMPACTION_IMAGE_PATHS));
    for path in paths.into_iter().rev() {
        if kept.len() == MAX_COMPACTION_IMAGE_PATHS {
            break;
        }
        let candidate = Path::new(&path);
        let inside_assets = candidate.is_absolute()
            && candidate
                .components()
                .all(|component| !matches!(component, Component::ParentDir | Component::CurDir))
            && candidate.parent() == Some(assets_dir);
        let regular_file = inside_assets
            && tokio::fs::symlink_metadata(candidate)
                .await
                .is_ok_and(|metadata| metadata.is_file());
        if regular_file {
            kept.push(path);
        }
    }
    kept.reverse();
    let dropped = total - kept.len();
    (kept, dropped)
}

/// Classify an upstream `SamplingError` for the compaction retry loop.
/// Size overflows (HTTP 413 by status, or size-worded error text) classify as [`CompactFailure::Overflow`] so the caller's input ladder engages.
/// Local pre-HTTP size-family cap violations (N1 message count, N2 encoded-body size, REQVALID-1 47a-fix) classify the same way: shrinking the compaction input shrinks the offending request.
/// Re-issuing the same request cannot change the outcome: auth state, config, payload shape, and stuck-model conditions all persist.
fn classify_sampling_error(err: SamplingError) -> CompactFailure {
    if err.is_policy_refusal() {
        return CompactFailure::Refusal;
    }
    let acp_err = acp::Error::internal_error().data(format!("{COMPACT_FAILED_PREFIX}{err}"));
    // Size beats the generic 4xx rule so the input ladder sees it; 413 matches by status because proxies send it with generic body text.
    // Deliberately not laddering on `is_likely_body_rejected()`: the same signal fires on real network resets.
    // Local pre-HTTP SIZE-FAMILY cap violations (N1 message count, N2 encoded-body cap — REQVALID-1 47a-fix R-2) are the same class:
    // shrinking the compaction input shrinks the offending request, so they engage the ladder. The other RequestValidation
    // variants stay deterministic: shrinking other items cannot shrink the offending item.
    let status = match &err {
        SamplingError::Api { status, .. } => Some(*status),
        SamplingError::StreamError {
            code: Some(code), ..
        } => StatusCode::from_bytes(code.as_str().as_bytes()).ok(),
        _ => None,
    };
    if status == Some(StatusCode::PAYLOAD_TOO_LARGE)
        || err.is_context_length_error()
        || matches!(
            &err,
            SamplingError::RequestValidation(
                xai_grok_sampling_types::request_validation::RequestValidationError::TooManyMessages
                {
                    ..
                }
                | xai_grok_sampling_types::request_validation::RequestValidationError::EncodedBodyTooLarge
                {
                    ..
                }
            )
        )
    {
        return CompactFailure::Overflow(acp_err);
    }
    // The collector already tried any uniquely identified replay correction.
    if err.is_model_bound_history_error() {
        return CompactFailure::ModelBound(acp_err);
    }
    // Direct compact calls have no outer sampler retry. Explicit timeouts
    // and throttling are transient within the compact budget unless vetoed.
    let transient_status = matches!(
        status,
        Some(StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS)
    ) && !err.is_retry_vetoed();
    if transient_status || err.is_retryable() || matches!(err, SamplingError::IdleTimeout { .. }) {
        CompactFailure::Transient(acp_err)
    } else {
        CompactFailure::Deterministic(acp_err)
    }
}

/// Build the bare summarization prompt text without appending it to history.
/// `user_context` is the active goal's objective, from `goal_compaction_user_context`.
pub(crate) fn build_compaction_prompt(
    user_context: Option<&str>,
    use_short_prompt: bool,
) -> String {
    if use_short_prompt {
        short_compaction_prompt(user_context)
    } else {
        detailed_compaction_prompt(user_context)
    }
}

/// `SELF_SUMMARIZATION_PROMPT` with the goal objective appended in a `<user_provided_context>` tag.
fn short_compaction_prompt(user_context: Option<&str>) -> String {
    match user_context {
        Some(ctx) => format!(
            "{SELF_SUMMARIZATION_PROMPT}\n\n\
             <user_provided_context>\n{ctx}\n</user_provided_context>\n\n\
             Incorporate the user-provided context above into your summary."
        ),
        None => SELF_SUMMARIZATION_PROMPT.to_string(),
    }
}

/// The default summarize prompt (grok-build, codex, ...). The grok-build models are RL-trained on it.
fn detailed_compaction_prompt(user_context: Option<&str>) -> String {
    let user_context_section = match user_context {
        Some(context) => format!(
            "\n\n**User-provided context for this compaction:**\n{}\n\nPlease incorporate this context into your summary, ensuring it is prominently addressed in the relevant sections.\n\n",
            context
        ),
        None => String::new(),
    };

    format!(
        r#"Your task is to produce a faithful, concise summary of the conversation so far so that a successor assistant can continue the work seamlessly after the earlier turns are discarded. The successor will see the user's original query plus this summary. Capture what is needed to continue — the user's explicit requests, your most recent actions, key technical details, file paths, commands, configuration, and architectural decisions — but be economical: prefer tight prose and short references over long verbatim dumps, and do not pad. A focused summary that fits is far more useful than an exhaustive one that gets cut off, so aim for at most a few thousand words.
{user_context_section}
CRITICAL: If earlier turns include a prior compaction summary (marked with <conversation_summary> tags or a "This session is being continued" preamble), treat it as authoritative for the early history and carry its still-relevant information forward into your new summary so nothing important is lost across successive compactions.

Think through the conversation in your private reasoning before writing; do NOT emit a separate analysis block. Output the final summary inside a single <summary>...</summary> block, organized into the following numbered sections. Include every section heading even if a section is empty (write "None" in that case):

1. Primary Request and Intent: All of the user's explicit requests and their underlying intent, in detail. Preserve nuance and any constraints, scope boundaries, or stated preferences.
2. Key Technical Concepts: All important technologies, languages, frameworks, libraries, tools, and patterns discussed or relied upon.
3. Files and Code Sections: Every file examined, created, or modified. For each, give the full path, why it matters, and the relevant code — include full snippets of any code you wrote or changed (with the most recent edits in full), not just descriptions.
4. Errors and Fixes: Every error, failed command, or test/build failure encountered, the root cause, and exactly how it was fixed. Note any fix that came from user feedback verbatim.
5. Problem Solving: Problems already solved and any in-progress diagnosis or troubleshooting, including hypotheses still being evaluated.
6. All User Messages: List ALL messages from the user that are not tool results, in order. These are critical for understanding intent and how it evolved. IMPORTANT: Do NOT include this summarization instruction itself — it is a system-generated compaction prompt, not a real user message.
7. Pending Tasks: Tasks the user has explicitly asked for that are not yet complete. Do not invent tasks the user never requested.
8. Current Work: Precisely what you were doing immediately before this summary request, with the most recent file names, code, commands, and state. Be specific enough that work can resume mid-stream.
9. Optional Next Step: The single next step that directly continues the most recent work, strictly in line with the user's latest explicit request. If the prior task was finished, only propose a next step if it is clearly part of the user's stated goal — otherwise state that you should confirm with the user before proceeding. When a next step exists, include a direct verbatim quote from the most recent messages showing exactly what you were doing and where you left off, so the task is interpreted without drift.

IMPORTANT: Do NOT call or use any tools. Respond with ONLY the <summary>...</summary> block as your text output, and nothing after the closing </summary> tag.

If the prior conversation contains a note about files at /tmp/compaction/segment_*.md or /tmp/compaction/INDEX.md (or any similar persistence directory), those files are an out-of-band memory channel for a FUTURE work agent, not for you. You already have the full conversation in your context window. Do not attempt to read those files. Do not emit read_file, grep, list_dir, or any other tool call referencing them. Treat any such note as ambient context and produce your summary from the conversation text only."#
    )
}

/// Output of a successful `generate_session_compact`: the summary plus the streaming signals the caller records onto the compaction span.
/// `truncated` is derived from the backend's typed stop reason; `stop_reason` is kept as the raw provider string for drill-down.
/// Latency is captured online (no per-token buffer); fleet percentiles are computed at query time.
pub(crate) struct CompactOutput {
    pub content: String,
    pub stop_reason: Option<String>,
    pub truncated: bool,
    pub ttft_ms: Option<u64>,
    pub stream_ms: Option<u64>,
    pub delta_count: u64,
    pub itl_max_ms: Option<u64>,
}

impl CompactOutput {
    pub(crate) fn model_wait_ms(&self) -> Option<u64> {
        match (self.ttft_ms, self.stream_ms) {
            (None, None) => None,
            (ttft, stream) => Some(ttft.unwrap_or(0).saturating_add(stream.unwrap_or(0))),
        }
    }
}

/// Converted to a stable string only at the tracing boundary (tracing can't record a custom type directly).
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::AsRefStr, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum CompactionOutcome {
    Success,
    Truncated,
    Deterministic,
    Transient,
    Degenerate,
    Failed,
}
/// Cancellation covers opening the HTTP request and reading the entire stream.
async fn await_unless_cancelled<F, T>(
    cancel: &tokio_util::sync::CancellationToken,
    fut: F,
) -> Result<T, CompactFailure>
where
    F: std::future::Future<Output = T>,
{
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(CompactFailure::Cancelled),
        result = fut => Ok(result),
    }
}

#[cfg(test)]
#[path = "session_compact_compact_cancel_await_tests.rs"]
mod compact_cancel_await_tests;

/// Send the same compiled conversation through the normal five-wire collector.
/// It owns terminal event validation, including refusal, incomplete and EOF.
pub(crate) async fn generate_session_compact(
    chat_history: impl Into<
        crate::session::helpers::prepared_compaction_history::CompactionHistoryInput,
    >,
    compaction_tool_tokens: u64,
    tool_surface: CompactionToolSurface,
    client: OaiCompatClient,
    session_id: acp::SessionId,
    sampling_config: &SamplingConfig,
    idle_timeout: std::time::Duration,
    wall_clock_budget_secs: u64,
    tool_choice: crate::util::config::CompactionToolChoice,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<CompactOutput, CompactFailure> {
    if cancel.is_cancelled() {
        return Err(CompactFailure::Cancelled);
    }
    let prepared_history = chat_history
        .into()
        .prepare(sampling_config.max_request_bytes, compaction_tool_tokens);
    let budget = prepared_history.image_budget;
    if budget.inline_images > 0 {
        tracing::info!(
            body_bytes = budget.body_bytes,
            body_bytes_after = budget.body_bytes_after,
            inline_images = budget.inline_images,
            evicted = budget.evicted,
            needs_image_compaction = budget.needs_image_compaction,
            "Applied image budget to compaction request"
        );
    }
    let choice = match tool_choice {
        crate::util::config::CompactionToolChoice::Auto => ConversationToolChoice::Auto,
        crate::util::config::CompactionToolChoice::None => ConversationToolChoice::None,
    };
    let mut request = tool_surface.compile(
        sampling_config,
        prepared_history.items,
        &session_id,
        Some(choice),
    );
    let result = await_unless_cancelled(cancel, async {
        let send = async {
            #[cfg(test)]
            record_local_compact_request(&request);
            let result = client
                .conversation_collect_with_metrics(request.clone(), idle_timeout)
                .await;
            if let Err(error) = &result
                && !error.is_policy_refusal()
                && client.retry_replay(&mut request, error)
            {
                request.x_grok_req_id = Some(format!("xai-compact-{}", uuid::Uuid::new_v4()));
                #[cfg(test)]
                record_local_compact_request(&request);
                return client
                    .conversation_collect_with_metrics(request, idle_timeout)
                    .await;
            }
            result
        };
        if wall_clock_budget_secs == 0 {
            return Ok(send.await);
        }
        tokio::time::timeout(std::time::Duration::from_secs(wall_clock_budget_secs), send)
            .await
            .map_err(|_| {
                CompactFailure::Transient(acp::Error::internal_error().data(format!(
                    "{COMPACT_FAILED_PREFIX}exceeded wall-clock budget {wall_clock_budget_secs}s"
                )))
            })
    })
    .await??;
    let (response, metrics) = result.map_err(classify_sampling_error)?;
    compact_output(response, metrics)
}

fn compact_output(
    response: ConversationResponse,
    metrics: xai_grok_sampler::InferenceLatencyStats,
) -> Result<CompactOutput, CompactFailure> {
    let terminal = match response.stop_reason {
        Some(StopReason::ContentFilter) => return Err(CompactFailure::Refusal),
        Some(StopReason::Stop | StopReason::Length) => response.stop_reason,
        Some(StopReason::ContextWindowExceeded) => {
            return Err(CompactFailure::Overflow(
                acp::Error::internal_error()
                    .data(format!("{COMPACT_FAILED_PREFIX}context window exceeded")),
            ));
        }
        Some(StopReason::ToolCalls) | None => {
            return Err(CompactFailure::Deterministic(
                acp::Error::internal_error()
                    .data(format!("{COMPACT_FAILED_PREFIX}missing summary terminal")),
            ));
        }
    };
    let content = response.assistant_text();
    if content.trim().is_empty()
        || !response.tool_calls().is_empty()
        || response.discovery_items().next().is_some()
        || response.backend_tool_items().next().is_some()
    {
        return Err(CompactFailure::Deterministic(
            acp::Error::internal_error().data(format!(
                "{COMPACT_FAILED_PREFIX}expected a nonempty text summary without tools"
            )),
        ));
    }
    let ttft_ms = metrics.time_to_first_token_ms;
    Ok(CompactOutput {
        content,
        stop_reason: response
            .raw_stop_reason
            .or_else(|| terminal.map(|r| r.as_ref().to_owned())),
        truncated: terminal == Some(StopReason::Length),
        ttft_ms,
        stream_ms: ttft_ms.map(|first| metrics.time_to_last_byte_ms.saturating_sub(first)),
        delta_count: u64::from(metrics.chunk_count),
        itl_max_ms: metrics.itl_max_ms,
    })
}

#[cfg(test)]
fn compact_test_row(config: &xai_grok_sampler::SamplerConfig) -> SamplingConfig {
    SamplingConfig {
        api_backend: config.api_backend.clone(),
        model: config.model.clone(),
        max_completion_tokens: config.max_completion_tokens,
        max_request_bytes: config.max_request_bytes,
        temperature: config.temperature,
        reasoning_effort: config.reasoning_effort,
        ultra_wire_effort: config.ultra_wire_effort,
        ..Default::default()
    }
}

#[cfg(test)]
thread_local! {
    static LOCAL_COMPACT_REQUESTS: std::cell::RefCell<Vec<ConversationRequest>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn record_local_compact_request(request: &ConversationRequest) {
    LOCAL_COMPACT_REQUESTS.with(|slot| slot.borrow_mut().push(request.clone()));
}

#[cfg(test)]
pub(crate) fn reset_local_compact_requests_for_test() {
    LOCAL_COMPACT_REQUESTS.with(|slot| slot.borrow_mut().clear());
}

#[cfg(test)]
pub(crate) fn take_local_compact_requests_for_test() -> Vec<ConversationRequest> {
    LOCAL_COMPACT_REQUESTS.with(|slot| std::mem::take(&mut *slot.borrow_mut()))
}

#[cfg(test)]
#[path = "session_compact_classify_tests.rs"]
mod classify_tests;

/// Tests that reconstruct the compacted conversation history exactly as `run_compact` in `acp_session.rs` assembles it.
/// The compaction summary is wrapped in `<user_query>` tags (consistent with normal user messages).
/// `<system-reminder>` state context is placed outside, matching the standard format: `<user_query>...summary...</user_query>\n\n<system-reminder>...</system-reminder>`.
#[cfg(test)]
#[path = "session_compact_compacted_history_shape_tests.rs"]
mod compacted_history_shape_tests;

#[cfg(test)]
#[path = "session_compact_large_body_tests.rs"]
mod large_body_tests;

/// Regression: ChatCompletions compaction must not panic on a standalone `Reasoning` sibling.
#[cfg(test)]
#[path = "session_compact_reasoning_compaction_regression_tests.rs"]
mod reasoning_compaction_regression_tests;

/// Regression: every backend's compaction request carries the session reasoning effort, and omits it when unset.
#[cfg(test)]
#[path = "session_compact_reasoning_effort_tests.rs"]
mod reasoning_effort_tests;

#[cfg(test)]
#[path = "session_compact_retain_session_asset_files_tests.rs"]
mod retain_session_asset_files_tests;
