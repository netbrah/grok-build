//! Layer-2 stream transform for the OpenAI Responses API.
//!
//! Consumes a raw Responses stream and produces [`SamplingEvent`]s.
//! Pure: no I/O, no shell coupling.
//!
//! Provenance: R0 first-class responses catalog item (ledger §R0;
//! reviews/R0-task-review.md §4) — the R0 delta in this stock-upstream
//! file (commit 73f19d1, "responses SSE decoder hardening") is the
//! liveness-only-frame seam: `ResponsesStreamItem::{Event, Heartbeat}`
//! boundary propagation through this layer-2 transform (the `Heartbeat`
//! match arm + the `responses_event_has_meaningful_content` gate inside
//! `stream_responses_tracked`). The R0 item is a 3-donor ADAPTED port
//! (adapted, not cherry-picked; the `Refs:` line on all four R0 commit
//! bodies), donors pinned in grok/plans/donors.md:
//! hyper-grok-build@d7e99eac / @2baedd03 / @4e0fad59 (decoder-side —
//! 4e0fad59 touched this file) + open-grok@2a07373c (Codex parity
//! decoder — also touched this file) + netbrah/codex@b4d4b125cc (wire
//! shim — confined to `sampler/src/provider.rs`, not this file; the
//! fork's companion 197ea1642c flatten half was NOT ported). The dialect
//! sequence synthesis lives in `sampler/src/client.rs`.

use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::stream::{BoxStream, Stream};

use xai_grok_sampling_types::{
    ConversationItem, ConversationResponse, ResponseModelMetadata, SamplingError, StopReason,
    TokenUsage, messages as messages_types, rs,
};

use crate::doom_loop_recovery::FailedResponseCapture;
use crate::events::{SamplingChannel, SamplingErrorInfo, SamplingEvent, ToolSearchStatus};
use crate::metrics::InferenceLatencyStats;
use crate::types::{RequestId, ResponsesStreamItem};

/// Wire values of `incomplete_details.reason` on an `Incomplete` response.
/// The xAI server emits the three `max_*` values; `content_filter` is OpenAI vocabulary, kept for spec compatibility.
const INCOMPLETE_REASON_MAX_OUTPUT_TOKENS: &str = "max_output_tokens";
/// The model's context window was exhausted mid-generation (xAI extension).
const INCOMPLETE_REASON_MAX_PROMPT_TOKENS: &str = "max_prompt_tokens";
/// A server-side time limit cut generation short (xAI extension).
const INCOMPLETE_REASON_MAX_TIME_LIMIT: &str = "max_time_limit";

/// Applied to a `tool_search_call` whose `arguments` omits `limit`. The authoritative value
/// is `TOOL_SEARCH_DEFAULT_LIMIT` at
/// `xai-grok-sampling-types/src/conversation/responses.rs:960`: the admitted route passes it
/// to `tool_search_declaration_entry` at :916 and that function interpolates it into the
/// declaration's `limit` description at :1038-1039. It is `pub(super)`, so this crate cannot
/// import it — `the_declaration_documents_the_sampler_default_limit` pins this copy against the
/// declaration text the model is sent.
const TOOL_SEARCH_DEFAULT_LIMIT: u64 = 8;

/// Returns whether a Responses API event reflects real model progress rather than a liveness-only heartbeat or status transition.
pub(crate) fn responses_event_has_meaningful_content(event: &rs::ResponseStreamEvent) -> bool {
    use rs::ResponseStreamEvent;

    match event {
        ResponseStreamEvent::ResponseCreated(_)
        | ResponseStreamEvent::ResponseInProgress(_)
        | ResponseStreamEvent::ResponseQueued(_) => false,
        ResponseStreamEvent::ResponseOutputTextDelta(event) => !event.delta.is_empty(),
        ResponseStreamEvent::ResponseOutputTextDone(event) => !event.text.is_empty(),
        ResponseStreamEvent::ResponseRefusalDelta(event) => !event.delta.is_empty(),
        ResponseStreamEvent::ResponseRefusalDone(event) => !event.refusal.is_empty(),
        ResponseStreamEvent::ResponseFunctionCallArgumentsDelta(event) => !event.delta.is_empty(),
        ResponseStreamEvent::ResponseFunctionCallArgumentsDone(event) => {
            !event.arguments.is_empty() || event.name.as_ref().is_some_and(|name| !name.is_empty())
        }
        ResponseStreamEvent::ResponseReasoningSummaryTextDelta(event) => !event.delta.is_empty(),
        ResponseStreamEvent::ResponseReasoningSummaryTextDone(event) => !event.text.is_empty(),
        ResponseStreamEvent::ResponseReasoningTextDelta(event) => !event.delta.is_empty(),
        ResponseStreamEvent::ResponseReasoningTextDone(event) => !event.text.is_empty(),
        ResponseStreamEvent::ResponseMCPCallArgumentsDelta(event) => !event.delta.is_empty(),
        ResponseStreamEvent::ResponseMCPCallArgumentsDone(event) => !event.arguments.is_empty(),
        ResponseStreamEvent::ResponseCodeInterpreterCallCodeDelta(event) => !event.delta.is_empty(),
        ResponseStreamEvent::ResponseCodeInterpreterCallCodeDone(event) => !event.code.is_empty(),
        ResponseStreamEvent::ResponseCustomToolCallInputDelta(event) => !event.delta.is_empty(),
        ResponseStreamEvent::ResponseCustomToolCallInputDone(event) => !event.input.is_empty(),
        // async-openai 0.42.1 added the audio and shell-call stream events; they carry model
        // content, so they are meaningful progress exactly like the other delta/done events.
        ResponseStreamEvent::ResponseAudioDelta(event) => !event.delta.is_empty(),
        ResponseStreamEvent::ResponseAudioTranscriptDelta(event) => !event.delta.is_empty(),
        ResponseStreamEvent::ResponseShellCallCommandDelta(event) => !event.delta.is_empty(),
        ResponseStreamEvent::ResponseShellCallOutputContentDelta(event) => {
            event.delta.stdout.as_deref().is_some_and(|s| !s.is_empty())
                || event.delta.stderr.as_deref().is_some_and(|s| !s.is_empty())
        }
        ResponseStreamEvent::ResponseAudioDone(_)
        | ResponseStreamEvent::ResponseAudioTranscriptDone(_)
        | ResponseStreamEvent::ResponseShellCallCommandAdded(_)
        | ResponseStreamEvent::ResponseShellCallCommandDone(_)
        | ResponseStreamEvent::ResponseShellCallOutputContentDone(_) => true,
        ResponseStreamEvent::ResponseFailed(event) => {
            !event.response.output.is_empty()
                || event
                    .response
                    .usage
                    .as_ref()
                    .is_some_and(|usage| usage.output_tokens > 0)
        }
        ResponseStreamEvent::ResponseCompleted(_)
        | ResponseStreamEvent::ResponseIncomplete(_)
        | ResponseStreamEvent::ResponseOutputItemAdded(_)
        | ResponseStreamEvent::ResponseOutputItemDone(_)
        | ResponseStreamEvent::ResponseContentPartAdded(_)
        | ResponseStreamEvent::ResponseContentPartDone(_)
        | ResponseStreamEvent::ResponseFileSearchCallInProgress(_)
        | ResponseStreamEvent::ResponseFileSearchCallSearching(_)
        | ResponseStreamEvent::ResponseFileSearchCallCompleted(_)
        | ResponseStreamEvent::ResponseWebSearchCallInProgress(_)
        | ResponseStreamEvent::ResponseWebSearchCallSearching(_)
        | ResponseStreamEvent::ResponseWebSearchCallCompleted(_)
        | ResponseStreamEvent::ResponseReasoningSummaryPartAdded(_)
        | ResponseStreamEvent::ResponseReasoningSummaryPartDone(_)
        | ResponseStreamEvent::ResponseImageGenerationCallCompleted(_)
        | ResponseStreamEvent::ResponseImageGenerationCallGenerating(_)
        | ResponseStreamEvent::ResponseImageGenerationCallInProgress(_)
        | ResponseStreamEvent::ResponseImageGenerationCallPartialImage(_)
        | ResponseStreamEvent::ResponseMCPCallCompleted(_)
        | ResponseStreamEvent::ResponseMCPCallFailed(_)
        | ResponseStreamEvent::ResponseMCPCallInProgress(_)
        | ResponseStreamEvent::ResponseMCPListToolsCompleted(_)
        | ResponseStreamEvent::ResponseMCPListToolsFailed(_)
        | ResponseStreamEvent::ResponseMCPListToolsInProgress(_)
        | ResponseStreamEvent::ResponseCodeInterpreterCallInProgress(_)
        | ResponseStreamEvent::ResponseCodeInterpreterCallInterpreting(_)
        | ResponseStreamEvent::ResponseCodeInterpreterCallCompleted(_)
        | ResponseStreamEvent::ResponseOutputTextAnnotationAdded(_)
        | ResponseStreamEvent::ResponseError(_) => true,
    }
}

pub(crate) fn responses_event_may_have_output(event: &rs::ResponseStreamEvent) -> bool {
    !matches!(event, rs::ResponseStreamEvent::ResponseError(_))
        && responses_event_has_meaningful_content(event)
}

/// The key a tool-discovery item is paired on: the wire's `call_id`, the field a
/// `tool_search_output` uses to name the call it answers. A server-executed item has no
/// client to run the search, so it keys to `None`.
fn discovery_call_id(
    execution: rs::ToolSearchExecutionType,
    call_id: Option<&str>,
) -> Option<&str> {
    match execution {
        rs::ToolSearchExecutionType::Client => call_id,
        rs::ToolSearchExecutionType::Server => None,
    }
}

