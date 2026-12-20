//! Layer-2 stream transform and pure SSE folding kernel (#6) for the Google
//! Gemini Interactions API (`/v1beta/interactions`).
//!
//! Pure kernels isolated here (zero I/O, clock, or async):
//! - Kernel #6a: [`fold_interactions_sse_step`] (`I8`: `SseStepStartPreserved`)
//! - Kernel #6b: [`interactions_has_client_calls`] (`I9`: `ActionDetectedFromSteps`)

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt};
use xai_grok_sampling_types::interactions::{
    InteractionContent, InteractionStatus, InteractionUsage, InteractionsSseEvent, Step, StepDelta,
    StepKind,
};
use xai_grok_sampling_types::{
    AssistantItem, BackendToolCallItem, BackendToolKind, ConversationItem, ConversationResponse,
    GeminiInteractionsServerToolItem, ResponseModelMetadata, SamplingError, StopReason, ToolCall,
    rs,
};

use crate::events::{SamplingChannel, SamplingErrorInfo, SamplingEvent};
use crate::metrics::InferenceLatencyStats;
use crate::types::RequestId;

/// Pure per-step accumulator folded across `step.start` -> `step.delta`* -> `step.stop`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepFoldState {
    pub kind: Option<StepKind>,
    pub content: String,
    pub summary: String,
    pub signature: Option<String>,
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub raw_arguments_buf: String,
    pub parsed_arguments: Option<serde_json::Value>,
    pub has_streamed_args: bool,
    pub stopped: bool,
    pub step: Option<Step>,
}

/// Pure event input for Kernel #6a (`fold_interactions_sse_step`).
#[derive(Debug, Clone, PartialEq)]
pub enum StepSseEvent {
    Start(Step),
    Delta(StepDelta),
    Stop,
}

/// Kernel #6a (`I8`): fold a single SSE step event into [`StepFoldState`],
/// seeding from `step.start.step` before folding `step.delta` and parsing
/// streamed `arguments_delta` only on `step.stop`.
pub fn fold_interactions_sse_step(mut state: StepFoldState, ev: StepSseEvent) -> StepFoldState {
    match ev {
        StepSseEvent::Start(step) => {
            state.kind = Some(step.kind());
            match &step {
                Step::ModelOutput { content } => {
                    for part in content {
                        if let Some(text) = part.as_text() {
                            state.content.push_str(text);
                        }
                    }
                }
                Step::Thought { signature, summary } => {
                    for part in summary {
                        if let Some(text) = part.as_text() {
                            state.summary.push_str(text);
                        }
                    }
                    if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                        state.signature = Some(sig.to_owned());
                    }
                }
                Step::FunctionCall {
                    id,
                    name,
                    arguments,
                    signature,
                } => {
                    if let Some(id) = id.as_deref().filter(|s| !s.is_empty()) {
                        state.call_id = Some(id.to_owned());
                    }
                    if !name.is_empty() {
                        state.name = Some(name.clone());
                    }
                    if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                        state.signature = Some(sig.to_owned());
                    }
                    // Unary/non-streamed calls carry full arguments on `step.start`;
                    // streamed-arg calls start with `{}` and fill via `arguments_delta`.
                    if !matches!(arguments, serde_json::Value::Null)
                        && !arguments
                            .as_object()
                            .is_some_and(serde_json::Map::is_empty)
                    {
                        state.parsed_arguments = Some(arguments.clone());
                    }
                }
                Step::CodeExecutionCall { signature, .. }
                | Step::CodeExecutionResult { signature, .. }
                | Step::GoogleSearchCall { signature, .. }
                | Step::GoogleSearchResult { signature, .. }
                | Step::UrlContextCall { signature, .. }
                | Step::UrlContextResult { signature, .. } => {
                    if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                        state.signature = Some(sig.to_owned());
                    }
                }
                _ => {}
            }
            state.step = Some(step);
        }
        StepSseEvent::Delta(delta) => match delta {
            StepDelta::Text { text, .. } => {
                if !text.is_empty() {
                    state.content.push_str(&text);
                }
            }
            StepDelta::ThoughtSummary { content, text } => {
                if let Some(piece) = content
                    .as_ref()
                    .and_then(InteractionContent::as_text)
                    .or(text.as_deref())
                {
                    state.summary.push_str(piece);
                }
            }
            StepDelta::ThoughtSignature { signature } => {
                if !signature.is_empty() {
                    state.signature = Some(signature);
                }
            }
            StepDelta::ArgumentsDelta { arguments } => {
                state.has_streamed_args = true;
                state.raw_arguments_buf.push_str(&arguments);
                // Explicitly do NOT parse partial JSON before `step.stop`.
            }
            StepDelta::CodeExecutionCall {
                arguments,
                signature,
            } => {
                if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                    state.signature = Some(sig.to_owned());
                }
                if let Some(Step::CodeExecutionCall {
                    arguments: cur_args,
                    signature: cur_sig,
                    ..
                }) = state.step.as_mut()
                {
                    if let Some(args) = arguments {
                        *cur_args = args;
                    }
                    if let Some(sig) = signature.filter(|s| !s.is_empty()) {
                        *cur_sig = Some(sig);
                    }
                }
            }
            StepDelta::CodeExecutionResult {
                result,
                is_error,
                signature,
            } => {
                if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                    state.signature = Some(sig.to_owned());
                }
                if let Some(Step::CodeExecutionResult {
                    result: cur_res,
                    is_error: cur_err,
                    signature: cur_sig,
                    ..
                }) = state.step.as_mut()
                {
                    if let Some(res) = result {
                        *cur_res = res;
                    }
                    if is_error.is_some() {
                        *cur_err = is_error;
                    }
                    if let Some(sig) = signature.filter(|s| !s.is_empty()) {
                        *cur_sig = Some(sig);
                    }
                }
            }
            StepDelta::GoogleSearchCall {
                arguments,
                signature,
            } => {
                if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                    state.signature = Some(sig.to_owned());
                }
                if let Some(Step::GoogleSearchCall {
                    arguments: cur_args,
                    signature: cur_sig,
                    ..
                }) = state.step.as_mut()
                {
                    if let Some(args) = arguments {
                        *cur_args = args;
                    }
                    if let Some(sig) = signature.filter(|s| !s.is_empty()) {
                        *cur_sig = Some(sig);
                    }
                }
            }
            StepDelta::GoogleSearchResult {
                result,
                is_error,
                signature,
            } => {
                if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                    state.signature = Some(sig.to_owned());
                }
                if let Some(Step::GoogleSearchResult {
                    result: cur_res,
                    is_error: cur_err,
                    signature: cur_sig,
                    ..
                }) = state.step.as_mut()
                {
                    if let Some(res) = result {
                        *cur_res = res;
                    }
                    if is_error.is_some() {
                        *cur_err = is_error;
                    }
                    if let Some(sig) = signature.filter(|s| !s.is_empty()) {
                        *cur_sig = Some(sig);
                    }
                }
            }
            StepDelta::UrlContextCall {
                arguments,
                signature,
            } => {
                if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                    state.signature = Some(sig.to_owned());
                }
                if let Some(Step::UrlContextCall {
                    arguments: cur_args,
                    signature: cur_sig,
                    ..
                }) = state.step.as_mut()
                {
                    if let Some(args) = arguments {
                        *cur_args = args;
                    }
                    if let Some(sig) = signature.filter(|s| !s.is_empty()) {
                        *cur_sig = Some(sig);
                    }
                }
            }
            StepDelta::UrlContextResult {
                result,
                is_error,
                signature,
            } => {
                if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                    state.signature = Some(sig.to_owned());
                }
                if let Some(Step::UrlContextResult {
                    result: cur_res,
                    is_error: cur_err,
                    signature: cur_sig,
                    ..
                }) = state.step.as_mut()
                {
                    if let Some(res) = result {
                        *cur_res = res;
                    }
                    if is_error.is_some() {
                        *cur_err = is_error;
                    }
                    if let Some(sig) = signature.filter(|s| !s.is_empty()) {
                        *cur_sig = Some(sig);
                    }
                }
            }
            StepDelta::Other => {}
        },
        StepSseEvent::Stop => {
            state.stopped = true;
            if state.has_streamed_args {
                let parsed = serde_json::from_str::<serde_json::Value>(&state.raw_arguments_buf)
                    .unwrap_or_else(|_| serde_json::json!({}));
                state.parsed_arguments = Some(parsed.clone());
                if let Some(Step::FunctionCall { arguments, .. }) = state.step.as_mut() {
                    *arguments = parsed;
                }
            } else if state.kind == Some(StepKind::FunctionCall) && state.parsed_arguments.is_none()
            {
                state.parsed_arguments = Some(serde_json::json!({}));
            }
            if let Some(sig) = state.signature.clone() {
                if let Some(
                    Step::Thought { signature, .. }
                    | Step::FunctionCall { signature, .. }
                    | Step::CodeExecutionCall { signature, .. }
                    | Step::CodeExecutionResult { signature, .. }
                    | Step::GoogleSearchCall { signature, .. }
                    | Step::GoogleSearchResult { signature, .. }
                    | Step::UrlContextCall { signature, .. }
                    | Step::UrlContextResult { signature, .. },
                ) = state.step.as_mut()
                {
                    *signature = Some(sig);
                }
            }
        }
    }
    state
}