/// Map the answer item's donor status onto the IR's view of it.
/// The donor `FunctionCallOutputStatusEnum` (async-openai 0.42.1) has three variants and no
/// `error`, so [`ToolSearchStatus::Error`] is not reachable from here; the donor's `Incomplete`
/// has no IR counterpart and lands on [`ToolSearchStatus::Unknown`], whose provider spelling the
/// T13 payload does not carry. A `status` outside the donor's set never reaches this function:
/// it fails the typed `rs::ResponseStreamEvent` read (`xai-grok-sampler/src/client.rs:389`) and
/// `repair_gateway_event` backfills no `status` for a `tool_search_output` item — the type match
/// inside `repair_output_item` fills `message`, `reasoning` and `compaction` only
/// (`xai-grok-sampler/src/client.rs:737`) — so the attempt ends with
/// `SamplingError::Serialization` (`xai-grok-sampler/src/client.rs:467`), which the stream loop
/// surfaces as `SamplingEvent::Failed` (`xai-grok-sampler/src/stream/responses.rs:375-376`), rather
/// than the frame being skipped. The decoder's only per-frame skip, `Ok(None)` at
/// `xai-grok-sampler/src/client.rs:418`, is gated on an event type outside
/// `RESPONSES_KNOWN_EVENT_TYPES` on the Codex dialect (`xai-grok-sampler/src/client.rs:411`).
fn tool_search_output_status(status: rs::FunctionCallOutputStatusEnum) -> ToolSearchStatus {
    match status {
        rs::FunctionCallOutputStatusEnum::InProgress => ToolSearchStatus::InProgress,
        rs::FunctionCallOutputStatusEnum::Completed => ToolSearchStatus::Completed,
        rs::FunctionCallOutputStatusEnum::Incomplete => ToolSearchStatus::Unknown,
    }
}
/// Whether a completed response leaves a pending CLIENT tool call behind.
///
/// Extracted from the completion handler so the seventh variant is pinned by a test:
/// a `tool_search_call` is answered by the `tool_search_output` the provider mints,
/// never by a `function_call_output` from us, so a discovery item must NOT trip the
/// tool-call stop path (it would report a stop reason that promises a result the client
/// is never asked to send). Cut review W21R1-10 asked for this arm to be witnessed
/// rather than asserted in a comment.
fn response_has_pending_tool_calls(items: &[ConversationItem]) -> bool {
    items.iter().any(|i| match i {
        ConversationItem::Assistant(a) => !a.tool_calls.is_empty(),
        ConversationItem::Discovery { .. }
        | ConversationItem::System(_)
        | ConversationItem::User(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::BackendToolCall(_)
        | ConversationItem::Reasoning(_) => false,
    })
}

fn item_refusal(item: &rs::OutputItem) -> Option<&str> {
    let rs::OutputItem::Message(message) = item else {
        return None;
    };
    message.content.iter().find_map(|part| match part {
        rs::OutputMessageContent::Refusal(r) => Some(r.refusal.as_str()),
        _ => None,
    })
}

fn response_refusal(response: &rs::Response) -> Option<&str> {
    response.output.iter().find_map(item_refusal).or_else(|| {
        response
            .incomplete_details
            .as_ref()
            .filter(|details| {
                xai_grok_sampling_types::ApiErrorCode::parse(&details.reason).is_policy_refusal()
            })
            .map(|_| "")
    })
}

fn response_failure(response: &rs::Response) -> SamplingError {
    let code = response.error.as_ref().and_then(|e| {
        serde_json::to_value(&e.code)
            .ok()
            .and_then(|v| v.as_str().map(xai_grok_sampling_types::ApiErrorCode::parse))
    });
    SamplingError::StreamError {
        error_type: "response.failed".into(),
        message: response
            .error
            .as_ref()
            .map(|e| e.message.clone())
            .unwrap_or_else(|| "Response failed with unknown error".into()),
        code,
    }
}

/// The unary endpoint has no later event to disambiguate a partial snapshot.
pub(crate) fn validate_unary_terminal(response: &rs::Response) -> Result<(), SamplingError> {
    if response_refusal(response).is_some() {
        return Err(SamplingError::StreamError {
            error_type: "content_filter".into(),
            message: "Provider policy refusal".into(),
            code: None,
        });
    }
    let complete = match response.status {
        rs::Status::Completed => true,
        rs::Status::Incomplete => response.incomplete_details.as_ref().is_some_and(|details| {
            matches!(
                details.reason.as_str(),
                INCOMPLETE_REASON_MAX_OUTPUT_TOKENS
                    | INCOMPLETE_REASON_MAX_PROMPT_TOKENS
                    | INCOMPLETE_REASON_MAX_TIME_LIMIT
            )
        }),
        _ => false,
    };
    if complete && response.error.is_none() {
        Ok(())
    } else {
        Err(response_failure(response))
    }
}

/// Copy everything the Doom-loop capture needs out of a frame.
/// Any frame that names tool activity or compaction state vetoes the replay, since reasoning must never be retried without the item it is bound to.
fn observe_for_recovery(capture: &FailedResponseCapture, event: &rs::ResponseStreamEvent) {
    use rs::ResponseStreamEvent as Event;
    if !capture.is_armed() {
        return;
    }
    match event {
        Event::ResponseOutputTextDelta(text) => capture.record_output_delta(
            text.output_index,
            text.content_index,
            text.item_id.clone(),
            &text.delta,
        ),
        Event::ResponseOutputTextDone(text) => capture.record_output_done(
            text.output_index,
            text.content_index,
            text.item_id.clone(),
            text.text.clone(),
        ),
        Event::ResponseReasoningTextDelta(reasoning) => capture.record_reasoning_delta(
            reasoning.output_index,
            reasoning.content_index,
            reasoning.item_id.clone(),
            &reasoning.delta,
        ),
        Event::ResponseReasoningTextDone(reasoning) => capture.record_reasoning_done(
            reasoning.output_index,
            reasoning.content_index,
            reasoning.item_id.clone(),
            reasoning.text.clone(),
        ),
        Event::ResponseReasoningSummaryTextDelta(summary) => capture
            .record_reasoning_summary_delta(
                summary.output_index,
                summary.summary_index,
                summary.item_id.clone(),
                &summary.delta,
            ),
        Event::ResponseReasoningSummaryTextDone(summary) => capture.record_reasoning_summary_done(
            summary.output_index,
            summary.summary_index,
            summary.item_id.clone(),
            summary.text.clone(),
        ),
        Event::ResponseOutputItemAdded(added) => capture.record_item_start(&added.item),
        Event::ResponseOutputItemDone(done) => {
            capture.record_output_item(done.output_index, &done.item);
        }
        Event::ResponseCompleted(completed) => {
            capture.record_terminal_output(&completed.response.output);
        }
        Event::ResponseIncomplete(incomplete) => {
            capture.record_terminal_output(&incomplete.response.output);
        }
        // Frames that only name in-flight tool work
        // The item they belong to may never complete on this attempt, so the frame itself is the notice that a call was in flight
        Event::ResponseFunctionCallArgumentsDelta(_)
        | Event::ResponseFunctionCallArgumentsDone(_)
        | Event::ResponseCustomToolCallInputDelta(_)
        | Event::ResponseCustomToolCallInputDone(_)
        | Event::ResponseCodeInterpreterCallCodeDelta(_)
        | Event::ResponseCodeInterpreterCallCodeDone(_)
        | Event::ResponseCodeInterpreterCallInProgress(_)
        | Event::ResponseCodeInterpreterCallInterpreting(_)
        | Event::ResponseCodeInterpreterCallCompleted(_)
        | Event::ResponseFileSearchCallInProgress(_)
        | Event::ResponseFileSearchCallSearching(_)
        | Event::ResponseFileSearchCallCompleted(_)
        | Event::ResponseWebSearchCallInProgress(_)
        | Event::ResponseWebSearchCallSearching(_)
        | Event::ResponseWebSearchCallCompleted(_)
        | Event::ResponseImageGenerationCallInProgress(_)
        | Event::ResponseImageGenerationCallGenerating(_)
        | Event::ResponseImageGenerationCallCompleted(_)
        | Event::ResponseMCPCallInProgress(_)
        | Event::ResponseMCPCallCompleted(_)
        | Event::ResponseMCPCallFailed(_)
        | Event::ResponseMCPCallArgumentsDelta(_)
        | Event::ResponseMCPCallArgumentsDone(_) => capture.record_unreplayable(),
        _ => {}
    }
}

/// Transform a raw Responses API event stream into a stream of [`SamplingEvent`]s.
/// `None` (check disabled) leaves the response untouched.
pub fn stream_responses<'a, T>(
    raw_stream: BoxStream<'a, Result<T, SamplingError>>,
    model_metadata: Option<ResponseModelMetadata>,
    request_id: RequestId,
    idle_timeout: Duration,
    doom_loop: Option<crate::doom_loop::DoomLoopSignalCollector>,
) -> impl Stream<Item = SamplingEvent> + Send + 'a
where
    T: Into<ResponsesStreamItem> + Send + 'a,
{
    stream_responses_tracked(
        raw_stream,
        model_metadata,
        request_id,
        idle_timeout,
        doom_loop,
        Arc::new(AtomicBool::new(false)),
        FailedResponseCapture::default(),
    )
}

pub(crate) fn stream_responses_tracked<'a, T>(
    raw_stream: BoxStream<'a, Result<T, SamplingError>>,
    model_metadata: Option<ResponseModelMetadata>,
    request_id: RequestId,
    idle_timeout: Duration,
    doom_loop: Option<crate::doom_loop::DoomLoopSignalCollector>,
    output_observed: Arc<AtomicBool>,
    failed_response: FailedResponseCapture,
) -> impl Stream<Item = SamplingEvent> + Send + 'a
where
    T: Into<ResponsesStreamItem> + Send + 'a,
{
    async_stream::stream! {
        use rs::{ResponseStreamEvent, Status};

        let decode_region = crate::span_timing::Region::from_span(tracing::info_span!(
            "sampling.stream_decode",
            ttft_ms = tracing::field::Empty,
            ttlb_ms = tracing::field::Empty,
            output_tokens = tracing::field::Empty,
            chunk_count = tracing::field::Empty,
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

        let mut final_response: Option<rs::Response> = None;
        let mut refusal: Option<String> = None;
        // Opening a client search card before the terminal would leave it
        // spinning after a late refusal, since no answer will be dispatched.
        let mut discovery_updates = Vec::new();
        let mut expected_status = Status::Completed;
        let mut chunk_index: u64 = 0;
        let mut message_chunk_count: u64 = 0;
        let mut first_token_emitted = false;
        let mut reasoning_acc = String::new();
        let mut last_content_chunk_at = Instant::now();

        // Maps Responses API `output_index` to our tool-only `tool_index`.
        // Populated when `ResponseOutputItemAdded` carries a `FunctionCall`
        // Later `ResponseFunctionCallArgumentsDelta` events look up `output_index` here to find the matching `tool_index`
        let mut output_to_tool_index: BTreeMap<u32, u32> = BTreeMap::new();
        let mut next_tool_index: u32 = 0;

        let mut stream = raw_stream;
        loop {
            let event_result = match tokio::time::timeout(idle_timeout, stream.next()).await {
                Ok(Some(event_result)) => event_result,
                Ok(None) => break,
                Err(_) if refusal.is_some() => break,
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

            let item = match event_result {
                Ok(item) => item.into(),
                Err(_) if refusal.is_some() => break,
                Err(err) => {
                    yield SamplingEvent::Failed {
                        request_id: request_id.clone(),
                        error: SamplingErrorInfo::from(&err),
                    };
                    return;
                }
            };

            let event = match item {
                ResponsesStreamItem::Event(event) => event,
                ResponsesStreamItem::Heartbeat => {
                    last_content_chunk_at = Instant::now();
                    continue;
                }
            };

            if responses_event_may_have_output(&event) {
                output_observed.store(true, Ordering::Relaxed);
            }

            // Refusals can precede a final message, coexist with calls or be
            // reported only by the terminal snapshot. Never replay that frame.
            let detail = match &event {
                ResponseStreamEvent::ResponseRefusalDelta(e) => {
                    refusal.get_or_insert_with(String::new).push_str(&e.delta);
                    None
                }
                ResponseStreamEvent::ResponseRefusalDone(e) => Some(e.refusal.as_str()),
                ResponseStreamEvent::ResponseOutputItemAdded(e) => item_refusal(&e.item),
                ResponseStreamEvent::ResponseOutputItemDone(e) => item_refusal(&e.item),
                ResponseStreamEvent::ResponseCompleted(e) => response_refusal(&e.response),
                ResponseStreamEvent::ResponseIncomplete(e) => response_refusal(&e.response),
                ResponseStreamEvent::ResponseFailed(e) => response_refusal(&e.response),
                _ => None,
            };
            if let Some(detail) = detail
                && (!detail.is_empty() || refusal.is_none())
            {
                refusal = Some(detail.to_owned());
            }
            let is_terminal_response = matches!(
                &event,
                ResponseStreamEvent::ResponseCompleted(_)
                    | ResponseStreamEvent::ResponseIncomplete(_)
                    | ResponseStreamEvent::ResponseFailed(_)
                    | ResponseStreamEvent::ResponseError(_)
            );
            if refusal.is_none() {
                observe_for_recovery(&failed_response, &event);
            } else if !is_terminal_response {
                continue;
            }

            if !is_terminal_response
                && let Some(triggers) = doom_loop.as_ref().and_then(|c| c.abort_triggers())
            {
                let all_triggers = doom_loop
                    .as_ref()
                    .map(|collector| {
                        collector
                            .take()
                            .into_iter()
                            .map(|signal| signal.raw)
                            .collect()
                    })
                    .unwrap_or_default();
                yield SamplingEvent::DoomLoopSignals {
                    request_id: request_id.clone(),
                    triggers: all_triggers,
                };
                let err = SamplingError::DoomLoopDetected {
                    triggers,
                    aborted_at_chunk: Some(chunk_index),
                };
                yield SamplingEvent::Failed {
                    request_id: request_id.clone(),
                    error: SamplingErrorInfo::from(&err),
                };
                return;
            }

            let event_has_content = responses_event_has_meaningful_content(&event);

            // Track whether ResponseIncomplete should break the loop after the content-aware idle check below
            let mut should_break = false;

            match event {
                ResponseStreamEvent::ResponseOutputTextDelta(text_delta_event) => {
                    let delta = text_delta_event.delta;
                    if !delta.is_empty() {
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
                            text: delta,
                            chunk_index,
                        };
                    }
                }

                ResponseStreamEvent::ResponseReasoningSummaryTextDelta(summary_event) => {
                    let delta = summary_event.delta;
                    if !delta.is_empty() {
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
                            text: delta,
                            chunk_index,
                        };
                    }
                }

                ResponseStreamEvent::ResponseReasoningTextDelta(reasoning_event) => {
                    let delta = reasoning_event.delta;
                    if !delta.is_empty() {
                        if !first_token_emitted {
                            first_token_emitted = true;
                            yield SamplingEvent::FirstToken {
                                request_id: request_id.clone(),
                            };
                        }
                        chunk_index += 1;
                        reasoning_acc.push_str(&delta);
                        yield SamplingEvent::ChannelToken {
                            request_id: request_id.clone(),
                            channel: SamplingChannel::Reasoning,
                            text: delta,
                            chunk_index,
                        };
                    }
                }

                // Start of a Responses FunctionCall: emit the initial id and name, and remember the output_index to tool_index mapping
                ResponseStreamEvent::ResponseOutputItemAdded(added_event) => {
                    if let rs::OutputItem::FunctionCall(fc) = added_event.item {
                        let tool_index = next_tool_index;
                        next_tool_index += 1;
                        output_to_tool_index.insert(added_event.output_index, tool_index);

                        yield SamplingEvent::ToolCallDelta {
                            request_id: request_id.clone(),
                            tool_index,
                            id: Some(fc.call_id),
                            name: Some(fc.name),
                            arguments_delta: None,
                        };
                    }
                }

                // Continuation chunk for a streaming FunctionCall's args.
                // The delta is dropped silently when no preceding OutputItemAdded mapped its output_index
                ResponseStreamEvent::ResponseFunctionCallArgumentsDelta(args_event) => {
                    let delta = args_event.delta;
                    if !delta.is_empty()
                        && let Some(&tool_index) =
                            output_to_tool_index.get(&args_event.output_index)
                    {
                        yield SamplingEvent::ToolCallDelta {
                            request_id: request_id.clone(),
                            tool_index,
                            id: None,
                            name: None,
                            arguments_delta: Some(delta),
                        };
                    }
                }

                ResponseStreamEvent::ResponseCompleted(completed_event) => {
                    final_response = Some(completed_event.response);
                }

                ResponseStreamEvent::ResponseIncomplete(incomplete_event) => {
                    expected_status = Status::Incomplete;
                    final_response = Some(incomplete_event.response);
                    should_break = true;
                }

                ResponseStreamEvent::ResponseFailed(failed_event) => {
                    if refusal.is_none() {
                        let err = response_failure(&failed_event.response);
                        if !err.is_policy_refusal() {
                            yield SamplingEvent::Failed {
                                request_id,
                                error: SamplingErrorInfo::from(&err),
                            };
                            return;
                        }
                        refusal = Some(String::new());
                    }
                    final_response = Some(failed_event.response);
                    break;
                }

                ResponseStreamEvent::ResponseError(error_event) => {
                    if refusal.is_some() {
                        break;
                    }
                    let err = SamplingError::StreamError {
                        error_type: "response.error".into(),
                        message: error_event.message,
                        code: error_event.code.as_deref().map(xai_grok_sampling_types::ApiErrorCode::parse),
                    };
                    yield SamplingEvent::Failed {
                        request_id,
                        error: SamplingErrorInfo::from(&err),
                    };
                    return;
                }

                // ── Backend-hosted tool lifecycle events ────────────
                // These tools are executed server-side by the agentic sampler
                // We emit progress events so the shell/pager can show status to the user

                // Web search
                ResponseStreamEvent::ResponseWebSearchCallInProgress(ev) => {
                    yield SamplingEvent::BackendToolCallStarted {
                        request_id: request_id.clone(),
                        call_id: ev.item_id.clone(),
                        name: "web_search".to_string(),
                    };
                }
                // Completed/Searching carry no data; the real payload arrives via ResponseOutputItemDone(WebSearchCall) below
                ResponseStreamEvent::ResponseWebSearchCallCompleted(_)
                | ResponseStreamEvent::ResponseWebSearchCallSearching(_) => {}

                // Code interpreter runs server-side, like web/x search
                // The shell renders that as a client `tool_use` and `user` `tool_result` split grok has no HostedTool::CodeInterpreter, so these events never arrive under the current hosted-tool set
                // The started event fires on InProgress; the full payload (code and outputs) rides ResponseOutputItemDone(CodeInterpreterCall) below
                ResponseStreamEvent::ResponseCodeInterpreterCallInProgress(ev) => {
                    yield SamplingEvent::BackendToolCallStarted {
                        request_id: request_id.clone(),
                        call_id: ev.item_id.clone(),
                        name: "code_interpreter".to_string(),
                    };
                }
                // Interpreting/Completed carry no payload; the result arrives via ResponseOutputItemDone(CodeInterpreterCall) below
                ResponseStreamEvent::ResponseCodeInterpreterCallInterpreting(_)
                | ResponseStreamEvent::ResponseCodeInterpreterCallCompleted(_) => {}

                // OutputItemDone carries the full result for backend tools.
                // For WebSearchCall this includes the query and source URLs.
                // For CustomToolCall this includes x_search results.
                ResponseStreamEvent::ResponseOutputItemDone(done_event) => {
                    match &done_event.item {
                        rs::OutputItem::WebSearchCall(ws) => {
                            let result = serde_json::to_value(ws).ok();
                            yield SamplingEvent::BackendToolCallCompleted {
                                request_id: request_id.clone(),
                                call_id: ws.id.clone(),
                                name: "web_search".to_string(),
                                result,
                            };
                        }
                        // X search results arrive as CustomToolCall with names like x_keyword_search, x_semantic_search, etc
                        // Use "x_search" consistently (matching the Started event)
                        // The specific sub-type is in the serialized result payload and extracted by the pager from raw_output.name
                        rs::OutputItem::CustomToolCall(ct) if ct.name == "apply_patch" => {
                            // Only the reconciled terminal item becomes executable.
                            let tool_index = next_tool_index;
                            next_tool_index += 1;
                            yield SamplingEvent::ToolCallDelta {
                                request_id: request_id.clone(),
                                tool_index,
                                id: Some(ct.call_id.clone()),
                                name: Some(ct.name.clone()),
                                arguments_delta: Some(serde_json::json!({"patch":ct.input}).to_string()),
                            };
                        }
                        rs::OutputItem::CustomToolCall(ct) => {
                            let result = serde_json::to_value(ct).ok();
                            yield SamplingEvent::BackendToolCallCompleted {
                                request_id: request_id.clone(),
                                call_id: ct.id.clone(),
                                name: "x_search".to_string(),
                                result,
                            };
                        }
                        // Code interpreter: the full call (code and outputs) rides the done item
                        // The completed event uses the shared "code_interpreter" name (matching the Started event)
                        rs::OutputItem::CodeInterpreterCall(ci) => {
                            let result = serde_json::to_value(ci).ok();
                            yield SamplingEvent::BackendToolCallCompleted {
                                request_id: request_id.clone(),
                                call_id: ci.id.clone(),
                                name: "code_interpreter".to_string(),
                                result,
                            };
                        }
                        // Tool discovery, client-executed: the provider asks us to run the search.
                        // `query` and `limit` are read out of the `arguments` OBJECT, which is
                        // empty on the `added` skeleton and populated on this completed copy;
                        // a `done` copy that never reached `completed` is not answered.
                        rs::OutputItem::ToolSearchCall(tsc) => {
                            let key = discovery_call_id(tsc.execution, tsc.call_id.as_deref())
                                .filter(|_| tsc.status == rs::FunctionCallStatus::Completed);
                            if let Some(call_id) = key {
                                discovery_updates.push(SamplingEvent::ToolSearchCallReceived {
                                    request_id: request_id.clone(),
                                    call_id: call_id.to_string(),
                                    query: tsc
                                        .arguments
                                        .get("query")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    limit: tsc
                                        .arguments
                                        .get("limit")
                                        .and_then(serde_json::Value::as_u64)
                                        .unwrap_or(TOOL_SEARCH_DEFAULT_LIMIT),
                                });
                            }
                        }
                        // The search ANSWER, decoded. `result_count` is the length of the item's
                        // own `tools` array; `status` is the item's own state, not a constant.
                        // The definitions themselves stop at this arm: the event has no field for
                        // them. `response_to_conversation_items` maps this item onto its own
                        // `ConversationItem::Discovery` carrier rather than refusing it
                        // (`xai-grok-sampling-types/src/conversation/responses.rs:141-164`).
                        rs::OutputItem::ToolSearchOutput(tso) => {
                            if let Some(call_id) =
                                discovery_call_id(tso.execution, tso.call_id.as_deref())
                            {
                                discovery_updates.push(SamplingEvent::ToolSearchCompleted {
                                    request_id: request_id.clone(),
                                    call_id: call_id.to_string(),
                                    result_count: tso.tools.len(),
                                    status: tool_search_output_status(tso.status),
                                });
                            }
                        }
                        _ => {}
                    }
                }

                // CustomToolCallInputDelta is x_search in-progress streaming.
                // Emit a started event on first delta per item_id.
                ResponseStreamEvent::ResponseCustomToolCallInputDone(ev) => {
                    yield SamplingEvent::BackendToolCallStarted {
                        request_id: request_id.clone(),
                        call_id: ev.item_id.clone(),
                        name: "x_search".to_string(),
                    };
                }

                // All other events (intermediate progress, annotations, image gen, file search, etc.) need no action
                _ => {}
            }

            if event_has_content {
                last_content_chunk_at = Instant::now();
            } else if last_content_chunk_at.elapsed() > idle_timeout {
                let err = SamplingError::IdleTimeout {
                    elapsed_secs: idle_timeout.as_secs(),
                };
                yield SamplingEvent::Failed {
                    request_id: request_id.clone(),
                    error: SamplingErrorInfo::from(&err),
                };
                return;
            }

            if should_break {
                break;
            }
        }

        // ── Build the final response ─────────────────────────────────
        let mut response = match final_response {
            Some(r) => r,
            None => {
                if refusal.is_some() {
                    yield super::refusal_without_terminal(request_id);
                } else {
                    yield super::invalid_terminal(request_id, "No ResponseCompleted or ResponseIncomplete event received from Responses API");
                }
                return;
            }
        };

        // Billing fields (`prompt_tokens`, `completion_tokens`, `cached_prompt_tokens`, `reasoning_tokens`) are the cumulative wire values
        // The SSE decoder (`deserialize_response_event`) has already rewritten `u.total_tokens` to `context_details.input + output`
        let usage = response.usage.as_ref().map(|u| TokenUsage {
            prompt_tokens: u.input_tokens,
            completion_tokens: u.output_tokens,
            total_tokens: u.total_tokens,
            reasoning_tokens: u.output_tokens_details.reasoning_tokens,
            cached_prompt_tokens: u.input_tokens_details.cached_tokens,
            cache_creation_prompt_tokens: u
                .input_tokens_details
                .cache_write_tokens
                .map(|v| v.max(0) as u32)
                .unwrap_or(0),
            cache_creation_5m_input_tokens: 0,
            cache_creation_1h_input_tokens: 0,
        });

        let cost_usd_ticks = response
            .metadata
            .as_mut()
            .and_then(|m| m.remove(crate::client::COST_USD_TICKS_METADATA_KEY))
            .and_then(|s| s.parse::<i64>().ok());

        if refusal.is_some() {
            yield SamplingEvent::Completed {
                request_id,
                response: Box::new(super::refusal_response(
                    usage, cost_usd_ticks, Some(response.model), refusal.filter(|message| !message.is_empty()),
                )),
                metrics: InferenceLatencyStats::from_timestamps(stream_start, &chunk_timestamps, Instant::now()),
            };
            return;
        }
        if response.status != expected_status || response.error.is_some() {
            yield SamplingEvent::Failed {
                request_id,
                error: SamplingErrorInfo::from(&response_failure(&response)),
            };
            return;
        }
        let status = response.status.clone();
        // Wire reason for an incomplete response (the `INCOMPLETE_REASON_*` values above)
        // It is captured before `response` is consumed below
        let incomplete_reason = response
            .incomplete_details
            .as_ref()
            .map(|d| d.reason.clone());

        // Convert to ConversationItem(s); patch in accumulated reasoning text as a fallback when the final response lacks `content` or `summary`
        // The streaming deltas may have arrived out of band
        // Splice policy lives in `inject_streaming_reasoning_fallback`.
        // Fail-closed decode seam (U16): a projection refusal fails the TURN —
        // same shape as the no-response-completed block above — it never
        // silently drops history.
        let mut items = match xai_grok_sampling_types::response_to_conversation_items(response) {
            Ok(items) => items,
            Err(error) => {
                yield SamplingEvent::Failed {
                    request_id: request_id.clone(),
                    error: SamplingErrorInfo::from(&error),
                };
                return;
            }
        };
        xai_grok_sampling_types::inject_streaming_reasoning_fallback(&mut items, reasoning_acc);

        let has_tool_calls = response_has_pending_tool_calls(&items);

        // The single classification of an Incomplete response: the collapsed [`StopReason`] plus the typed raw reason carried to consumers
        // The Responses wire strings never leave this module; the raw reason reuses the Messages wire strings so the shell speaks one vocabulary
        // Only the strings match: the xAI Messages backend itself reports a context cut as `max_tokens`, and only this mapping splits it
        let incomplete_classification: Option<(StopReason, Option<messages_types::StopReason>)> =
            if matches!(status, Status::Incomplete) {
                Some(match incomplete_reason.as_deref() {
                    Some(INCOMPLETE_REASON_MAX_OUTPUT_TOKENS) => (
                        StopReason::Length,
                        Some(messages_types::StopReason::MaxTokens),
                    ),
                    // A prompt-side overflow is the typed context-full terminal (apex-ayl.49
                    // item 1): it is NEVER length-salvaged, so the salvage loop keyed on
                    // `Length` exits structurally. The raw echo is preserved. Provenance:
                    // frozen-spec@2cbc222c §6.3 L4280 (m-2: the with-tools case below still
                    // projects ToolCalls — the recorded pre-existing divergence).
                    Some(INCOMPLETE_REASON_MAX_PROMPT_TOKENS) => (
                        StopReason::ContextWindowExceeded,
                        Some(messages_types::StopReason::ModelContextWindowExceeded),
                    ),
                    // A time-limit cut is a Length cut with no Messages vocabulary word
                    // Log it because the truncation notice the user sees says "output limit"
                    Some(INCOMPLETE_REASON_MAX_TIME_LIMIT) => {
                        tracing::info!(
                            request_id = %request_id,
                            "response cut by the server-side time limit"
                        );
                        (StopReason::Length, None)
                    }
                    // Only an explicit length cut authorizes a continuation.
                    _ => {
                        yield super::invalid_terminal(request_id, "Responses incomplete terminal without a known reason");
                        return;
                    }
                })
            } else {
                None
            };

        // NOTE: tool calls win even over an Incomplete status, the opposite precedence from the Messages backend
        // On the Messages backend Length wins, so the `LengthPolicy` gate can refuse a possibly argument-truncated trailing call
        // The difference is deliberate; don't "fix" it here
        let (stop_reason, raw_stop_reason) = if has_tool_calls {
            // m-2: the conjunct covers BOTH cut classes — post the O1 remap a
            // prompt-overflow classifies as `ContextWindowExceeded`, and the bare
            // `Length` key would silently disable the only diagnostic on exactly
            // the divergent with-tools case
            if matches!(
                incomplete_classification,
                Some((StopReason::Length | StopReason::ContextWindowExceeded, _))
            ) {
                tracing::warn!(
                    request_id = %request_id,
                    "tool calls mask a length-truncated response; arguments may be truncated"
                );
            }
            // Keep the pair coherent: a tool-bearing turn reports ToolCalls with no raw length reason (the warn above is the truncation signal)
            // That preserves the headless output's `tool_use`
            (Some(StopReason::ToolCalls), None)
        } else {
            match status {
                Status::Completed => (Some(StopReason::Stop), None),
                Status::Incomplete => match incomplete_classification {
                    Some((stop, raw)) => (Some(stop), raw.map(|r| r.wire_str())),
                    None => (None, None),
                },
                _ => (None, None),
            }
        };

        let stream_end = Instant::now();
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

        // Warn-only for now: log the server-reported triggers once per request (raw labels only, ZDR-safe) and attach them for callers
        let doom_loop_signals = doom_loop
            .as_ref()
            .map(|collector| collector.take())
            .unwrap_or_default();
        if !doom_loop_signals.is_empty() {
            tracing::warn!(
                request_id = %request_id,
                triggers = ?doom_loop_signals.iter().map(|s| s.raw.as_str()).collect::<Vec<_>>(),
                "server reported doom-loop triggers for this response"
            );
        }

        let conversation_response = ConversationResponse {
            items,
            stop_reason,
            usage,
            cost_usd_ticks,
            message_chunks_emitted: message_chunk_count,
            doom_loop_signals,
            stop_message: None, // not reported on the Responses API
            message_id: None,   // no provider message id on the Responses API
            raw_stop_reason,
            stop_sequence: None,
        };

        for update in discovery_updates {
            yield update;
        }
        yield SamplingEvent::Completed {
            request_id: request_id.clone(),
            response: Box::new(conversation_response),
            metrics,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ResponsesStreamItem;
    use async_openai::types::responses as rs_types;
    use futures_util::stream;
    use std::pin::pin;

    fn rid() -> RequestId {
        RequestId::from("resp-test")
    }

    fn build_response(status: rs_types::Status) -> rs_types::Response {
        rs_types::Response {
            background: None,
            billing: None,
            conversation: None,
            created_at: 0,
            completed_at: None,
            error: None,
            id: "resp_1".into(),
            incomplete_details: None,
            instructions: None,
            max_output_tokens: None,
            metadata: None,
            model: "test-model".into(),
            object: "response".into(),
            output: vec![],
            parallel_tool_calls: None,
            previous_response_id: None,
            prompt: None,
            prompt_cache_key: None,
            prompt_cache_retention: None,
            reasoning: None,
            safety_identifier: None,
            service_tier: None,
            status,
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
        }
    }

    fn empty_completed_response() -> rs_types::Response {
        build_response(rs_types::Status::Completed)
    }

    fn failed_response_with_error(message: &str) -> rs_types::Response {
        let mut r = build_response(rs_types::Status::Failed);
        r.error = Some(rs_types::ResponseError {
            code: rs_types::ResponseErrorCode::ServerError,
            message: message.into(),
            misalignment: None,
        });
        r
    }

    fn text_delta_event(delta: &str) -> rs::ResponseStreamEvent {
        rs::ResponseStreamEvent::ResponseOutputTextDelta(rs_types::ResponseTextDeltaEvent {
            sequence_number: 0,
            item_id: "item-1".into(),
            output_index: 0,
            content_index: 0,
            delta: delta.into(),
            logprobs: None,
        })
    }

    fn completed_event() -> rs::ResponseStreamEvent {
        rs::ResponseStreamEvent::ResponseCompleted(rs_types::ResponseCompletedEvent {
            response: empty_completed_response(),
            sequence_number: 0,
        })
    }

    async fn collect(s: impl Stream<Item = SamplingEvent>) -> Vec<SamplingEvent> {
        let mut out = Vec::new();
        let mut s = pin!(s);
        while let Some(ev) = s.next().await {
            out.push(ev);
        }
        out
    }

    /// A confident signal that aborts on a custom-tool input frame still vetoes the replay.
    /// The frame is the only notice that a call was in flight, and reasoning must never be retried without it.
    /// The same holds for the code-interpreter code frames.
    #[tokio::test]
    async fn an_abort_on_a_tool_input_frame_vetoes_the_replay() {
        for tool_frame in [
            rs::ResponseStreamEvent::ResponseCustomToolCallInputDelta(
                rs_types::ResponseCustomToolCallInputDeltaEvent {
                    sequence_number: 1,
                    output_index: 1,
                    item_id: "custom-1".into(),
                    delta: "{\"q\":".into(),
                },
            ),
            rs::ResponseStreamEvent::ResponseCodeInterpreterCallCodeDelta(
                rs_types::ResponseCodeInterpreterCallCodeDeltaEvent {
                    sequence_number: 1,
                    output_index: 1,
                    item_id: "ci-1".into(),
                    delta: "print(".into(),
                },
            ),
        ] {
            let capture = FailedResponseCapture::armed();
            // A collector that has already seen a confident trigger: the next non-terminal frame aborts the attempt
            let collector = crate::doom_loop::DoomLoopSignalCollector::new(
                xai_grok_sampling_types::DoomLoopRecoveryPolicy::default(),
            );
            collector.absorb(
                xai_grok_sampling_types::doom_loop::DOOM_LOOP_CHECK_EVENT_TYPE,
                r#"{"type":"response.doom_loop_check","doom_loop_check":{"triggers":["tail_repetition:8@thinking"]}}"#,
            );

            // Reasoning is already captured, so an intact replay would carry it: only the veto can empty the capture
            // The collector is armed before the stream runs, so the abort lands on the tool frame
            capture.record_reasoning_delta(0, 0, "reasoning-1".into(), "looping thought");
            let raw = stream::iter(vec![Ok(tool_frame), Ok(completed_event())]).boxed();
            let events = collect(stream_responses_tracked(
                raw,
                None,
                rid(),
                Duration::from_secs(60),
                Some(collector),
                Arc::new(AtomicBool::new(false)),
                capture.clone(),
            ))
            .await;

            assert!(
                matches!(events.last(), Some(SamplingEvent::Failed { .. })),
                "the confident signal aborts the attempt"
            );
            assert!(
                capture.take_items().is_empty(),
                "a turn with a call in flight replays nothing"
            );
        }
    }

    #[tokio::test]
    async fn missing_completed_event_yields_failed() {
        let raw =
            stream::iter(Vec::<Result<rs::ResponseStreamEvent, SamplingError>>::new()).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;

        match events.last().unwrap() {
            SamplingEvent::Failed { error, .. } => {
                assert_eq!(error.kind, crate::events::SamplingErrorKind::Api);
                assert_eq!(error.status_code, None);
                assert!(!error.is_retryable);
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    fn incomplete_event(reason: &str) -> rs::ResponseStreamEvent {
        let mut response = build_response(rs_types::Status::Incomplete);
        response.incomplete_details = Some(rs_types::IncompleteDetails {
            reason: reason.into(),
        });
        rs::ResponseStreamEvent::ResponseIncomplete(rs_types::ResponseIncompleteEvent {
            response,
            sequence_number: 0,
        })
    }

    /// Returns the (collapsed stop reason, raw wire stop reason) for an Incomplete response ending with the given `incomplete_details.reason`.
    async fn stop_reasons_for_incomplete(reason: &str) -> (Option<StopReason>, Option<String>) {
        let raw = stream::iter(vec![
            Ok(text_delta_event("cut")),
            Ok(incomplete_event(reason)),
        ])
        .boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;
        match events.last().unwrap() {
            SamplingEvent::Completed { response, .. } => {
                (response.stop_reason, response.raw_stop_reason.clone())
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    async fn stop_reason_for_incomplete(reason: &str) -> Option<StopReason> {
        stop_reasons_for_incomplete(reason).await.0
    }

    /// A token-budget cut maps to Length (the salvageable class).
    #[tokio::test]
    async fn incomplete_max_output_tokens_maps_to_length() {
        assert_eq!(
            stop_reasons_for_incomplete("max_output_tokens").await,
            (Some(StopReason::Length), Some("max_tokens".to_string()))
        );
    }

    /// Context-window exhaustion ("max_prompt_tokens", the xAI extension) maps to the TYPED
    /// `ContextWindowExceeded` terminal (apex-ayl.49 O1 remap), not the salvageable `Length` class —
    /// a prompt-side overflow can never be fixed by a salvage continue (provably futile). It keeps
    /// its wire distinction in `raw_stop_reason`, in the Messages vocabulary.
    #[tokio::test]
    async fn incomplete_max_prompt_tokens_maps_to_context_window_exceeded() {
        assert_eq!(
            stop_reasons_for_incomplete("max_prompt_tokens").await,
            (
                Some(StopReason::ContextWindowExceeded),
                Some("model_context_window_exceeded".to_string())
            )
        );
    }

    /// A server time-limit cut ("max_time_limit", the xAI extension) is a known Length cut, not the unknown-reason fallback.
    /// It carries no raw reason (the Messages vocabulary has no word for it).
    #[tokio::test]
    async fn incomplete_max_time_limit_maps_to_length() {
        assert_eq!(
            stop_reasons_for_incomplete("max_time_limit").await,
            (Some(StopReason::Length), None)
        );
    }

    /// A moderation cut maps to ContentFilter, never Length: a filter-cut response must not be salvaged and continued by `LengthPolicy`.
    #[tokio::test]
    async fn incomplete_content_filter_maps_to_content_filter() {
        assert_eq!(
            stop_reason_for_incomplete("content_filter").await,
            Some(StopReason::ContentFilter)
        );
    }

    #[test]
    fn unary_failed_and_unclassified_incomplete_responses_are_terminal() {
        let failed = build_response(rs_types::Status::Failed);
        assert!(!validate_unary_terminal(&failed).unwrap_err().is_retryable());
        let mut incomplete = build_response(rs_types::Status::Incomplete);
        assert!(
            !validate_unary_terminal(&incomplete)
                .unwrap_err()
                .is_retryable()
        );
        incomplete.incomplete_details = Some(rs_types::IncompleteDetails {
            reason: "content_filter".into(),
        });
        assert!(
            validate_unary_terminal(&incomplete)
                .unwrap_err()
                .is_policy_refusal()
        );
        assert!(validate_unary_terminal(&empty_completed_response()).is_ok());
    }

    #[tokio::test]
    async fn incomplete_without_known_reason_cannot_authorize_length_salvage() {
        let missing =
            rs::ResponseStreamEvent::ResponseIncomplete(rs_types::ResponseIncompleteEvent {
                response: build_response(rs_types::Status::Incomplete),
                sequence_number: 0,
            });
        for event in [missing, incomplete_event("some_future_reason")] {
            let raw = stream::iter(vec![Ok(text_delta_event("cut")), Ok(event)]).boxed();
            let events = collect(stream_responses(
                raw,
                None,
                rid(),
                Duration::from_secs(1),
                None,
            ))
            .await;
            assert!(matches!(
                events.last(), Some(SamplingEvent::Failed { error, .. }) if !error.is_retryable
            ));
        }
    }

    #[tokio::test]
    async fn refusal_precedes_pending_calls_and_anonymous_failure_never_retries() {
        let mut response = build_response(rs_types::Status::Incomplete);
        response.incomplete_details = Some(rs_types::IncompleteDetails {
            reason: "content_filter".into(),
        });
        response.output.push(rs_types::OutputItem::FunctionCall(
            rs_types::FunctionToolCall {
                arguments: "{".into(),
                call_id: "call".into(),
                name: "search".into(),
                id: None,
                status: None,
                namespace: None,
                caller: None,
                r#async: None,
            },
        ));
        let event =
            rs::ResponseStreamEvent::ResponseIncomplete(rs_types::ResponseIncompleteEvent {
                response,
                sequence_number: 1,
            });
        let raw = stream::iter(vec![Ok(event)]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(1),
            None,
        ))
        .await;
        assert!(
            matches!(events.last(), Some(SamplingEvent::Completed { response, .. })
            if response.stop_reason == Some(StopReason::ContentFilter) && response.tool_calls().is_empty())
        );

        let failed = rs::ResponseStreamEvent::ResponseFailed(rs_types::ResponseFailedEvent {
            response: build_response(rs_types::Status::Failed),
            sequence_number: 1,
        });
        let raw = stream::iter(vec![Ok(text_delta_event("partial")), Ok(failed)]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(1),
            None,
        ))
        .await;
        assert!(
            matches!(events.last(), Some(SamplingEvent::Failed { error, .. })
            if error.status_code.is_none() && !error.is_retryable)
        );
    }

    /// Pins the precedence where tool calls beat an Incomplete status.
    /// A truncated response that still carries a function call reports ToolCalls, not Length.
    /// The pair stays coherent: no raw length reason rides along, so the headless output keeps reporting `tool_use` for tool-bearing turns.
    #[tokio::test]
    async fn incomplete_with_tool_calls_maps_to_tool_calls() {
        let mut response = build_response(rs_types::Status::Incomplete);
        response.incomplete_details = Some(rs_types::IncompleteDetails {
            reason: "max_output_tokens".into(),
        });
        response.output = vec![rs_types::OutputItem::FunctionCall(
            rs_types::FunctionToolCall {
                arguments: "{\"x\":1".into(),
                call_id: "call_1".into(),
                name: "do_thing".into(),
                id: None,
                status: None,
                namespace: None,
                caller: None,
                r#async: None,
            },
        )];
        let event =
            rs::ResponseStreamEvent::ResponseIncomplete(rs_types::ResponseIncompleteEvent {
                response,
                sequence_number: 0,
            });
        let raw = stream::iter(vec![Ok(event)]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;
        match events.last().unwrap() {
            SamplingEvent::Completed { response, .. } => {
                assert_eq!(response.stop_reason, Some(StopReason::ToolCalls));
                assert_eq!(response.raw_stop_reason, None);
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    /// OR1 (apex-ayl.49 m-2 guard pin, green-by-construction — NOT in the RED set): the deliberate
    /// `has_tool_calls -> (ToolCalls, None)` rewrite (the recorded responses/messages precedence
    /// asymmetry) WINS over the O1 `max_prompt_tokens` remap. A context-full Incomplete response
    /// carrying a completed tool call still projects as `ToolCalls` — the L4280 with-tools divergence
    /// persists on this wire (a later parity cut is its own bead). The truncation warn's `matches!`
    /// conjunct is extended to `Length | ContextWindowExceeded` so the diagnostic is not silently
    /// disabled post-remap (source-pinned; the warn is a tracing side-effect, asserted here by the
    /// projected shape).
    #[tokio::test]
    async fn responses_with_tools_context_full_projects_toolcalls_with_warn() {
        let mut response = build_response(rs_types::Status::Incomplete);
        response.incomplete_details = Some(rs_types::IncompleteDetails {
            reason: "max_prompt_tokens".into(),
        });
        response.output = vec![rs_types::OutputItem::FunctionCall(
            rs_types::FunctionToolCall {
                arguments: "{\"x\":1".into(),
                call_id: "call_1".into(),
                name: "do_thing".into(),
                id: None,
                status: None,
                namespace: None,
                caller: None,
                r#async: None,
            },
        )];
        let event =
            rs::ResponseStreamEvent::ResponseIncomplete(rs_types::ResponseIncompleteEvent {
                response,
                sequence_number: 0,
            });
        let raw = stream::iter(vec![Ok(event)]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;
        match events.last().unwrap() {
            SamplingEvent::Completed { response, .. } => {
                assert_eq!(
                    response.stop_reason,
                    Some(StopReason::ToolCalls),
                    "the deliberate with-tools rewrite wins over the O1 remap (recorded divergence)"
                );
                assert_eq!(
                    response.raw_stop_reason,
                    None,
                    "the pair stays coherent: no raw length reason rides along"
                );
            }
            other => panic!("expected Completed(ToolCalls), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn text_delta_then_completed_yields_completed_with_stop() {
        let raw = stream::iter(vec![Ok(text_delta_event("hello")), Ok(completed_event())]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;

        let text_tokens: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                SamplingEvent::ChannelToken {
                    channel: SamplingChannel::Text,
                    text,
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text_tokens, vec!["hello"]);

        match events.last().unwrap() {
            SamplingEvent::Completed { response, .. } => {
                assert_eq!(response.stop_reason, Some(StopReason::Stop));
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    #[test]
    fn empty_failed_response_is_not_treated_as_output() {
        let event = rs::ResponseStreamEvent::ResponseFailed(rs_types::ResponseFailedEvent {
            response: failed_response_with_error("boom"),
            sequence_number: 0,
        });
        assert!(!responses_event_may_have_output(&event));
    }

    #[tokio::test]
    async fn response_failed_preserves_transient_server_code() {
        let failed = rs::ResponseStreamEvent::ResponseFailed(rs_types::ResponseFailedEvent {
            response: failed_response_with_error("boom"),
            sequence_number: 0,
        });
        let raw = stream::iter(vec![Ok(failed)]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;

        match events.last().unwrap() {
            SamplingEvent::Failed { error, .. } => {
                assert_eq!(error.kind, crate::events::SamplingErrorKind::Api);
                assert_eq!(error.status_code, None);
                assert!(error.is_retryable);
                assert!(error.message.contains("boom"));
                // The wire code passes through verbatim; dropping it here would disable strip recovery for coded Responses failures
                assert_eq!(
                    error.error_code,
                    Some(xai_grok_sampling_types::ApiErrorCode::Other(
                        "server_error".into()
                    ))
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// A coded `error` event must carry its code into the Failed info.
    #[tokio::test]
    async fn response_error_event_carries_code_into_failed() {
        let error_event = rs::ResponseStreamEvent::ResponseError(rs_types::ResponseErrorEvent {
            sequence_number: 0,
            code: Some(xai_grok_sampling_types::INVALID_IMAGE_ERROR_CODE.into()),
            message: "could not decode image".into(),
            param: None,
        });
        let raw = stream::iter(vec![Ok(error_event)]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;

        match events.last().unwrap() {
            SamplingEvent::Failed { error, .. } => {
                assert_eq!(
                    error.error_code,
                    Some(xai_grok_sampling_types::ApiErrorCode::InvalidImage)
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn mid_stream_transport_error_yields_failed() {
        let raw = stream::iter(vec![
            Ok(text_delta_event("hi")),
            Err(SamplingError::EventStreamError("conn reset".into())),
        ])
        .boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;

        assert!(
            events
                .iter()
                .any(|e| matches!(e, SamplingEvent::Failed { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, SamplingEvent::Completed { .. }))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn idle_timeout_when_stream_stalls() {
        let raw = stream::iter(vec![Ok(text_delta_event("hi"))])
            .chain(stream::pending())
            .boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_millis(100),
            None,
        ))
        .await;

        match events.last().unwrap() {
            SamplingEvent::Failed { error, .. } => {
                assert_eq!(error.kind, crate::events::SamplingErrorKind::IdleTimeout);
            }
            other => panic!("expected Failed(IdleTimeout), got {other:?}"),
        }
    }

    /// Status-only Responses frames prove that the transport is alive, but must
    /// never become model output. They refresh the liveness deadline between
    /// real deltas; otherwise a long, healthy stream made of auxiliary frames
    /// is incorrectly failed before its next text arrives.
    #[tokio::test(start_paused = true)]
    async fn auxiliary_status_frames_refresh_liveness_without_emitting_model_output() {
        let raw = stream::iter(vec![
            (
                Duration::ZERO,
                ResponsesStreamItem::Event(text_delta_event("before")),
            ),
            (Duration::from_millis(90), ResponsesStreamItem::Heartbeat),
            (Duration::from_millis(90), ResponsesStreamItem::Heartbeat),
            (
                Duration::ZERO,
                ResponsesStreamItem::Event(text_delta_event("after")),
            ),
            (
                Duration::ZERO,
                ResponsesStreamItem::Event(completed_event()),
            ),
        ])
        .then(|(delay, event)| async move {
            tokio::time::sleep(delay).await;
            Ok(event)
        })
        .boxed();

        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_millis(100),
            None,
        ))
        .await;

        let text: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                SamplingEvent::ChannelToken {
                    channel: SamplingChannel::Text,
                    text,
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, ["before", "after"]);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, SamplingEvent::Failed { .. })),
            "auxiliary frames are liveness-only and must not cause an idle failure"
        );
        assert!(matches!(
            events.last(),
            Some(SamplingEvent::Completed { .. })
        ));
    }

    /// A heartbeat extends the deadline once, not forever: if the transport
    /// then goes silent for longer than the configured timeout, the turn still
    /// fails as idle.
    #[tokio::test(start_paused = true)]
    async fn auxiliary_status_frame_does_not_mask_a_later_idle_gap() {
        let raw = stream::iter(vec![
            (
                Duration::ZERO,
                ResponsesStreamItem::Event(text_delta_event("before")),
            ),
            (Duration::from_millis(90), ResponsesStreamItem::Heartbeat),
        ])
        .then(|(delay, event)| async move {
            tokio::time::sleep(delay).await;
            Ok(event)
        })
        .chain(stream::pending())
        .boxed();

        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_millis(100),
            None,
        ))
        .await;

        match events.last() {
            Some(SamplingEvent::Failed { error, .. }) => {
                assert_eq!(error.kind, crate::events::SamplingErrorKind::IdleTimeout);
            }
            other => panic!("expected Failed(IdleTimeout), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn model_metadata_yielded_after_stream_started() {
        let raw = stream::iter(vec![Ok(completed_event())]).boxed();
        let metadata = ResponseModelMetadata {
            context_window: Some(8192),
            ..Default::default()
        };
        let events = collect(stream_responses(
            raw,
            Some(metadata),
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;

        assert!(matches!(
            events.first(),
            Some(SamplingEvent::StreamStarted { .. })
        ));
        assert!(matches!(
            events.get(1),
            Some(SamplingEvent::ModelMetadata { .. })
        ));
    }

    #[test]
    fn meaningful_content_classifier_basics() {
        let event = text_delta_event("foo");
        assert!(responses_event_has_meaningful_content(&event));
        let empty = text_delta_event("");
        assert!(!responses_event_has_meaningful_content(&empty));
        assert!(responses_event_has_meaningful_content(&completed_event()));
    }

    #[test]
    fn output_classifier_covers_non_forwarded_backend_events() {
        let queued = rs::ResponseStreamEvent::ResponseQueued(rs_types::ResponseQueuedEvent {
            sequence_number: 0,
            response: empty_completed_response(),
        });
        assert!(!responses_event_may_have_output(&queued));

        let response_error = rs::ResponseStreamEvent::ResponseError(rs_types::ResponseErrorEvent {
            sequence_number: 1,
            code: Some("server_error".into()),
            message: "failed before output".into(),
            param: None,
        });
        assert!(!responses_event_may_have_output(&response_error));

        let refusal =
            rs::ResponseStreamEvent::ResponseRefusalDelta(rs_types::ResponseRefusalDeltaEvent {
                sequence_number: 1,
                item_id: "item-1".into(),
                output_index: 0,
                content_index: 0,
                delta: "no".into(),
            });
        assert!(responses_event_may_have_output(&refusal));

        let backend_progress = rs::ResponseStreamEvent::ResponseWebSearchCallSearching(
            rs_types::ResponseWebSearchCallSearchingEvent {
                sequence_number: 2,
                output_index: 0,
                item_id: "search-1".into(),
            },
        );
        assert!(responses_event_may_have_output(&backend_progress));
    }

    #[tokio::test]
    async fn tracked_stream_marks_non_forwarded_refusal_as_output() {
        let output_observed = Arc::new(AtomicBool::new(false));
        let refusal =
            rs::ResponseStreamEvent::ResponseRefusalDelta(rs_types::ResponseRefusalDeltaEvent {
                sequence_number: 0,
                item_id: "item-1".into(),
                output_index: 0,
                content_index: 0,
                delta: "no".into(),
            });
        let raw = stream::iter(vec![Ok(refusal), Ok(completed_event())]).boxed();
        let events = collect(stream_responses_tracked(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
            Arc::clone(&output_observed),
            FailedResponseCapture::default(),
        ))
        .await;

        assert!(output_observed.load(Ordering::Relaxed));
        assert!(
            matches!(events.last(), Some(SamplingEvent::Completed { response, .. })
            if response.stop_reason == Some(StopReason::ContentFilter)
                && response.stop_message.as_deref() == Some("no"))
        );
    }

    /// A server-side code-interpreter run is emitted as a generic backend tool call named "code_interpreter", the same shape as x_search.
    /// It starts on InProgress and completes on OutputItemDone.
    #[tokio::test]
    async fn code_interpreter_forwards_backend_tool_call() {
        let in_progress = rs::ResponseStreamEvent::ResponseCodeInterpreterCallInProgress(
            rs_types::ResponseCodeInterpreterCallInProgressEvent {
                sequence_number: 0,
                output_index: 0,
                item_id: "ci-1".into(),
            },
        );
        let done = rs::ResponseStreamEvent::ResponseOutputItemDone(
            rs_types::ResponseOutputItemDoneEvent {
                sequence_number: 1,
                output_index: 0,
                item: rs_types::OutputItem::CodeInterpreterCall(
                    rs_types::CodeInterpreterToolCall {
                        code: Some("print(1)".into()),
                        container_id: "cont-1".into(),
                        id: "ci-1".into(),
                        outputs: None,
                        status: rs_types::CodeInterpreterToolCallStatus::Completed,
                    },
                ),
            },
        );
        let raw = stream::iter(vec![Ok(in_progress), Ok(done), Ok(completed_event())]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;

        assert!(
            events.iter().any(|e| matches!(
                e,
                SamplingEvent::BackendToolCallStarted { call_id, name, .. }
                    if call_id == "ci-1" && name == "code_interpreter"
            )),
            "expected a code_interpreter BackendToolCallStarted, got {events:?}"
        );
        let completed = events.iter().find_map(|e| match e {
            SamplingEvent::BackendToolCallCompleted {
                call_id,
                name,
                result,
                ..
            } if name == "code_interpreter" => Some((call_id.clone(), result.clone())),
            _ => None,
        });
        let (call_id, result) = completed.expect("a code_interpreter BackendToolCallCompleted");
        assert_eq!(call_id, "ci-1");
        let result = result.expect("serialized code-interpreter payload");
        assert_eq!(result.get("code"), Some(&serde_json::json!("print(1)")));
    }

    fn function_call_added_event(
        output_index: u32,
        call_id: &str,
        name: &str,
    ) -> rs::ResponseStreamEvent {
        rs::ResponseStreamEvent::ResponseOutputItemAdded(rs_types::ResponseOutputItemAddedEvent {
            sequence_number: 0,
            output_index,
            item: rs_types::OutputItem::FunctionCall(rs_types::FunctionToolCall {
                arguments: String::new(),
                call_id: call_id.into(),
                name: name.into(),
                id: None,
                status: None,
                namespace: None,
                caller: None,
                r#async: None,
            }),
        })
    }

    fn function_call_args_delta_event(output_index: u32, delta: &str) -> rs::ResponseStreamEvent {
        rs::ResponseStreamEvent::ResponseFunctionCallArgumentsDelta(
            rs_types::ResponseFunctionCallArgumentsDeltaEvent {
                sequence_number: 0,
                item_id: format!("item-{output_index}"),
                output_index,
                delta: delta.into(),
            },
        )
    }

    type Delta = (u32, Option<String>, Option<String>, Option<String>);

    /// Extract all ToolCallDelta events as (tool_index, id, name, arguments_delta).
    fn tool_call_deltas(evs: &[SamplingEvent]) -> Vec<Delta> {
        evs.iter()
            .filter_map(|e| match e {
                SamplingEvent::ToolCallDelta {
                    tool_index,
                    id,
                    name,
                    arguments_delta,
                    ..
                } => Some((
                    *tool_index,
                    id.clone(),
                    name.clone(),
                    arguments_delta.clone(),
                )),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn streamed_function_call_namespace_survives_storage_and_encoded_replay() {
        let function = serde_json::json!({
            "type": "function_call", "call_id": "call_namespace", "name": "deploy",
            "arguments": "{\"release\":1}", "namespace": "ops"
        });
        let response: rs::Response = serde_json::from_value(serde_json::json!({
            "id": "resp_namespace", "created_at": 0, "model": "gpt-5.6-sol",
            "object": "response", "status": "completed", "output": [function.clone()]
        }))
        .unwrap();
        let mut added = function_call_added_event(0, "call_namespace", "deploy");
        if let rs::ResponseStreamEvent::ResponseOutputItemAdded(event) = &mut added
            && let rs::OutputItem::FunctionCall(call) = &mut event.item
        {
            call.namespace = Some("ops".into());
        }
        let raw = stream::iter(vec![
            Ok(added),
            Ok(function_call_args_delta_event(0, "{\"release\":")),
            Ok(function_call_args_delta_event(0, "1}")),
            Ok(rs::ResponseStreamEvent::ResponseCompleted(
                rs::ResponseCompletedEvent {
                    response,
                    sequence_number: 3,
                },
            )),
        ])
        .boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;
        let response = events
            .iter()
            .find_map(|event| match event {
                SamplingEvent::Completed { response, .. } => Some(response),
                _ => None,
            })
            .expect("stream completed");
        let saved = serde_json::to_vec(&response.items).unwrap();
        let mut resumed: Vec<ConversationItem> = serde_json::from_slice(&saved).unwrap();
        resumed.push(ConversationItem::tool_result("call_namespace", "ok"));
        let request = xai_grok_sampling_types::ConversationRequest::from_items(resumed);
        let encoded: rs::CreateResponse = (&request).into();
        let body = serde_json::to_value(encoded).unwrap();
        let replay = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call")
            .unwrap();
        assert_eq!(replay, &function);
    }

    #[tokio::test]
    async fn function_call_emits_initial_id_name_then_arg_deltas() {
        let events: Vec<Result<rs::ResponseStreamEvent, SamplingError>> = vec![
            Ok(function_call_added_event(0, "call_xyz", "do_thing")),
            Ok(function_call_args_delta_event(0, "{\"x\":")),
            Ok(function_call_args_delta_event(0, "1}")),
            Ok(completed_event()),
        ];
        let raw = stream::iter(events).boxed();
        let evs = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;
        let deltas = tool_call_deltas(&evs);

        let [d0, d1, d2] = deltas.as_slice() else {
            panic!("expected three deltas: {deltas:?}");
        };
        assert_eq!(d0.0, 0);
        assert_eq!(d0.1.as_deref(), Some("call_xyz"));
        assert_eq!(d0.2.as_deref(), Some("do_thing"));
        assert_eq!(d0.3, None);
        assert_eq!(d1.0, 0);
        assert_eq!(d1.1, None);
        assert_eq!(d1.2, None);
        assert_eq!(d1.3.as_deref(), Some("{\"x\":"));
        assert_eq!(d2.3.as_deref(), Some("1}"));
    }

    #[tokio::test]
    async fn function_call_args_delta_without_added_event_is_dropped() {
        // ArgumentsDelta with no preceding OutputItemAdded has no output_index to tool_index mapping, so it is dropped silently
        let events: Vec<Result<rs::ResponseStreamEvent, SamplingError>> = vec![
            Ok(function_call_args_delta_event(7, "{\"oops\":1}")),
            Ok(completed_event()),
        ];
        let raw = stream::iter(events).boxed();
        let evs = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;
        assert_eq!(tool_call_deltas(&evs).len(), 0);
    }

    #[tokio::test]
    async fn multiple_function_calls_get_distinct_tool_indices() {
        let events: Vec<Result<rs::ResponseStreamEvent, SamplingError>> = vec![
            Ok(function_call_added_event(0, "call_a", "tool_a")),
            Ok(function_call_added_event(1, "call_b", "tool_b")),
            Ok(function_call_args_delta_event(0, "a-args")),
            Ok(function_call_args_delta_event(1, "b-args")),
            Ok(completed_event()),
        ];
        let raw = stream::iter(events).boxed();
        let evs = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;
        let deltas = tool_call_deltas(&evs);

        let [d0, d1, d2, d3] = deltas.as_slice() else {
            panic!("expected four deltas: {deltas:?}");
        };
        assert_eq!(d0.0, 0);
        assert_eq!(d0.1.as_deref(), Some("call_a"));
        assert_eq!(d1.0, 1);
        assert_eq!(d1.1.as_deref(), Some("call_b"));
        assert_eq!(d2.0, 0);
        assert_eq!(d2.3.as_deref(), Some("a-args"));
        assert_eq!(d3.0, 1);
        assert_eq!(d3.3.as_deref(), Some("b-args"));
    }

    #[tokio::test]
    async fn doom_loop_collector_signals_land_on_completed_response() {
        use xai_grok_sampling_types::doom_loop::{
            DOOM_LOOP_CHECK_EVENT_TYPE, SAMPLE_CHECK_EVENT_DATA,
        };
        let collector = crate::doom_loop::DoomLoopSignalCollector::default();
        assert!(collector.absorb(DOOM_LOOP_CHECK_EVENT_TYPE, SAMPLE_CHECK_EVENT_DATA));
        let raw = stream::iter(vec![Ok(text_delta_event("hello")), Ok(completed_event())]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            Some(collector),
        ))
        .await;

        match events.last().unwrap() {
            SamplingEvent::Completed { response, .. } => {
                assert_eq!(response.doom_loop_signals.len(), 1);
                let Some(signal) = response.doom_loop_signals.first() else {
                    panic!("expected doom loop signal: {response:?}");
                };
                assert_eq!(signal.raw, "tail_repetition:4@response");
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    /// An armed collector holding a confident signal aborts the attempt with a typed doom-loop failure; all detector labels are emitted first.
    /// After `disarm_abort`, the same stream completes and the signals ride the response.
    #[tokio::test]
    async fn confident_signal_aborts_stream_unless_disarmed() {
        let confident = r#"{"type":"response.doom_loop_check","doom_loop_check":{"triggers":["tail_repetition:8@thinking","exact_repetition:42x3@thinking"]}}"#;

        let collector = crate::doom_loop::DoomLoopSignalCollector::default();
        assert!(collector.absorb("response.doom_loop_check", confident));
        let raw = stream::iter(vec![Ok(text_delta_event("hi")), Ok(completed_event())]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            Some(collector),
        ))
        .await;
        assert!(matches!(
            events.get(events.len().saturating_sub(2)),
            Some(SamplingEvent::DoomLoopSignals { triggers, .. })
                if triggers == &[
                    "tail_repetition:8@thinking".to_string(),
                    "exact_repetition:42x3@thinking".to_string(),
                ]
        ));
        match events.last().unwrap() {
            SamplingEvent::Failed { error, .. } => {
                assert_eq!(
                    error.kind,
                    crate::events::SamplingErrorKind::DoomLoopDetected
                );
                assert!(!error.is_retryable);
                assert_eq!(
                    error.doom_loop_triggers.as_deref(),
                    Some(["tail_repetition:8@thinking".to_string()].as_slice())
                );
            }
            other => panic!("expected Failed(DoomLoopDetected), got {other:?}"),
        }
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, SamplingEvent::Completed { .. }))
        );

        let collector = crate::doom_loop::DoomLoopSignalCollector::default();
        assert!(collector.absorb("response.doom_loop_check", confident));
        collector.disarm_abort();
        let raw = stream::iter(vec![Ok(text_delta_event("hi")), Ok(completed_event())]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            Some(collector),
        ))
        .await;
        match events.last().unwrap() {
            SamplingEvent::Completed { response, .. } => {
                assert_eq!(response.doom_loop_signals.len(), 2);
            }
            other => panic!("expected Completed after disarm, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn doom_loop_signals_empty_without_collector_or_triggers() {
        let raw = stream::iter(vec![Ok(completed_event())]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;
        match events.last().unwrap() {
            SamplingEvent::Completed { response, .. } => {
                assert!(response.doom_loop_signals.is_empty());
            }
            other => panic!("expected Completed, got {other:?}"),
        }

        // A collector that never saw a trigger also leaves the field empty.
        let raw = stream::iter(vec![Ok(completed_event())]).boxed();
        let events = collect(stream_responses(
            raw,
            None,
            rid(),
            Duration::from_secs(60),
            Some(crate::doom_loop::DoomLoopSignalCollector::default()),
        ))
        .await;
        match events.last().unwrap() {
            SamplingEvent::Completed { response, .. } => {
                assert!(response.doom_loop_signals.is_empty());
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    // SDD 101 (apex-ayl.101) T1 — G-series byte pin: the recorded sol-resp
    // response.completed frame (smoke/redteam/fixtures/parity/101/
    // response_completed_frame.json — wire input_tokens=16,589,
    // cached_tokens=0, cache_write_tokens=16,569) must land in the
    // terminal TokenUsage with cache_creation_prompt_tokens = 16,569.
    // Pre-field control: the same frame minus the cache_write_tokens member
    // (captures recorded before the field existed) still parses and maps 0.
    const CACHEWRITE_RECORD_FRAME: &str =
        include_str!("../../../../../smoke/redteam/fixtures/parity/101/response_completed_frame.json");

    #[tokio::test]
    async fn response_completed_cache_write_tokens_lands_in_token_usage() {
        // (1) The recorded frame carries the wire member.
        let event: rs::ResponseStreamEvent =
            serde_json::from_str(CACHEWRITE_RECORD_FRAME).expect("recorded frame parses");
        let raw = stream::iter(vec![Ok(event)]).boxed();
        let events =
            collect(stream_responses(raw, None, rid(), Duration::from_secs(60), None)).await;
        match events.last().expect("terminal event") {
            SamplingEvent::Completed { response, .. } => {
                let usage = response.usage.as_ref().expect("terminal usage present");
                assert_eq!(usage.prompt_tokens, 16_589);
                assert_eq!(usage.cached_prompt_tokens, 0);
                assert_eq!(
                    usage.cache_creation_prompt_tokens, 16_569,
                    "wire cache_write_tokens must land in TokenUsage.cache_creation_prompt_tokens"
                );
            }
            other => panic!("expected Completed, got {other:?}"),
        }

        // (2) Pre-field control: drop the member (old captures omit it).
        let mut frame: serde_json::Value =
            serde_json::from_str(CACHEWRITE_RECORD_FRAME).expect("parse");
        frame["response"]["usage"]["input_tokens_details"]
            .as_object_mut()
            .expect("input_tokens_details is an object")
            .remove("cache_write_tokens");
        let stripped = serde_json::to_string(&frame).expect("re-serialize");
        let event: rs::ResponseStreamEvent =
            serde_json::from_str(&stripped).expect("pre-field frame parses");
        let raw = stream::iter(vec![Ok(event)]).boxed();
        let events =
            collect(stream_responses(raw, None, rid(), Duration::from_secs(60), None)).await;
        match events.last().expect("terminal event") {
            SamplingEvent::Completed { response, .. } => {
                let usage = response.usage.as_ref().expect("terminal usage present");
                assert_eq!(
                    usage.cache_creation_prompt_tokens, 0,
                    "absent member must default to 0 (serde default keeps pre-field captures green)"
                );
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }

    /// W21R1-10: the stop-path predicate must read a discovery pair as completed
    /// provider state, not as a pending client call. Tripping it would report a stop
    /// reason that promises a `function_call_output` the client is never asked for.
    #[test]
    fn response_has_pending_tool_calls_ignores_a_discovery_pair() {
        let discovery = |raw: serde_json::Value| ConversationItem::Discovery {
            item: xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(
                raw,
            )
            .expect("fixture is a tool_search item"),
        };
        let pair = vec![
            discovery(serde_json::json!({
                "type": "tool_search_call",
                "id": "tsc_stream_1",
                "call_id": "call_stream_1",
                "status": "completed",
                "execution": "client",
                "arguments": { "query": "crm" }
            })),
            discovery(serde_json::json!({
                "type": "tool_search_output",
                "id": "tso_stream_1",
                "call_id": "call_stream_1",
                "status": "completed",
                "execution": "client",
                "tools": [{ "type": "function", "name": "crm_fixture_tool_00" }]
            })),
        ];
        assert!(
            !response_has_pending_tool_calls(&pair),
            "a provider-executed search is not a pending client call"
        );

        let mut with_real_call = pair.clone();
        with_real_call.push(ConversationItem::assistant_tool_calls(vec![
            xai_grok_sampling_types::ToolCall {
                namespace: None,
                id: "call_real".into(),
                name: "read_file".to_string(),
                arguments: "{}".into(),
            },
        ]));
        assert!(
            response_has_pending_tool_calls(&with_real_call),
            "the real shape still trips the stop path"
        );
    }

    // ── Discovery-frame ingestion (apex-waj.5) ───────────────────────
    //
    // Each `LIVE_*` constant is copied byte-for-byte from
    // `captures/2026-10-02T210154Z/`. A constant's own doc
    // names the capture line it came from, and names the sub-object of that line when the
    // constant is not a whole `data:` payload.
    // `banked_discovery_frames_are_their_own_pinned_bytes` pins each constant's byte length
    // and sha256:12, so an edit to a banked frame is visible rather than silent.

    /// `probe2-client-full.raw` L5 — `response.output_item.added`.
    const LIVE_CALL_ADDED: &str = r#"{"type":"response.output_item.added","output_index":0,"item":{"id":"tsc_08f7abc693f02e74016ac02242e2fc8190b1842f1acf6b72fc","type":"tool_search_call","status":"in_progress","arguments":{},"call_id":"call_KGrhHQ8F7MeagVDbKnGlq6vv","execution":"client"},"sequence_number":2,"model":"gpt-5.6-sol"}"#;

    /// `probe2-client-full.raw` L7 — `response.output_item.done`.
    const LIVE_CALL_DONE: &str = r#"{"type":"response.output_item.done","output_index":0,"sequence_number":3,"item":{"id":"tsc_08f7abc693f02e74016ac02242e2fc8190b1842f1acf6b72fc","type":"tool_search_call","status":"completed","arguments":{"query":"shipping ETA lookup by order ID","limit":5},"call_id":"call_KGrhHQ8F7MeagVDbKnGlq6vv","execution":"client"},"model":"gpt-5.6-sol"}"#;

    /// `resp-006.raw` L11 — `response.output_item.done`, server-executed.
    const LIVE_SERVER_CALL_DONE: &str = r#"{"type":"response.output_item.done","output_index":1,"sequence_number":5,"item":{"id":"tsc_0c1a30c585eeaaf9016ac01db8650081949aff9bff5698a20a","type":"tool_search_call","status":"completed","arguments":{"paths":["lookup_shipping_eta"]},"execution":"server"},"model":"gpt-5.6-sol"}"#;

    /// `resp-006.raw` L15 — `response.output_item.done`, server-executed answer.
    const LIVE_SERVER_OUTPUT_DONE: &str = r#"{"type":"response.output_item.done","output_index":2,"sequence_number":7,"item":{"id":"tso_0c1a30c585eeaaf9016ac01db86afc8194af526e214666b827","type":"tool_search_output","status":"completed","execution":"server","tools":[{"type":"function","defer_loading":true,"description":"Look up the shipping ETA for an order ID by order ID.","name":"lookup_shipping_eta","output_schema":null,"parameters":{"type":"object","properties":{"order_id":{"type":"string"}},"required":["order_id"],"additionalProperties":false},"strict":true}]},"model":"gpt-5.6-sol"}"#;

    /// `probe2-client-full.raw` L9 — `response.output[0]` of the terminal frame.
    const LIVE_TERMINAL_CALL_ITEM: &str = r#"{"id":"tsc_08f7abc693f02e74016ac02242e2fc8190b1842f1acf6b72fc","arguments":{"query":"shipping ETA lookup by order ID","limit":5},"call_id":"call_KGrhHQ8F7MeagVDbKnGlq6vv","execution":"client","status":"completed","type":"tool_search_call"}"#;

    /// `resp-006.raw` L15 — the `item.tools` array of the answer item.
    const LIVE_OUTPUT_TOOLS: &str = r#"[{"type":"function","defer_loading":true,"description":"Look up the shipping ETA for an order ID by order ID.","name":"lookup_shipping_eta","output_schema":null,"parameters":{"type":"object","properties":{"order_id":{"type":"string"}},"required":["order_id"],"additionalProperties":false},"strict":true}]"#;

    fn live_frame(raw: &str) -> rs::ResponseStreamEvent {
        serde_json::from_str(raw).expect("banked frame decodes as a ResponseStreamEvent")
    }

    fn sha12(text: &str) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(text.as_bytes());
        hasher
            .finalize()
            .iter()
            .take(6)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The banked `tools` entry, written twice.
    fn duplicated_banked_tool_definitions() -> String {
        let one = &LIVE_OUTPUT_TOOLS[1..LIVE_OUTPUT_TOOLS.len() - 1];
        format!("[{one},{one}]")
    }

    /// A `tool_search_output` in the client-executed shape, carrying `tools_json`.
    fn client_search_output_frame(status: &str, tools_json: &str) -> rs::ResponseStreamEvent {
        live_frame(&format!(
            r#"{{"type":"response.output_item.done","output_index":1,"sequence_number":4,"item":{{"id":"tso_client_1","type":"tool_search_output","status":"{status}","execution":"client","call_id":"call_KGrhHQ8F7MeagVDbKnGlq6vv","tools":{tools_json}}},"model":"gpt-5.6-sol"}}"#
        ))
    }

    /// A client-executed `tool_search_call` done-copy with the given `arguments` object.
    fn client_search_call_frame(arguments_json: &str) -> rs::ResponseStreamEvent {
        live_frame(&format!(
            r#"{{"type":"response.output_item.done","output_index":0,"sequence_number":3,"item":{{"id":"tsc_client_1","type":"tool_search_call","status":"completed","arguments":{arguments_json},"call_id":"call_client_1","execution":"client"}},"model":"gpt-5.6-sol"}}"#
        ))
    }

    async fn stream_frames(frames: Vec<rs::ResponseStreamEvent>) -> Vec<SamplingEvent> {
        let items: Vec<Result<rs::ResponseStreamEvent, SamplingError>> = frames
            .into_iter()
            .map(Ok)
            .chain([Ok(completed_event())])
            .collect();
        collect(stream_responses(
            stream::iter(items).boxed(),
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await
    }

    fn discovery_events(events: &[SamplingEvent]) -> Vec<&SamplingEvent> {
        events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    SamplingEvent::ToolSearchCallReceived { .. }
                        | SamplingEvent::ToolSearchCompleted { .. }
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn late_refusal_discards_client_discovery_updates() {
        let events = stream_frames(vec![
            live_frame(LIVE_CALL_DONE),
            live_frame(r#"{"type":"response.refusal.delta","item_id":"m","output_index":1,"content_index":0,"sequence_number":4,"delta":"declined"}"#),
        ]).await;
        assert!(discovery_events(&events).is_empty());
        assert!(matches!(
            events.last(), Some(SamplingEvent::Completed { response, .. })
                if response.stop_reason == Some(StopReason::ContentFilter)
        ));
    }

    /// A frame bank is only evidence while it is still the banked bytes.
    #[test]
    fn banked_discovery_frames_are_their_own_pinned_bytes() {
        for (name, text, len, digest) in [
            ("LIVE_CALL_ADDED", LIVE_CALL_ADDED, 294, "fed37a4da85a"),
            ("LIVE_CALL_DONE", LIVE_CALL_DONE, 342, "304bcd0db3e9"),
            (
                "LIVE_SERVER_CALL_DONE",
                LIVE_SERVER_CALL_DONE,
                280,
                "256f7c86d462",
            ),
            (
                "LIVE_SERVER_OUTPUT_DONE",
                LIVE_SERVER_OUTPUT_DONE,
                549,
                "11bcfbae8ed7",
            ),
            (
                "LIVE_TERMINAL_CALL_ITEM",
                LIVE_TERMINAL_CALL_ITEM,
                239,
                "de23aa86fed8",
            ),
            ("LIVE_OUTPUT_TOOLS", LIVE_OUTPUT_TOOLS, 304, "ac3b803d358f"),
        ] {
            assert_eq!(text.len(), len, "{name} byte length moved");
            assert_eq!(sha12(text), digest, "{name} is no longer the banked frame");
        }
    }

    /// The `added` skeleton carries `arguments: {}`; the `done` copy carries the real
    /// arguments. Exactly one event derives from the pair, and it is the completed one.
    #[tokio::test]
    async fn the_completed_copy_of_a_client_search_call_emits_one_call_received() {
        let events = stream_frames(vec![
            live_frame(LIVE_CALL_ADDED),
            live_frame(LIVE_CALL_DONE),
        ])
        .await;
        let derived = discovery_events(&events);
        let [event] = derived.as_slice() else {
            panic!("expected exactly one discovery event, got {derived:?}");
        };
        match event {
            SamplingEvent::ToolSearchCallReceived {
                request_id,
                call_id,
                query,
                limit,
            } => assert_eq!(
                (request_id, call_id.as_str(), query.as_str(), *limit),
                (
                    &rid(),
                    "call_KGrhHQ8F7MeagVDbKnGlq6vv",
                    "shipping ETA lookup by order ID",
                    5
                ),
                "the whole emitted call event"
            ),
            other => panic!("expected ToolSearchCallReceived, got {other:?}"),
        }
    }

    /// The pairing key is the wire's `call_id` read off a CLIENT-executed item, so a
    /// server-executed item keys to `None` and stays event-silent whatever it carries. Both
    /// frames here are the banked bytes:
    /// `captures/2026-10-02T210154Z/resp-006.raw` L11 and L15.
    #[tokio::test]
    async fn server_executed_discovery_frames_emit_no_discovery_event() {
        let events = stream_frames(vec![
            live_frame(LIVE_SERVER_CALL_DONE),
            live_frame(LIVE_SERVER_OUTPUT_DONE),
        ])
        .await;
        assert!(
            discovery_events(&events).is_empty(),
            "a server-executed discovery item emitted: {:?}",
            discovery_events(&events)
        );
    }

    /// The rule is execution-first, not key-first: the same two banked frames with a
    /// `call_id` inserted stay just as silent, so no server-executed item can open a card
    /// the client is not asked to answer.
    #[tokio::test]
    async fn a_server_executed_item_with_a_call_id_still_emits_no_discovery_event() {
        let keyed = LIVE_SERVER_CALL_DONE.replace(
            r#""execution":"server""#,
            r#""call_id":"call_KGrhHQ8F7MeagVDbKnGlq6vv","execution":"server""#,
        );
        let keyed_output = LIVE_SERVER_OUTPUT_DONE.replace(
            r#""execution":"server""#,
            r#""call_id":"call_KGrhHQ8F7MeagVDbKnGlq6vv","execution":"server""#,
        );
        assert_ne!(keyed, LIVE_SERVER_CALL_DONE, "the call_id was not inserted");
        assert_ne!(
            keyed_output, LIVE_SERVER_OUTPUT_DONE,
            "the call_id was not inserted"
        );
        let events = stream_frames(vec![live_frame(&keyed), live_frame(&keyed_output)]).await;
        assert!(
            discovery_events(&events).is_empty(),
            "a server-executed item carrying a call_id emitted: {:?}",
            discovery_events(&events)
        );
    }

    /// The answer item's decoded `tools` set the reported count, its `call_id` keys the
    /// event, and its wire status is the event's status. Only the COUNT leaves the arm — the
    /// T13 payload has no field for the definitions themselves, and
    /// `response_to_conversation_items` maps this item onto its own `Discovery` carrier
    /// (`xai-grok-sampling-types/src/conversation/responses.rs:141-164`).
    #[tokio::test]
    async fn a_client_search_output_frame_emits_completed_with_its_decoded_tool_count() {
        let frame = client_search_output_frame("completed", &duplicated_banked_tool_definitions());
        let events = stream_frames(vec![frame]).await;
        let derived = discovery_events(&events);
        let [event] = derived.as_slice() else {
            panic!("expected exactly one discovery event, got {derived:?}");
        };
        match event {
            SamplingEvent::ToolSearchCompleted {
                request_id,
                call_id,
                result_count,
                status,
            } => assert_eq!(
                (request_id, call_id.as_str(), *result_count, *status),
                (
                    &rid(),
                    "call_KGrhHQ8F7MeagVDbKnGlq6vv",
                    2,
                    ToolSearchStatus::Completed
                ),
                "the whole emitted completed event"
            ),
            other => panic!("expected ToolSearchCompleted, got {other:?}"),
        }
    }

    /// A status the IR view cannot name is reported as such, never as `Completed`.
    #[tokio::test]
    async fn an_unmodelled_search_output_status_is_not_reported_as_completed() {
        let frame = client_search_output_frame("incomplete", &duplicated_banked_tool_definitions());
        let events = stream_frames(vec![frame]).await;
        let derived = discovery_events(&events);
        let [event] = derived.as_slice() else {
            panic!("expected exactly one discovery event, got {derived:?}");
        };
        match event {
            SamplingEvent::ToolSearchCompleted { status, .. } => {
                assert_eq!(*status, ToolSearchStatus::Unknown);
            }
            other => panic!("expected ToolSearchCompleted, got {other:?}"),
        }
    }

    /// `arguments.limit` is not in the declaration's `required` list; the event carries
    /// the default the declaration's own `parameters.limit` description states.
    #[tokio::test]
    async fn a_search_call_without_a_limit_carries_the_declaration_default() {
        let frame = client_search_call_frame(r#"{"query":"shipping ETA tool order_id"}"#);
        let events = stream_frames(vec![frame]).await;
        let derived = discovery_events(&events);
        let [event] = derived.as_slice() else {
            panic!("expected exactly one discovery event, got {derived:?}");
        };
        match event {
            SamplingEvent::ToolSearchCallReceived { call_id, limit, .. } => {
                assert_eq!(call_id, "call_client_1");
                assert_eq!(*limit, TOOL_SEARCH_DEFAULT_LIMIT);
            }
            other => panic!("expected ToolSearchCallReceived, got {other:?}"),
        }
    }

    /// The declaration an admitted route emits documents this exact number, so the limit the
    /// event falls back to cannot desync from the limit the model was told about. The IR's own
    /// `TOOL_SEARCH_DEFAULT_LIMIT` is `pub(super)`
    /// (`xai-grok-sampling-types/src/conversation/responses.rs:960`), so the binding runs
    /// through the declaration text that file interpolates at its :1038-1039.
    #[test]
    fn the_declaration_documents_the_sampler_default_limit() {
        let entries = xai_grok_sampling_types::extra_tool_entries_for_route(
            &[],
            Some(xai_grok_sampling_types::SearchAdmission {
                supports_search_tool: true,
                has_searchable_tools: true,
            }),
            xai_grok_sampling_types::ToolSearchMode::Off,
            &[],
        );
        let declaration = entries
            .iter()
            .find(|entry| entry["type"] == xai_grok_sampling_types::TOOL_SEARCH_DECLARATION_TYPE)
            .expect("an admitted route declares `tool_search`");
        assert_eq!(
            declaration["parameters"]["properties"]["limit"]["description"].as_str(),
            Some(
                format!(
                    "Maximum number of tools to return. Defaults to {TOOL_SEARCH_DEFAULT_LIMIT}."
                )
                .as_str()
            ),
            "the event's fallback limit is no longer the limit the declaration documents"
        );
    }

    /// The arm answers a `status: "completed"` done copy; a done copy that never reached
    /// `completed` emits nothing. The frame is the live completed copy with its status
    /// rewound, so it still carries the full `arguments` object.
    #[tokio::test]
    async fn a_search_call_done_copy_that_never_completed_emits_nothing() {
        let raw = LIVE_CALL_DONE.replace("\"status\":\"completed\"", "\"status\":\"in_progress\"");
        let frame = live_frame(&raw);
        let events = stream_frames(vec![frame]).await;
        assert!(
            discovery_events(&events).is_empty(),
            "a non-completed call copy emitted: {:?}",
            discovery_events(&events)
        );
    }

    /// A completed copy whose `arguments` is the `added` skeleton's empty object still emits:
    /// the event's `query` is the empty string and its `limit` is the declaration's default.
    /// The empty query is the deliberate degraded shape — the shell renders it as
    /// `Tool search: ""` (`xai-grok-shell/src/session/acp_session_impl/tool_dispatch.rs:145`).
    #[tokio::test]
    async fn a_completed_call_copy_with_empty_arguments_emits_empty_query_and_default_limit() {
        let events = stream_frames(vec![client_search_call_frame("{}")]).await;
        let derived = discovery_events(&events);
        let [event] = derived.as_slice() else {
            panic!("expected exactly one discovery event, got {derived:?}");
        };
        match event {
            SamplingEvent::ToolSearchCallReceived {
                request_id,
                call_id,
                query,
                limit,
            } => assert_eq!(
                (request_id, call_id.as_str(), query.as_str(), *limit),
                (&rid(), "call_client_1", "", TOOL_SEARCH_DEFAULT_LIMIT),
                "the whole emitted call event"
            ),
            other => panic!("expected ToolSearchCallReceived, got {other:?}"),
        }
    }

    /// The live turn, end to end, flipped in place by the D19 R1 carve-out
    /// (ruling D19 — "the decode seam's client carve-out is IN SCOPE on
    /// apex-waj.57" — and D20 — "the live client search stream test flips in
    /// place with the D19 R1 carve-out"): the call event still comes from the
    /// provider's frames, and the turn no longer ends at `Failed`. A lone
    /// `execution: "client"` call is IN-FLIGHT, not a half — its answer is the
    /// harness's to author (the turn-loop answer arm) — so the seam maps it
    /// onto a `Discovery` call carrier and the stream completes with that
    /// carrier riding the response items. The refusal shapes still end at
    /// `Failed`: the fail-closed arm stays pinned at its own level by
    /// `a_lone_server_executed_call_still_ends_the_live_turn_at_failed`.
    #[tokio::test]
    async fn the_live_client_search_turn_completes_with_the_call_in_flight() {
        let mut response = empty_completed_response();
        response.output = vec![
            serde_json::from_str::<rs::OutputItem>(LIVE_TERMINAL_CALL_ITEM)
                .expect("banked terminal item decodes"),
        ];
        let items: Vec<Result<rs::ResponseStreamEvent, SamplingError>> = vec![
            Ok(live_frame(LIVE_CALL_ADDED)),
            Ok(live_frame(LIVE_CALL_DONE)),
            Ok(rs::ResponseStreamEvent::ResponseCompleted(
                rs_types::ResponseCompletedEvent {
                    response,
                    sequence_number: 4,
                },
            )),
        ];
        let events = collect(stream_responses(
            stream::iter(items).boxed(),
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;
        assert_eq!(
            discovery_events(&events).len(),
            1,
            "the call event was not emitted: {events:?}"
        );
        match events.last() {
            Some(SamplingEvent::Completed { response, .. }) => {
                let in_flight = response
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        ConversationItem::Discovery { item } => Some(item),
                        _ => None,
                    })
                    .find(|item| {
                        item.kind()
                            == xai_grok_sampling_types::conversation::tool_search::ToolSearchKind::Call
                            && item.is_client_executed()
                            && item.call_id() == Some("call_KGrhHQ8F7MeagVDbKnGlq6vv")
                    });
                assert!(
                    in_flight.is_some(),
                    "the in-flight client call must ride the completed response's items: {response:?}"
                );
            }
            other => panic!(
                "the D19 R1 carve-out completes the turn; it must not end at Failed: {other:?}"
            ),
        }
    }

    /// D20 R3 — the fail-closed arm stays pinned at its own level: a lone
    /// SERVER-executed call through the same production decoder still ends at
    /// `SamplingEvent::Failed`. The frames are the banked client turn with a
    /// minimal `execution` client→server byte flip (the constants stay the
    /// banked bytes — `banked_discovery_frames_are_their_own_pinned_bytes`
    /// pins them): the server flow is a provider-minted pair, and a lone
    /// server call is the strict-backend-400 shape the pair law exists to
    /// prevent (D19 R1). The call-event arm never sees a server-executed
    /// call, so the whole stream is `StreamStarted, Failed` — and the refusal
    /// names the missing half.
    #[tokio::test]
    async fn a_lone_server_executed_call_still_ends_the_live_turn_at_failed() {
        let flip =
            |frame: &str| frame.replace("\"execution\":\"client\"", "\"execution\":\"server\"");
        let mut response = empty_completed_response();
        response.output = vec![
            serde_json::from_str::<rs::OutputItem>(&flip(LIVE_TERMINAL_CALL_ITEM))
                .expect("the flipped terminal item decodes"),
        ];
        let items: Vec<Result<rs::ResponseStreamEvent, SamplingError>> = vec![
            Ok(live_frame(&flip(LIVE_CALL_ADDED))),
            Ok(live_frame(&flip(LIVE_CALL_DONE))),
            Ok(rs::ResponseStreamEvent::ResponseCompleted(
                rs_types::ResponseCompletedEvent {
                    response,
                    sequence_number: 4,
                },
            )),
        ];
        let events = collect(stream_responses(
            stream::iter(items).boxed(),
            None,
            rid(),
            Duration::from_secs(60),
            None,
        ))
        .await;
        assert!(
            discovery_events(&events).is_empty(),
            "a server-executed call emits no discovery event: {events:?}"
        );
        match events.last() {
            Some(SamplingEvent::Failed { error, .. }) => assert!(
                error.message.contains("tool_search_output"),
                "the refusal must name the missing half — the pair law is what ends \
                 the turn, not the event arm: {error:?}"
            ),
            other => {
                panic!("the fail-closed seam must end the server-lone turn at Failed: {other:?}")
            }
        }
    }
}