/// Kernel #6b (`I9`): detect client `function_call` steps by scanning `steps`
/// for `StepKind::FunctionCall` rather than gating solely on `interaction.status`.
pub fn interactions_has_client_calls(steps: &[StepKind], _status: InteractionStatus) -> bool {
    steps.iter().any(|kind| *kind == StepKind::FunctionCall)
}

/// Kernel #6c (`I16`): recognize the terminal non-JSON `[DONE]` SSE frame emitted
/// after `interaction.completed` so callers terminate cleanly instead of JSON-erroring.
pub fn is_interactions_sse_done(data: &str) -> bool {
    data.trim() == "[DONE]"
}

fn mint_call_id() -> String {
    format!("call_{}", uuid::Uuid::new_v4().simple())
}

fn resolve_call_id(wire_id: Option<String>, taken: &[ToolCall]) -> String {
    match wire_id {
        Some(id) if !id.is_empty() && !taken.iter().any(|tc| tc.id.as_ref() == id) => id,
        _ => mint_call_id(),
    }
}

/// Transform a raw Gemini `/v1beta/interactions` SSE event stream into a stream
/// of [`SamplingEvent`]s. Yields exactly one terminal event (`Completed` or `Failed`).
pub fn stream_interactions<'a>(
    raw_stream: BoxStream<'a, Result<InteractionsSseEvent, SamplingError>>,
    model_metadata: Option<ResponseModelMetadata>,
    requested_model: String,
    request_id: RequestId,
    idle_timeout: Duration,
) -> impl Stream<Item = SamplingEvent> + Send + 'a {
    async_stream::stream! {
        let decode_region = crate::span_timing::Region::from_span(tracing::info_span!(
            "sampling.stream_decode",
            ttft_ms = tracing::field::Empty,
            ttlb_ms = tracing::field::Empty,
            output_tokens = tracing::field::Empty,
            chunk_count = tracing::field::Empty,
            requested_model = %requested_model,
            resolved_model = tracing::field::Empty,
        ));
        let stream_start = Instant::now();
        let mut chunk_timestamps: Vec<Instant> = Vec::new();

        yield SamplingEvent::StreamStarted {
            request_id: request_id.clone(),
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
        };

        if let Some(metadata) = model_metadata {
            yield SamplingEvent::ModelMetadata {
                request_id: request_id.clone(),
                metadata,
            };
        }

        let mut steps_by_index: BTreeMap<usize, StepFoldState> = BTreeMap::new();
        let mut final_status = InteractionStatus::InProgress;
        let mut final_model: Option<String> = None;
        let mut final_interaction_id: Option<String> = None;
        let mut final_usage: Option<InteractionUsage> = None;
        let mut completed_steps: Vec<Step> = Vec::new();

        let mut chunk_index: u64 = 0;
        let mut message_chunk_count: u64 = 0;
        let mut first_token_emitted = false;
        let mut any_event_seen = false;
        let mut next_tool_index: u32 = 0;
        let mut tool_index_by_step: BTreeMap<usize, u32> = BTreeMap::new();

        let mut stream = raw_stream;
        loop {
            let ev_result = match tokio::time::timeout(idle_timeout, stream.next()).await {
                Ok(Some(res)) => res,
                Ok(None) => break,
                Err(_elapsed) => {
                    let err = SamplingError::IdleTimeout {
                        elapsed_secs: idle_timeout.as_secs(),
                    };
                    yield SamplingEvent::Failed {
                        request_id: request_id.clone(),
                        error: SamplingErrorInfo::from(&err),
                    };
                    return;
                }
            };

            let ev = match ev_result {
                Ok(ev) => ev,
                Err(err) => {
                    yield SamplingEvent::Failed {
                        request_id: request_id.clone(),
                        error: SamplingErrorInfo::from(&err),
                    };
                    return;
                }
            };

            any_event_seen = true;

            if let Some(usage) = ev.usage.clone() {
                final_usage = Some(usage);
            }
            if let Some(status) = ev.status.clone() {
                final_status = status;
            }

            match ev.event_type.as_str() {
                "interaction.created" => {
                    if let Some(inter) = ev.interaction {
                        if let Some(id) = inter.id.filter(|s| !s.is_empty()) {
                            final_interaction_id = Some(id);
                        }
                        if inter.model.is_some() {
                            final_model = inter.model;
                        }
                        if let Some(st) = inter.status {
                            final_status = st;
                        }
                    }
                }
                "interaction.status_update" => {
                    if let Some(inter) = ev.interaction {
                        if let Some(st) = inter.status {
                            final_status = st;
                        }
                        if inter.usage.is_some() {
                            final_usage = inter.usage;
                        }
                    }
                }
                "step.start" => {
                    let idx = ev.index.unwrap_or_else(|| steps_by_index.len());
                    if let Some(step) = ev.step {
                        let prev = steps_by_index.remove(&idx).unwrap_or_default();
                        let next = fold_interactions_sse_step(prev, StepSseEvent::Start(step.clone()));
                        // Emit initial text/thought chunks carried in `step.start` immediately.
                        if !next.content.is_empty() {
                            if !first_token_emitted {
                                first_token_emitted = true;
                                yield SamplingEvent::FirstToken {
                                    request_id: request_id.clone(),
                                };
                            }
                            chunk_timestamps.push(Instant::now());
                            chunk_index += 1;
                            message_chunk_count += 1;
                            yield SamplingEvent::ChannelToken {
                                request_id: request_id.clone(),
                                channel: SamplingChannel::Text,
                                text: next.content.clone(),
                                chunk_index,
                            };
                        }
                        if !next.summary.is_empty() {
                            if !first_token_emitted {
                                first_token_emitted = true;
                                yield SamplingEvent::FirstToken {
                                    request_id: request_id.clone(),
                                };
                            }
                            chunk_index += 1;
                            yield SamplingEvent::ChannelToken {
                                request_id: request_id.clone(),
                                channel: SamplingChannel::Reasoning,
                                text: next.summary.clone(),
                                chunk_index,
                            };
                        }
                        match &step {
                            Step::CodeExecutionCall { id, .. } => {
                                let cid = id.clone().filter(|s| !s.is_empty()).unwrap_or_else(mint_call_id);
                                yield SamplingEvent::BackendToolCallStarted {
                                    request_id: request_id.clone(),
                                    call_id: cid,
                                    name: "code_execution".to_owned(),
                                };
                            }
                            Step::GoogleSearchCall { id, .. } => {
                                let cid = id.clone().filter(|s| !s.is_empty()).unwrap_or_else(mint_call_id);
                                yield SamplingEvent::BackendToolCallStarted {
                                    request_id: request_id.clone(),
                                    call_id: cid,
                                    name: "google_search".to_owned(),
                                };
                            }
                            Step::UrlContextCall { id, .. } => {
                                let cid = id.clone().filter(|s| !s.is_empty()).unwrap_or_else(mint_call_id);
                                yield SamplingEvent::BackendToolCallStarted {
                                    request_id: request_id.clone(),
                                    call_id: cid,
                                    name: "url_context".to_owned(),
                                };
                            }
                            Step::FunctionCall { id, name, .. } => {
                                let ti = next_tool_index;
                                next_tool_index = next_tool_index.saturating_add(1);
                                tool_index_by_step.insert(idx, ti);
                                yield SamplingEvent::ToolCallDelta {
                                    request_id: request_id.clone(),
                                    tool_index: ti,
                                    id: id.clone(),
                                    name: Some(name.clone()),
                                    arguments_delta: None,
                                };
                            }
                            _ => {}
                        }
                        steps_by_index.insert(idx, next);
                    }
                }
                "step.delta" => {
                    let idx = ev.index.unwrap_or_else(|| steps_by_index.len().saturating_sub(1));
                    if let Some(delta) = ev.delta {
                        match &delta {
                            StepDelta::Text { text, .. } if !text.is_empty() => {
                                if !first_token_emitted {
                                    first_token_emitted = true;
                                    yield SamplingEvent::FirstToken {
                                        request_id: request_id.clone(),
                                    };
                                }
                                chunk_timestamps.push(Instant::now());
                                chunk_index += 1;
                                message_chunk_count += 1;
                                yield SamplingEvent::ChannelToken {
                                    request_id: request_id.clone(),
                                    channel: SamplingChannel::Text,
                                    text: text.clone(),
                                    chunk_index,
                                };
                            }
                            StepDelta::ThoughtSummary { content, text } => {
                                let piece = content
                                    .as_ref()
                                    .and_then(InteractionContent::as_text)
                                    .or(text.as_deref())
                                    .unwrap_or_default();
                                if !piece.is_empty() {
                                    if !first_token_emitted {
                                        first_token_emitted = true;
                                        yield SamplingEvent::FirstToken {
                                            request_id: request_id.clone(),
                                        };
                                    }
                                    chunk_index += 1;
                                    yield SamplingEvent::ChannelToken {
                                        request_id: request_id.clone(),
                                        channel: SamplingChannel::Reasoning,
                                        text: piece.to_owned(),
                                        chunk_index,
                                    };
                                }
                            }
                            StepDelta::ArgumentsDelta { arguments } if !arguments.is_empty() => {
                                let ti = *tool_index_by_step.get(&idx).unwrap_or(&0);
                                yield SamplingEvent::ToolCallDelta {
                                    request_id: request_id.clone(),
                                    tool_index: ti,
                                    id: None,
                                    name: None,
                                    arguments_delta: Some(arguments.clone()),
                                };
                            }
                            _ => {}
                        }
                        let prev = steps_by_index.remove(&idx).unwrap_or_default();
                        let next = fold_interactions_sse_step(prev, StepSseEvent::Delta(delta));
                        steps_by_index.insert(idx, next);
                    }
                }
                "step.stop" => {
                    let idx = ev.index.unwrap_or_else(|| steps_by_index.len().saturating_sub(1));
                    let prev = steps_by_index.remove(&idx).unwrap_or_default();
                    let next = fold_interactions_sse_step(prev, StepSseEvent::Stop);
                    if let Some(Step::CodeExecutionResult { call_id, result, .. }) = &next.step {
                        yield SamplingEvent::BackendToolCallCompleted {
                            request_id: request_id.clone(),
                            call_id: call_id.clone().unwrap_or_else(mint_call_id),
                            name: "code_execution".to_owned(),
                            result: Some(result.clone()),
                        };
                    } else if let Some(Step::GoogleSearchResult { call_id, result, .. }) = &next.step {
                        yield SamplingEvent::BackendToolCallCompleted {
                            request_id: request_id.clone(),
                            call_id: call_id.clone().unwrap_or_else(mint_call_id),
                            name: "google_search".to_owned(),
                            result: Some(result.clone()),
                        };
                    } else if let Some(Step::UrlContextResult { call_id, result, .. }) = &next.step {
                        yield SamplingEvent::BackendToolCallCompleted {
                            request_id: request_id.clone(),
                            call_id: call_id.clone().unwrap_or_else(mint_call_id),
                            name: "url_context".to_owned(),
                            result: Some(result.clone()),
                        };
                    }
                    steps_by_index.insert(idx, next);
                }
                "interaction.completed" => {
                    if let Some(inter) = ev.interaction {
                        if let Some(id) = inter.id.filter(|s| !s.is_empty()) {
                            final_interaction_id = Some(id);
                        }
                        if inter.model.is_some() {
                            final_model = inter.model;
                        }
                        if let Some(st) = inter.status {
                            final_status = st;
                        }
                        if inter.usage.is_some() {
                            final_usage = inter.usage;
                        }
                        if !inter.steps.is_empty() {
                            completed_steps = inter.steps;
                        }
                    }
                }
                "error" => {
                    let detail = ev.error.unwrap_or_default();
                    let err = SamplingError::StreamError {
                        error_type: detail
                            .code
                            .clone()
                            .unwrap_or_else(|| "interactions_stream_error".to_owned()),
                        message: detail
                            .message
                            .unwrap_or_else(|| "Interactions stream error".to_owned()),
                        code: None,
                    };
                    yield SamplingEvent::Failed {
                        request_id: request_id.clone(),
                        error: SamplingErrorInfo::from(&err),
                    };
                    return;
                }
                _ => {}
            }
        }

        if !any_event_seen {
            let err = SamplingError::StreamError {
                error_type: "stream_truncated".to_owned(),
                message: "stream ended without any interactions event".to_owned(),
                code: None,
            };
            yield SamplingEvent::Failed {
                request_id: request_id.clone(),
                error: SamplingErrorInfo::from(&err),
            };
            return;
        }

        // If `steps_by_index` is empty (e.g. buffered unary JSON fallback wrapped into `interaction.completed`),
        // synthesize folded states from `completed_steps`.
        if steps_by_index.is_empty() && !completed_steps.is_empty() {
            for (idx, step) in completed_steps.into_iter().enumerate() {
                let s = fold_interactions_sse_step(StepFoldState::default(), StepSseEvent::Start(step));
                let s = fold_interactions_sse_step(s, StepSseEvent::Stop);
                steps_by_index.insert(idx, s);
            }
        }

        let mut assistant_text = String::new();
        let mut thought_summary = String::new();
        let mut thought_signature: Option<String> = None;
        let mut assistant_tool_calls: Vec<ToolCall> = Vec::new();
        let mut server_tool_steps: Vec<Step> = Vec::new();
        let mut step_kinds: Vec<StepKind> = Vec::new();

        for (_idx, folded) in steps_by_index {
            if let Some(kind) = folded.kind {
                step_kinds.push(kind);
            }
            match folded.kind {
                Some(StepKind::Thought) => {
                    if !folded.summary.is_empty() {
                        if !thought_summary.is_empty() {
                            thought_summary.push('\n');
                        }
                        thought_summary.push_str(&folded.summary);
                    }
                    if let Some(sig) = folded.signature.filter(|s| !s.is_empty()) {
                        thought_signature = Some(sig);
                    }
                }
                Some(StepKind::ModelOutput) => {
                    assistant_text.push_str(&folded.content);
                }
                Some(StepKind::FunctionCall) => {
                    let id = resolve_call_id(folded.call_id, &assistant_tool_calls);
                    let name = folded.name.unwrap_or_default();
                    let args_val = folded
                        .parsed_arguments
                        .unwrap_or_else(|| serde_json::json!({}));
                    let args_str = serde_json::to_string(&args_val).unwrap_or_else(|_| "{}".to_owned());
                    if thought_signature.is_none() {
                        thought_signature = folded.signature.filter(|s| !s.is_empty());
                    }
                    assistant_tool_calls.push(ToolCall {
                        namespace: None,
                        id: std::sync::Arc::<str>::from(id.as_str()),
                        name,
                        arguments: std::sync::Arc::<str>::from(args_str.as_str()),
                    });
                }
                Some(
                    StepKind::CodeExecutionCall
                    | StepKind::CodeExecutionResult
                    | StepKind::GoogleSearchCall
                    | StepKind::GoogleSearchResult
                    | StepKind::UrlContextCall
                    | StepKind::UrlContextResult,
                ) => {
                    if let Some(step) = folded.step {
                        server_tool_steps.push(step);
                    }
                }
                _ => {}
            }
        }

        if let Some(sig) = thought_signature.as_ref() {
            yield SamplingEvent::ReasoningCompleted {
                request_id: request_id.clone(),
                signature: sig.clone(),
            };
        }

        let mut items: Vec<ConversationItem> = Vec::new();
        if !thought_summary.is_empty() || thought_signature.is_some() {
            let summary = if thought_summary.is_empty() {
                Vec::new()
            } else {
                vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                    text: thought_summary,
                })]
            };
            items.push(ConversationItem::Reasoning(
                rs::ReasoningItem {
                    id: Some(String::new()),
                    summary,
                    content: None,
                    encrypted_content: thought_signature,
                    status: None,
                }
                .into(),
            ));
        }

        if !server_tool_steps.is_empty() {
            let carrier_id = final_interaction_id
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(mint_call_id);
            items.push(ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::GeminiInteractionsServerTool(
                    GeminiInteractionsServerToolItem {
                        id: carrier_id,
                        model_id: requested_model.clone(),
                        steps: server_tool_steps,
                    },
                ),
            }));
        }

        items.push(ConversationItem::Assistant(AssistantItem {
            content: std::sync::Arc::<str>::from(assistant_text),
            tool_calls: assistant_tool_calls,
            model_id: Some(requested_model),
            model_fingerprint: None,
            reasoning_effort: None,
        }));

        // I9: detect client function calls by scanning steps rather than status alone.
        let has_client_calls = interactions_has_client_calls(&step_kinds, final_status.clone());
        let stop_reason = if has_client_calls {
            Some(StopReason::ToolCalls)
        } else {
            match final_status {
                InteractionStatus::Incomplete => Some(StopReason::Length),
                InteractionStatus::Completed | InteractionStatus::InProgress => {
                    Some(StopReason::Stop)
                }
                InteractionStatus::RequiresAction => Some(StopReason::ToolCalls),
                InteractionStatus::Failed | InteractionStatus::Cancelled => Some(StopReason::Stop),
                InteractionStatus::Unknown => Some(StopReason::Stop),
            }
        };

        let usage = final_usage.as_ref().map(InteractionUsage::to_token_usage);
        let stream_end = Instant::now();
        if let Some(model) = final_model {
            decode_region.span().record("resolved_model", model.as_str());
        }
        let metrics =
            InferenceLatencyStats::from_timestamps(stream_start, &chunk_timestamps, stream_end);
        decode_region
            .span()
            .record("ttlb_ms", metrics.time_to_last_byte_ms as i64);
        decode_region
            .span()
            .record("chunk_count", metrics.chunk_count as i64);
        if let Some(ttft) = metrics.time_to_first_token_ms {
            decode_region.span().record("ttft_ms", ttft as i64);
        }
        if let Some(u) = usage.as_ref() {
            decode_region
                .span()
                .record("output_tokens", u.completion_tokens as i64);
        }
        drop(decode_region);

        let response = ConversationResponse {
            items,
            stop_reason,
            usage,
            cost_usd_ticks: None,
            message_chunks_emitted: message_chunk_count,
            doom_loop_signals: Vec::new(),
            stop_message: None,
            message_id: final_interaction_id,
            raw_stop_reason: None,
            stop_sequence: None,
        };

        yield SamplingEvent::Completed {
            request_id: request_id.clone(),
            response: Box::new(response),
            metrics,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    #[test]
    fn kernel6_preserves_step_start_content_and_folds_text_deltas() {
        let s0 = StepFoldState::default();
        let s1 = fold_interactions_sse_step(
            s0,
            StepSseEvent::Start(Step::ModelOutput {
                content: vec![InteractionContent::text("Based on ")],
            }),
        );
        let s2 = fold_interactions_sse_step(
            s1,
            StepSseEvent::Delta(StepDelta::Text {
                text: "the clues.".to_owned(),
                annotations: vec![],
            }),
        );
        let s3 = fold_interactions_sse_step(s2, StepSseEvent::Stop);
        assert_eq!(s3.content, "Based on the clues.");
        assert!(s3.stopped);
    }

    #[test]
    fn kernel6_preserves_step_start_thought_summary_and_signature_and_folds_deltas() {
        // Case A: step.start has initial summary + empty signature; thought_signature delta supplies signature
        let s = fold_interactions_sse_step(
            StepFoldState::default(),
            StepSseEvent::Start(Step::Thought {
                signature: Some(String::new()),
                summary: vec![InteractionContent::text("Part 1. ")],
            }),
        );
        let s = fold_interactions_sse_step(
            s,
            StepSseEvent::Delta(StepDelta::ThoughtSummary {
                content: Some(InteractionContent::text("Part 2.")),
                text: None,
            }),
        );
        let s = fold_interactions_sse_step(
            s,
            StepSseEvent::Delta(StepDelta::ThoughtSignature {
                signature: "sig_delta_abc".to_owned(),
            }),
        );
        let s = fold_interactions_sse_step(s, StepSseEvent::Stop);
        assert_eq!(s.summary, "Part 1. Part 2.");
        assert_eq!(s.signature.as_deref(), Some("sig_delta_abc"));

        // Case B: step.start carries full signature directly with zero deltas -> signature preserved!
        let s_direct = fold_interactions_sse_step(
            StepFoldState::default(),
            StepSseEvent::Start(Step::Thought {
                signature: Some("sig_in_start".to_owned()),
                summary: vec![InteractionContent::text("direct")],
            }),
        );
        let s_direct = fold_interactions_sse_step(s_direct, StepSseEvent::Stop);
        assert_eq!(s_direct.signature.as_deref(), Some("sig_in_start"));
        assert_eq!(s_direct.summary, "direct");
    }

    #[test]
    fn kernel6_accumulates_arguments_delta_and_parses_only_on_stop() {
        let s = fold_interactions_sse_step(
            StepFoldState::default(),
            StepSseEvent::Start(Step::FunctionCall {
                id: Some("call_42".to_owned()),
                name: "write_file".to_owned(),
                arguments: json!({}),
                signature: Some("sig_fc".to_owned()),
            }),
        );
        let s = fold_interactions_sse_step(
            s,
            StepSseEvent::Delta(StepDelta::ArgumentsDelta {
                arguments: r#"{"path":"a"#.to_owned(),
            }),
        );
        // Must NOT parse partial JSON mid-delta!
        assert!(s.parsed_arguments.is_none());
        let s = fold_interactions_sse_step(
            s,
            StepSseEvent::Delta(StepDelta::ArgumentsDelta {
                arguments: r#".txt","n":1}"#.to_owned(),
            }),
        );
        assert!(s.parsed_arguments.is_none());
        let s = fold_interactions_sse_step(s, StepSseEvent::Stop);
        assert_eq!(s.parsed_arguments, Some(json!({"path": "a.txt", "n": 1})));
        assert_eq!(s.signature.as_deref(), Some("sig_fc"));
    }

    #[test]
    fn kernel6_detects_client_calls_from_steps_even_when_status_is_completed() {
        // I9: status is Completed, NOT RequiresAction, yet steps contains FunctionCall!
        assert!(interactions_has_client_calls(
            &[StepKind::Thought, StepKind::FunctionCall],
            InteractionStatus::Completed,
        ));
        assert!(interactions_has_client_calls(
            &[StepKind::FunctionCall],
            InteractionStatus::RequiresAction,
        ));
        assert!(!interactions_has_client_calls(
            &[StepKind::Thought, StepKind::ModelOutput],
            InteractionStatus::Completed,
        ));
        assert!(!interactions_has_client_calls(
            &[StepKind::CodeExecutionCall, StepKind::CodeExecutionResult],
            InteractionStatus::RequiresAction,
        ));
        // I16: terminal `[DONE]` frame recognized cleanly without JSON error
        assert!(is_interactions_sse_done("[DONE]"));
        assert!(is_interactions_sse_done(" [DONE]\n"));
        assert!(!is_interactions_sse_done("{\"event_type\":\"step.stop\"}"));
    }

    proptest! {
        #[test]
        fn prop_kernel6_step_start_prefix_always_preserved(
            start in "[a-zA-Z0-9 ]{1,16}",
            deltas in prop::collection::vec("[a-zA-Z0-9 ]{0,10}", 0..5),
        ) {
            let mut s = fold_interactions_sse_step(
                StepFoldState::default(),
                StepSseEvent::Start(Step::ModelOutput {
                    content: vec![InteractionContent::text(start.clone())],
                }),
            );
            let mut expected = start;
            for d in deltas {
                expected.push_str(&d);
                s = fold_interactions_sse_step(
                    s,
                    StepSseEvent::Delta(StepDelta::Text {
                        text: d,
                        annotations: vec![],
                    }),
                );
            }
            s = fold_interactions_sse_step(s, StepSseEvent::Stop);
            prop_assert_eq!(s.content, expected);
        }

        #[test]
        fn prop_kernel6_client_call_detection_ignores_status_mismatch(
            has_fc in any::<bool>(),
            status_is_completed in any::<bool>(),
        ) {
            let mut kinds = vec![StepKind::Thought, StepKind::ModelOutput];
            if has_fc {
                kinds.push(StepKind::FunctionCall);
            }
            let status = if status_is_completed {
                InteractionStatus::Completed
            } else {
                InteractionStatus::RequiresAction
            };
            prop_assert_eq!(interactions_has_client_calls(&kinds, status), has_fc);
        }
    }

    #[tokio::test]
    async fn stream_interactions_e2e_sse_preserves_start_server_tools_and_status_mismatch() {
        let sse = concat!(
            "event: interaction.created\n",
            "data: {\"event_type\":\"interaction.created\",\"interaction\":{\"id\":\"v1_int_1\",\"model\":\"gemini-helium\",\"status\":\"in_progress\"}}\n\n",
            "event: step.start\n",
            "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"thought\",\"signature\":\"\",\"summary\":[{\"type\":\"text\",\"text\":\"Evaluating \"}]}}\n\n",
            "event: step.delta\n",
            "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_summary\",\"content\":{\"type\":\"text\",\"text\":\"clues\"}}}\n\n",
            "event: step.delta\n",
            "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_signature\",\"signature\":\"SIG_THOUGHT_1\"}}\n\n",
            "event: step.stop\n",
            "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
            "event: step.start\n",
            "data: {\"event_type\":\"step.start\",\"index\":1,\"step\":{\"type\":\"code_execution_call\",\"id\":\"ce_1\",\"arguments\":{\"language\":\"python\",\"code\":\"print(2+2)\"},\"signature\":\"SIG_CE_1\"}}\n\n",
            "event: step.stop\n",
            "data: {\"event_type\":\"step.stop\",\"index\":1}\n\n",
            "event: step.start\n",
            "data: {\"event_type\":\"step.start\",\"index\":2,\"step\":{\"type\":\"model_output\",\"content\":[{\"type\":\"text\",\"text\":\"Hello \"}]}}\n\n",
            "event: step.delta\n",
            "data: {\"event_type\":\"step.delta\",\"index\":2,\"delta\":{\"type\":\"text\",\"text\":\"world\"}}\n\n",
            "event: step.stop\n",
            "data: {\"event_type\":\"step.stop\",\"index\":2}\n\n",
            "event: step.start\n",
            "data: {\"event_type\":\"step.start\",\"index\":3,\"step\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"name\":\"lookup\",\"arguments\":{},\"signature\":\"SIG_FC_1\"}}\n\n",
            "event: step.delta\n",
            "data: {\"event_type\":\"step.delta\",\"index\":3,\"delta\":{\"type\":\"arguments_delta\",\"arguments\":\"{\\\"q\\\":\\\"hi\\\"}\"}}\n\n",
            "event: step.stop\n",
            "data: {\"event_type\":\"step.stop\",\"index\":3}\n\n",
            "event: interaction.completed\n",
            "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"v1_int_1\",\"status\":\"completed\",\"usage\":{\"total_input_tokens\":12,\"total_output_tokens\":8,\"total_thought_tokens\":4,\"total_tokens\":24}}}\n\n",
            "event: done\n",
            "data: [DONE]\n\n",
        );

        let captured_headers = std::sync::Arc::new(std::sync::Mutex::new(None));
        let captured_body = std::sync::Arc::new(std::sync::Mutex::new(None));
        let ch = captured_headers.clone();
        let cb = captured_body.clone();

        let app = axum::Router::new().route(
            "/v1beta/interactions",
            axum::routing::post(move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let ch = ch.clone();
                let cb = cb.clone();
                async move {
                    *ch.lock().unwrap() = Some(headers);
                    *cb.lock().unwrap() = Some(serde_json::from_slice::<serde_json::Value>(&body).unwrap());
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = crate::SamplingClient::new(crate::SamplerConfig {
            base_url: format!("http://{addr}/v1beta"),
            api_key: Some("test-key".to_owned()),
            model: "gemini-helium".to_owned(),
            api_backend: crate::ApiBackend::Interactions,
            auth_scheme: crate::AuthScheme::XGoogApiKey,
            ..Default::default()
        })
        .unwrap();

        let req = xai_grok_sampling_types::ConversationRequest::from_items(vec![
            ConversationItem::user("hi"),
        ]);
        let resp = client.conversation_collect(req).await.expect("collect interactions");
        server.abort();

        // Verify wire request headers & stateless body (`I1`, `I2`)
        let headers = captured_headers.lock().unwrap().take().unwrap();
        assert!(headers.get("api-revision").is_none(), "I2: never send Api-Revision");
        assert_eq!(headers.get("x-goog-api-key").unwrap(), "test-key");
        let body = captured_body.lock().unwrap().take().unwrap();
        assert_eq!(body.get("store"), Some(&json!(false)));
        assert!(body.get("previous_interaction_id").is_none());
        assert_eq!(body.get("stream"), Some(&json!(true)));

        // Verify decoded response (`I8`, `I9`, server tool carrier, usage)
        assert_eq!(resp.stop_reason, Some(StopReason::ToolCalls));
        let assistant = resp.assistant().expect("assistant item");
        assert_eq!(assistant.content.as_ref(), "Hello world");
        assert_eq!(assistant.tool_calls.len(), 1);
        assert_eq!(assistant.tool_calls[0].id.as_ref(), "fc_1");
        assert_eq!(assistant.tool_calls[0].name, "lookup");
        assert_eq!(assistant.tool_calls[0].arguments.as_ref(), r#"{"q":"hi"}"#);
        let reasoning = resp.reasoning_items().next().expect("reasoning item");
        assert_eq!(reasoning.encrypted_content.as_deref(), Some("SIG_THOUGHT_1"));
        assert!(resp.backend_tool_items().any(|item| matches!(
            item,
            ConversationItem::BackendToolCall(BackendToolCallItem {
                kind: BackendToolKind::GeminiInteractionsServerTool(ist),
            }) if ist.steps.len() == 1
        )));
        let usage = resp.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 12);
        assert_eq!(usage.reasoning_tokens, 4);
        assert_eq!(usage.completion_tokens, 12);
        assert_eq!(usage.total_tokens, 24);
    }

    #[tokio::test]
    async fn stream_interactions_401_emits_interactions_stream_attribution_and_402_not_retryable() {
        #[derive(Debug, Default)]
        struct Capture401(std::sync::Mutex<Vec<crate::attribution::SamplingConsumer>>);
        impl crate::attribution::Auth401AttributionCallback for Capture401 {
            fn record_401(
                &self,
                consumer: crate::attribution::SamplingConsumer,
                _sent_bearer_suffix: Option<&str>,
            ) {
                self.0.lock().unwrap().push(consumer);
            }
        }
        let cb = std::sync::Arc::new(Capture401::default());

        let app = axum::Router::new().route(
            "/v1beta/interactions",
            axum::routing::post(|| async {
                axum::response::Response::builder()
                    .status(401)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"error":{"code":"authentication","message":"bad key"}}"#,
                    ))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = crate::SamplingClient::new(crate::SamplerConfig {
            base_url: format!("http://{addr}/v1beta"),
            api_key: Some("bad-key".to_owned()),
            model: "gemini-helium".to_owned(),
            api_backend: crate::ApiBackend::Interactions,
            auth_scheme: crate::AuthScheme::XGoogApiKey,
            attribution_callback: Some(cb.clone()),
            ..Default::default()
        })
        .unwrap();

        let err = client
            .conversation_collect(xai_grok_sampling_types::ConversationRequest::from_items(
                vec![ConversationItem::user("hi")],
            ))
            .await
            .unwrap_err();
        server.abort();
        assert!(matches!(err, SamplingError::Auth { .. }));
        assert_eq!(
            *cb.0.lock().unwrap(),
            vec![crate::attribution::SamplingConsumer::InteractionsStream]
        );
        assert!(!xai_grok_sampling_types::is_retryable_api_status(
            reqwest::StatusCode::PAYMENT_REQUIRED
        ));
    }

    #[tokio::test]
    async fn stream_interactions_stateless_empty_id_and_unconditional_args_delta_without_flag() {
        // Mirrors live stateless SSE wire trace:
        // - `stream_function_call_arguments` NOT set on request
        // - `id: ""` on `interaction.created` and `interaction.completed`
        // - `interaction.completed` omits `steps`
        // - `function_call` starts with `arguments: {}` and delivers args via `arguments_delta`
        // - `thought_signature` arrives as a single `step.delta`
        // - `usage` carries `total_*` + `*_by_modality`
        // - terminates with `event: done` + `data: [DONE]`
        let sse = concat!(
            "event: interaction.created\n",
            "data: {\"interaction\":{\"id\":\"\",\"status\":\"in_progress\",\"object\":\"interaction\",\"model\":\"gemini-4-carbon\"},\"event_type\":\"interaction.created\"}\n\n",
            "event: interaction.status_update\n",
            "data: {\"interaction_id\":\"\",\"status\":\"in_progress\",\"event_type\":\"interaction.status_update\"}\n\n",
            "event: step.start\n",
            "data: {\"index\":0,\"step\":{\"type\":\"thought\"},\"event_type\":\"step.start\"}\n\n",
            "event: step.delta\n",
            "data: {\"index\":0,\"delta\":{\"signature\":\"SIG_CARBON_336\",\"type\":\"thought_signature\"},\"event_type\":\"step.delta\"}\n\n",
            "event: step.stop\n",
            "data: {\"index\":0,\"event_type\":\"step.stop\"}\n\n",
            "event: step.start\n",
            "data: {\"index\":1,\"step\":{\"id\":\"call_5760351435863976515\",\"type\":\"function_call\",\"name\":\"get_weather\",\"arguments\":{}},\"event_type\":\"step.start\"}\n\n",
            "event: step.delta\n",
            "data: {\"index\":1,\"delta\":{\"arguments\":\"{\\\"city\\\":\\\"Tokyo\\\"}\",\"type\":\"arguments_delta\"},\"event_type\":\"step.delta\"}\n\n",
            "event: step.stop\n",
            "data: {\"index\":1,\"event_type\":\"step.stop\"}\n\n",
            "event: interaction.completed\n",
            "data: {\"interaction\":{\"id\":\"\",\"status\":\"requires_action\",\"usage\":{\"total_tokens\":143,\"total_input_tokens\":103,\"input_tokens_by_modality\":[{\"modality\":\"text\",\"tokens\":103}],\"total_output_tokens\":19,\"output_tokens_by_modality\":[{\"modality\":\"text\",\"tokens\":19}],\"total_tool_use_tokens\":0,\"total_thought_tokens\":21,\"initial_input_tokens\":103},\"service_tier\":\"standard\",\"object\":\"interaction\",\"model\":\"gemini-4-carbon\"},\"event_type\":\"interaction.completed\"}\n\n",
            "event: done\n",
            "data: [DONE]\n\n",
        );

        let app = axum::Router::new().route(
            "/v1beta/interactions",
            axum::routing::post(move || async move {
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = crate::SamplingClient::new(crate::SamplerConfig {
            base_url: format!("http://{addr}/v1beta"),
            api_key: Some("test-key".to_owned()),
            model: "gemini-4-carbon".to_owned(),
            api_backend: crate::ApiBackend::Interactions,
            auth_scheme: crate::AuthScheme::XGoogApiKey,
            ..Default::default()
        })
        .unwrap();

        let resp = client
            .conversation_collect(xai_grok_sampling_types::ConversationRequest::from_items(
                vec![ConversationItem::user("Weather in Tokyo?")],
            ))
            .await
            .expect("collect stateless SSE response");
        server.abort();

        assert_eq!(resp.message_id, None, "empty stateless id normalizes to None");
        assert_eq!(resp.stop_reason, Some(StopReason::ToolCalls));
        let assistant = resp.assistant().expect("assistant item");
        assert_eq!(assistant.tool_calls.len(), 1);
        assert_eq!(assistant.tool_calls[0].id.as_ref(), "call_5760351435863976515");
        assert_eq!(assistant.tool_calls[0].name, "get_weather");
        assert_eq!(assistant.tool_calls[0].arguments.as_ref(), r#"{"city":"Tokyo"}"#);
        let reasoning = resp.reasoning_items().next().expect("reasoning item");
        assert_eq!(reasoning.encrypted_content.as_deref(), Some("SIG_CARBON_336"));
        let usage = resp.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 103);
        assert_eq!(usage.reasoning_tokens, 21);
        assert_eq!(usage.completion_tokens, 40);
        assert_eq!(usage.total_tokens, 143);
    }
}
