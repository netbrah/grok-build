//! Layer-2 stream transform for the Anthropic Messages API.
//!
//! Consumes a raw `MessageStreamEvent` stream and produces [`SamplingEvent`]s.
//! Pure: no I/O, no shell coupling.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::stream::{BoxStream, Stream};

use xai_grok_sampling_types::messages::{self, MessageStreamEvent, StopDetails};
use xai_grok_sampling_types::presence::WirePresence;
use xai_grok_sampling_types::tool_search::ToolSearchItem;
use xai_grok_sampling_types::{
    AssistantItem, ConversationItem, ConversationResponse, ResponseModelMetadata, SamplingError,
    StopReason, TokenUsage, ToolCall, rs,
};

use crate::events::{SamplingChannel, SamplingErrorInfo, SamplingEvent};
use crate::messages_continuation::{AttemptCapture, CompletedAttempt, MessagesStreamFrame};
use crate::metrics::InferenceLatencyStats;
use crate::types::RequestId;

/// The wire `type` string of a delta (input to the R2 unopened-index guard).
fn stream_delta_type(delta: &messages::StreamDelta) -> &'static str {
    match delta {
        messages::StreamDelta::TextDelta { .. } => "text_delta",
        messages::StreamDelta::InputJsonDelta { .. } => "input_json_delta",
        messages::StreamDelta::ThinkingDelta { .. } => "thinking_delta",
        messages::StreamDelta::SignatureDelta { .. } => "signature_delta",
        messages::StreamDelta::CitationsDelta { .. } => "citations_delta",
    }
}

/// Returns whether a Messages API event reflects real model progress rather than a liveness-only heartbeat (Ping).
pub(crate) fn messages_event_has_meaningful_content(event: &MessageStreamEvent) -> bool {
    match event {
        MessageStreamEvent::Ping => false,
        MessageStreamEvent::MessageStart { .. }
        | MessageStreamEvent::MessageDelta { .. }
        | MessageStreamEvent::MessageStop
        | MessageStreamEvent::ContentBlockStart { .. }
        | MessageStreamEvent::ContentBlockDelta { .. }
        | MessageStreamEvent::ContentBlockStop { .. }
        | MessageStreamEvent::Error { .. } => true,
    }
}

/// The Anthropic Messages API reports content as a sequence of indexed blocks (text / thinking / tool_use), each with start / delta / stop events.
/// We accumulate per-index and finalize each block on `ContentBlockStop`.
struct BlockState {
    block_type: BlockType,
    text_acc: String,
    tool_name: String,
    tool_id: String,
    args_acc: String,
    /// R7 (row 17): the block's own non-empty `input` object, compact
    /// serialized — the wire's authoritative tool-call payload. Wins over
    /// `args_acc` at the block's stop; `None` for the normal wire shape
    /// (`input: {}` at start, arguments via `input_json_delta`).
    authoritative_args: Option<String>,
    thinking_acc: String,
    signature: String,
    /// A `signature_delta` already arrived for this block (R2
    /// `DuplicateSignatureDelta` guard input; xli `signature_seen`).
    signature_seen: bool,
    /// Opaque Anthropic `redacted_thinking` payload captured at `content_block_start`.
    redacted_data: String,
    /// apex-xk51 (R1): the discovery block's start-frame fields, kept so
    /// `ContentBlockStop` can reconstruct the EXACT provider block (with the
    /// accumulated `input` for `server_tool_use`) and hand it to
    /// `ToolSearchItem::from_wire`. `None` for every non-discovery block.
    discovery_raw: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockType {
    Text,
    ToolUse,
    Thinking,
    /// Opaque Anthropic `redacted_thinking` block: `data` is complete at
    /// `content_block_start`; pushed as a `ConversationItem::Reasoning` carrier
    /// at `content_block_stop` when non-empty.
    RedactedThinking,
    /// D3 phantom (spec G3 ruling): an unknown wire `type` opened a block the
    /// transform does not model — index recorded, deltas swallowed, stop
    /// no-op. A forward-compat stream never hits the fatal unopened-index
    /// classes because of this.
    Unknown,
    /// A KNOWN wire kind this transform does not model (image / tool_result /
    /// tool_reference in an assistant stream): recorded so its stop is not
    /// misclassified as the fatal never-started-index class, but inert
    /// otherwise (deltas swallowed, stop no-op — pre-MW-3 observable behavior).
    Inert,
    /// apex-xk51 (R1): a provider-minted hosted-tool-search block —
    /// `server_tool_use` (the CALL) or `tool_search_tool_result` (the
    /// ANSWER). The start registers the index (R2: its later
    /// `input_json_delta` / `content_block_stop` must not trip the fatal
    /// unopened-index class); the deltas accumulate the `input`; the stop
    /// decodes the reconstructed block onto the Discovery carrier.
    Discovery,
}

/// Transform a raw Anthropic Messages API stream into a stream of [`SamplingEvent`]s.
/// Yields exactly one terminal event ([`SamplingEvent::Completed`] or [`SamplingEvent::Failed`]) per request.
/// The actor's retry loop treats them as retryable transport-level errors.
pub fn stream_messages<'a>(
    raw_stream: BoxStream<'a, Result<MessageStreamEvent, SamplingError>>,
    model_metadata: Option<ResponseModelMetadata>,
    request_id: RequestId,
    idle_timeout: Duration,
) -> impl Stream<Item = SamplingEvent> + Send + 'a {
    stream_messages_tracked(
        raw_stream
            .map(|event| event.map(MessagesStreamFrame::from))
            .boxed(),
        model_metadata,
        request_id,
        idle_timeout,
        None,
    )
}

/// Whether a thinking block's signature marks it as narration, a progress update for the user.
///
/// Models that write progress updates over the Anthropic Messages API send those mid-turn notes as thinking blocks.
/// Under `display: "summarized"` the API gives no documented way to tell them from reasoning.
/// The signature, however, begins with a readable header naming the block kind, `"thinking"` or `"narration"`, ahead of the opaque payload; this checks the decoded prefix for that word.
/// If the header layout ever changes, the block falls back to plain reasoning display.
fn signature_marks_narration(signature: &str) -> bool {
    use base64::Engine as _;
    // The kind string sits about 15 bytes into the decoded header
    // 48 base64 chars decode to 36 bytes, enough to cover the header's variable-width length varints
    let prefix_len = signature.len().min(48);
    let Some(prefix) = signature.get(..prefix_len) else {
        return false;
    };
    let aligned_len = prefix.len() - prefix.len() % 4;
    let Some(aligned) = prefix.get(..aligned_len) else {
        return false;
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(aligned) else {
        return false;
    };
    bytes.windows(b"narration".len()).any(|w| w == b"narration")
}

pub(crate) fn stream_messages_tracked<'a>(
    raw_stream: BoxStream<'a, Result<MessagesStreamFrame, SamplingError>>,
    model_metadata: Option<ResponseModelMetadata>,
    request_id: RequestId,
    idle_timeout: Duration,
    mut capture: Option<&'a mut AttemptCapture>,
) -> impl Stream<Item = SamplingEvent> + Send + 'a {
    async_stream::stream! {
        use messages::{ContentBlock, StreamDelta};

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

        // Per-block accumulators keyed by content block index.
        let mut blocks: BTreeMap<u32, BlockState> = BTreeMap::new();

        // Final-message-level accumulators
        let mut final_model: Option<String> = None;
        // Anthropic Messages API `input_tokens` is the uncached portion
        // Cache hits and writes are reported in separate buckets and must be summed for the true total prompt size
        let mut final_input_tokens: u32 = 0;
        let mut final_cache_read_input_tokens: u32 = 0;
        let mut final_cache_creation_input_tokens: u32 = 0;
        // F12 (apex-ayl.116): the TTL split off the message_start wire
        // `usage.cache_creation` (start-only — `MessageDeltaUsage` has no split field).
        let mut final_cache_creation_5m_input_tokens: u32 = 0;
        let mut final_cache_creation_1h_input_tokens: u32 = 0;
        let mut final_output_tokens: u32 = 0;
        // R4: the messages route's thinking decomposition (thinking_tokens).
        // Mapped into TokenUsage.reasoning_tokens so the messages wire displays
        // real reasoning tokens like the responses wire (stream/responses.rs:635).
        let mut final_reasoning_tokens: u32 = 0;
        let mut final_stop_reason: Option<StopReason> = None;
        let mut final_stop_details: WirePresence<StopDetails> = WirePresence::missing();
        let mut final_container: WirePresence<serde_json::Value> = WirePresence::missing();
        let mut final_message_id: Option<String> = None;
        let mut final_raw_stop_reason: Option<String> = None;
        // The provider sends the matched stop sequence in `message_delta.stop_sequence` on a `stop_sequence`-terminated turn
        // It is carried through so the headless `streaming-messages-json` consumer can echo it
        let mut final_stop_sequence: Option<String> = None;
        // L4282 (46b R3): the raw WIRE value of the terminal stop. Drives the
        // post-loop unknown-value check — the projection is lossy
        // (an unrecognized value projects to Stop), so the wire value, not the
        // projection, names the unrecognized string
        let mut final_wire_stop_reason: Option<messages::StopReason> = None;

        let mut assistant_text = String::new();
        let mut assistant_tool_calls: Vec<ToolCall> = Vec::new();
        // Signed thinking must keep its position relative to server search blocks.
        let mut items: Vec<ConversationItem> = Vec::new();

        // Index counters
        let mut chunk_index: u64 = 0;
        let mut message_chunk_count: u64 = 0;
        let mut first_token_emitted = false;
        let mut last_content_chunk_at = Instant::now();

        // Tool-call index counter for per-tool deltas (separate from the block index, which can be interleaved with text/thinking blocks)
        let mut next_tool_index: u32 = 0;
        let mut block_to_tool_index: BTreeMap<u32, u32> = BTreeMap::new();

        // R2 usage-monotonicity guard state (xli `UsageSnapshot` subset:
        // input + output wire fields; zero/absent incoming skips the check).
        let mut prev_input_tokens: u32 = 0;
        let mut prev_output_tokens: u32 = 0;
        // R3: `message_stop` observed — the stream is only complete with it.
        let mut message_stop_seen = false;
        // R2 (46c N-4): `message_start` observed — a second start is a terminal
        // grammar error (spec L1980-1981); the guard also closes the
        // start-after-delta overwrite class (a late start clobbering the
        // already-observed terminal state)
        let mut message_start_seen = false;
        // L1976-1978 carve-out support (m-3): whether the terminal delta was
        // seen, and whether any block event arrived AFTER it — a block event
        // after the terminal is a spec-forbidden ordering the carve-out must
        // not complete
        let mut terminal_delta_seen = false;
        let mut block_event_after_terminal = false;

        let mut stream = raw_stream;
        loop {
            let event_result = match tokio::time::timeout(idle_timeout, stream.next()).await {
                Ok(Some(event_result)) => event_result,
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

            let event = match event_result {
                Ok(event) => event,
                Err(err) => {
                    yield SamplingEvent::Failed {
                        request_id: request_id.clone(),
                        error: SamplingErrorInfo::from(&err),
                    };
                    return;
                }
            };

            if let Some(capture) = capture.as_deref_mut()
                && let Err(error) = capture.observe(&event)
            {
                capture.failure = Some(error);
                if !capture.is_passive() {
                    yield SamplingEvent::Failed {
                        request_id: request_id.clone(),
                        error: SamplingErrorInfo::from(&SamplingError::StreamError {
                            error_type: "unfaithful_messages_capture".to_owned(),
                            message: error.message().to_owned(),
                            code: None,
                        }),
                    };
                    return;
                }
            }
            let event = event.event;
            let event_has_content = messages_event_has_meaningful_content(&event);

            match event {
                MessageStreamEvent::MessageStart { message } => {
                    // R2 (46c N-4) + spec L1980-1981: a duplicate `message_start` is a
                    // terminal grammar error — it overwrites the prior terminal state
                    // (the start-after-delta overwrite class). Provenance:
                    // frozen-spec@2cbc222c L1980-1981 (+ 46c N-4).
                    if message_start_seen {
                        let err = SamplingError::StreamError {
                            error_type: "duplicate_message_start".to_owned(),
                            message: "second message_start in the stream (duplicate starts are \
                                     a terminal grammar error)"
                                .to_owned(),
                            code: None,
                        };
                        yield SamplingEvent::Failed {
                            request_id: request_id.clone(),
                            error: SamplingErrorInfo::from(&err),
                        };
                        return;
                    }
                    message_start_seen = true;
                    final_message_id = Some(message.id.clone());
                    final_model = Some(message.model.clone());
                    final_input_tokens = message.usage.input_tokens;
                    prev_input_tokens = message.usage.input_tokens;
                    prev_output_tokens = message.usage.output_tokens;
                    final_cache_read_input_tokens =
                        message.usage.cache_read_input_tokens.as_ref().copied().unwrap_or(0);
                    final_cache_creation_input_tokens =
                        message.usage.cache_creation_input_tokens
                            .as_ref()
                            .copied()
                            .unwrap_or(0);
                    if let Some(cc) = message.usage.cache_creation.as_ref() {
                        final_cache_creation_5m_input_tokens = cc.ephemeral_5m_input_tokens.as_ref().copied().unwrap_or(0);
                        final_cache_creation_1h_input_tokens = cc.ephemeral_1h_input_tokens.as_ref().copied().unwrap_or(0);
                    }
                    final_reasoning_tokens = message
                        .usage
                        .output_tokens_details
                        .as_ref()
                        .and_then(|details| details.thinking_tokens.as_ref()).copied()
                        .unwrap_or(0);
                    // L107/L108 (Q6/Q7): preserve the exact start state; the
                    // terminal delta REPLACES both (container = non-null replace,
                    // stop_details = whole-state terminal replace — §4.3).
                    final_container = message.container.clone();
                    final_stop_details = message.stop_details.clone();
                    // Yield the real id, model, and input usage before any content
                    // Partial-mode framing then emits them on the real `message_start` instead of a synthesized placeholder
                    yield SamplingEvent::ResponseStarted {
                        request_id: request_id.clone(),
                        message_id: message.id,
                        model: message.model,
                        input_tokens: u64::from(message.usage.input_tokens),
                        cache_read_input_tokens: u64::from(
                            message
                                .usage
                                .cache_read_input_tokens
                                .as_ref()
                                .copied()
                                .unwrap_or(0),
                        ),
                        cache_creation_input_tokens: u64::from(
                            message
                                .usage
                                .cache_creation_input_tokens
                                .as_ref()
                                .copied()
                                .unwrap_or(0),
                        ),
                    };
                }

                MessageStreamEvent::ContentBlockStart {
                    index,
                    content_block,
                } => {
                    if terminal_delta_seen {
                        block_event_after_terminal = true;
                    }
                    if blocks.contains_key(&index) {
                        // R7 row 18: duplicate open index — recoverable
                        // (xli overwrites silently; grok warns and keeps the
                        // first block, so its deltas/stop stay coherent).
                        let v = super::messages_invariants::StreamInvariantViolation::DuplicateToolCallIndex {
                            block_index: index,
                        };
                        tracing::warn!(violation = ?v, "messages-stream:invariant");
                    } else {
                        match content_block {
                    ContentBlock::Thinking {
                        thinking,
                        signature,
                    } => {
                        blocks.insert(
                            index,
                            BlockState {
                                block_type: BlockType::Thinking,
                                text_acc: String::new(),
                                tool_name: String::new(),
                                tool_id: String::new(),
                                args_acc: String::new(),
                                authoritative_args: None,
                                thinking_acc: thinking.clone(),
                                signature: signature.clone(),
                                signature_seen: !signature.is_empty(),
                                redacted_data: String::new(),
                                discovery_raw: None,
                            },
                        );
                        if !first_token_emitted {
                            first_token_emitted = true;
                            yield SamplingEvent::FirstToken {
                                request_id: request_id.clone(),
                            };
                        }
                    }
                    ContentBlock::Text { text, .. } => {
                        blocks.insert(
                            index,
                            BlockState {
                                block_type: BlockType::Text,
                                text_acc: text.clone(),
                                tool_name: String::new(),
                                tool_id: String::new(),
                                args_acc: String::new(),
                                authoritative_args: None,
                                thinking_acc: String::new(),
                                signature: String::new(),
                                signature_seen: false,
                                redacted_data: String::new(),
                                discovery_raw: None,
                            },
                        );
                        if !first_token_emitted {
                            first_token_emitted = true;
                            yield SamplingEvent::FirstToken {
                                request_id: request_id.clone(),
                            };
                        }
                    }
                    ContentBlock::ToolUse { id, name, input, .. } => {
                        let tool_index = next_tool_index;
                        next_tool_index += 1;
                        block_to_tool_index.insert(index, tool_index);

                        blocks.insert(
                            index,
                            BlockState {
                                block_type: BlockType::ToolUse,
                                text_acc: String::new(),
                                tool_name: name.clone(),
                                tool_id: id.clone(),
                                // Anthropic Messages API streams arguments via InputJsonDelta events
                                // Starting from "{}" then appending fragments would produce invalid JSON
                                args_acc: String::new(),
                                // R7 (row 17): a NON-EMPTY start `input` object
                                // is the wire's authoritative tool-call payload
                                // and wins over the streamed deltas at stop.
                                // The normal shape is `{}` (no authority).
                                authoritative_args: if input.is_object()
                                    && !input.as_object().unwrap().is_empty()
                                {
                                    Some(input.to_string())
                                } else {
                                    None
                                },
                                thinking_acc: String::new(),
                                signature: String::new(),
                                signature_seen: false,
                                redacted_data: String::new(),
                                discovery_raw: None,
                            },
                        );

                        // Emit the initial id and name so subscribers can pre-allocate UI for the tool call before arguments stream in
                        yield SamplingEvent::ToolCallDelta {
                            request_id: request_id.clone(),
                            tool_index,
                            id: Some(id),
                            name: Some(name),
                            arguments_delta: None,
                        };
                    }
                    ContentBlock::ServerToolUse { id, name, input, caller } => {
                        // apex-xk51 (R1/R2): the provider's hosted-tool-search
                        // CALL. Register the index (R2: its later
                        // `input_json_delta` / `content_block_stop` must not
                        // trip the fatal unopened-index class) and keep the
                        // start raw so the stop reconstructs the exact block
                        // with the accumulated `input`.
                        let authoritative = if input.is_object()
                            && !input.as_object().unwrap().is_empty()
                        {
                            // A non-empty start `input` is the authoritative
                            // search payload (wins over the streamed deltas),
                            // mirroring the ToolUse R7 rule.
                            Some(input.to_string())
                        } else {
                            None
                        };
                        let mut raw = serde_json::json!({
                            "type": "server_tool_use",
                            "id": id,
                            "name": name,
                            "input": input,
                        });
                        if let Some(caller) = caller {
                            raw["caller"] = serde_json::json!(caller);
                        }
                        blocks.insert(
                            index,
                            BlockState {
                                block_type: BlockType::Discovery,
                                text_acc: String::new(),
                                tool_name: String::new(),
                                tool_id: String::new(),
                                args_acc: String::new(),
                                authoritative_args: authoritative,
                                thinking_acc: String::new(),
                                signature: String::new(),
                                signature_seen: false,
                                redacted_data: String::new(),
                                discovery_raw: Some(raw),
                            },
                        );
                        // The model's search request is real model progress.
                        if !first_token_emitted {
                            first_token_emitted = true;
                            yield SamplingEvent::FirstToken {
                                request_id: request_id.clone(),
                            };
                        }
                    }
                    ContentBlock::ToolSearchToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => {
                        // apex-xk51 (R1/R2): the provider's hosted-tool-search
                        // ANSWER. `content` is complete at start (no deltas
                        // follow), so the raw is the whole block. Register the
                        // index (R2) so its stop is not fatal. No FirstToken:
                        // the answer is tool data, not model generation.
                        let raw = serde_json::json!({
                            "type": "tool_search_tool_result",
                            "tool_use_id": tool_use_id,
                            "content": content,
                        });
                        blocks.insert(
                            index,
                            BlockState {
                                block_type: BlockType::Discovery,
                                text_acc: String::new(),
                                tool_name: String::new(),
                                tool_id: String::new(),
                                args_acc: String::new(),
                                authoritative_args: None,
                                thinking_acc: String::new(),
                                signature: String::new(),
                                signature_seen: false,
                                redacted_data: String::new(),
                                discovery_raw: Some(raw),
                            },
                        );
                    }
                    ContentBlock::RedactedThinking { data } => {
                        blocks.insert(
                            index,
                            BlockState {
                                block_type: BlockType::RedactedThinking,
                                text_acc: String::new(),
                                tool_name: String::new(),
                                tool_id: String::new(),
                                args_acc: String::new(),
                                authoritative_args: None,
                                thinking_acc: String::new(),
                                signature: String::new(),
                                signature_seen: false,
                                redacted_data: data.clone(),
                                discovery_raw: None,
                            },
                        );
                        // No FirstToken: same as the base inert path, so
                        // recording the block does not move first-token timing.
                    }
                        // N-4: `ToolReference` is harness-SENT transcript data
                        // (the provider never mints it in a response) — open it
                        // inert (no FirstToken), same as the other non-model
                        // data blocks.
                        ContentBlock::Image { .. }
                        | ContentBlock::ToolResult { .. }
                        | ContentBlock::ToolReference { .. }
                        | ContentBlock::Unknown { .. } => {
                            if let ContentBlock::Unknown { kind } = &content_block {
                                let kind = kind.chars().take(128).collect::<String>();
                                yield SamplingEvent::Failed {
                                    request_id: request_id.clone(),
                                    error: SamplingErrorInfo::from(&SamplingError::serialization_message(
                                        format!("unsupported Messages block kind {kind:?}"))),
                                };
                                return;
                            }
                            let block_type = match content_block {
                                ContentBlock::Unknown { .. } => BlockType::Unknown,
                                _ => BlockType::Inert,
                            };
                            blocks.insert(
                                index,
                                BlockState {
                                    block_type,
                                    text_acc: String::new(),
                                    tool_name: String::new(),
                                    tool_id: String::new(),
                                    args_acc: String::new(),
                                    authoritative_args: None,
                                    thinking_acc: String::new(),
                                    signature: String::new(),
                                    signature_seen: false,
                                    redacted_data: String::new(),
                                    discovery_raw: None,
                                },
                            );
                        }
                    }
                    // end duplicate-check branch
                }
                }

                MessageStreamEvent::ContentBlockDelta { index, delta } => {
                    if terminal_delta_seen {
                        block_event_after_terminal = true;
                    }
                    if matches!(&delta, StreamDelta::CitationsDelta { .. })
                        && (terminal_delta_seen || blocks.get(&index)
                            .is_some_and(|state| state.block_type != BlockType::Text)) {
                        yield SamplingEvent::Failed {
                            request_id: request_id.clone(),
                            error: SamplingErrorInfo::from(&SamplingError::StreamError {
                                error_type: "invalid_citation_index".to_owned(),
                                message: format!("citations_delta requires an open text index {index}"),
                                code: None,
                            }),
                        };
                        return;
                    }
                    let delta_type = stream_delta_type(&delta);
                    if let Some(v) =
                        super::messages_invariants::check_content_block_delta(
                            index,
                            delta_type,
                            blocks.contains_key(&index),
                        )
                    {
                        if !v.is_fatal() {
                            tracing::warn!(violation = ?v, "messages-stream:invariant");
                        } else {
                            let message = format!(
                                "content_block_delta for unopened index {index} (delta {delta_type})"
                            );
                            yield SamplingEvent::Failed {
                                request_id: request_id.clone(),
                                error: SamplingErrorInfo::from(&SamplingError::StreamError {
                                    error_type: "unopened_index".to_owned(),
                                    message,
                                    code: None,
                                }),
                            };
                            return;
                        }
                    }
                    if let Some(state) = blocks.get_mut(&index) {
                        if matches!(
                            state.block_type,
                            BlockType::Unknown | BlockType::Inert | BlockType::RedactedThinking
                        ) {
                            // D3 phantom / inert / redacted_thinking (payload is
                            // complete at start): deltas are swallowed, never fatal.
                        } else {
                        match delta {
                            StreamDelta::CitationsDelta { .. } => {}
                            StreamDelta::ThinkingDelta { thinking, .. } => {
                                if !thinking.is_empty() {
                                    state.thinking_acc.push_str(&thinking);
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
                                        text: thinking,
                                        chunk_index,
                                    };
                                }
                            }
                            StreamDelta::SignatureDelta { signature } => {
                                for v in super::messages_invariants::check_signature_delta(
                                    index,
                                    state.block_type == BlockType::Thinking,
                                    state.thinking_acc.is_empty(),
                                    state.signature_seen,
                                ) {
                                    tracing::warn!(violation = ?v, "messages-stream:invariant");
                                }
                                state.signature = signature;
                                state.signature_seen = true;
                            }
                            StreamDelta::TextDelta { text } => {
                                if !text.is_empty() {
                                    state.text_acc.push_str(&text);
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
                                        text,
                                        chunk_index,
                                    };
                                }
                            }
                            StreamDelta::InputJsonDelta { partial_json } => {
                                state.args_acc.push_str(&partial_json);
                                if let Some(&tool_index) = block_to_tool_index.get(&index) {
                                    yield SamplingEvent::ToolCallDelta {
                                        request_id: request_id.clone(),
                                        tool_index,
                                        id: None,
                                        name: None,
                                        arguments_delta: Some(partial_json),
                                    };
                                }
                            }
                        }
                        }
                    }
                }

                MessageStreamEvent::ContentBlockStop { index } => {
                    if terminal_delta_seen {
                        block_event_after_terminal = true;
                    }
                    if let Some(v) =
                        super::messages_invariants::check_content_block_stop(
                            index,
                            blocks.contains_key(&index),
                        )
                    {
                        // xli StopForUnknownIndex: true corruption (the index
                        // never received a start — every start, including
                        // unknown-kind phantoms, records its index).
                        let message = format!("content_block_stop for unknown index {index}");
                        yield SamplingEvent::Failed {
                            request_id: request_id.clone(),
                            error: SamplingErrorInfo::from(&SamplingError::StreamError {
                                error_type: "unopened_index".to_owned(),
                                message,
                                code: None,
                            }),
                        };
                        return;
                    }
                    if let Some(state) = blocks.remove(&index) {
                        match state.block_type {
                            BlockType::Text => {
                                if !state.text_acc.is_empty() {
                                    if !assistant_text.is_empty() {
                                        assistant_text.push('\n');
                                    }
                                    assistant_text.push_str(&state.text_acc);
                                }
                            }
                            BlockType::Thinking => {
                                // Yield the encrypted signature at the thinking block's stop
                                // Partial-mode framing can then emit `signature_delta` before its `content_block_stop`
                                if !state.signature.is_empty() {
                                    yield SamplingEvent::ReasoningCompleted {
                                        request_id: request_id.clone(),
                                        signature: state.signature.clone(),
                                    };
                                }
                                if !state.thinking_acc.is_empty()
                                    && signature_marks_narration(&state.signature)
                                {
                                    chunk_index += 1;
                                    yield SamplingEvent::ChannelToken {
                                        request_id: request_id.clone(),
                                        channel: SamplingChannel::Narration,
                                        text: state.thinking_acc.clone(),
                                        chunk_index,
                                    };
                                }
                                if !state.thinking_acc.is_empty() || !state.signature.is_empty() {
                                    // Anthropic Messages API `Thinking` blocks uniquely carry an encrypted `signature` distinct from the text
                                    // Either field may be empty
                                    // Build directly rather than via `synthesized_reasoning_item` since the helper assumes a non-empty summary
                                    let summary = if state.thinking_acc.is_empty() {
                                        vec![]
                                    } else {
                                        vec![rs::SummaryPart::SummaryText(
                                            rs::SummaryTextContent {
                                                text: state.thinking_acc,
                                            },
                                        )]
                                    };
                                    let encrypted_content = if state.signature.is_empty() {
                                        None
                                    } else {
                                        Some(state.signature)
                                    };
                                    items.push(ConversationItem::Reasoning(rs::ReasoningItem {
                                        // 0.42.1 widened `id` to `Option<String>`; keep the synthesized
                                        // empty id as `Some("")` so replayed bytes are unchanged.
                                        id: Some(String::new()),
                                        summary,
                                        content: None,
                                        encrypted_content,
                                        status: None,
                                    }.into()));
                                }
                            }
                            BlockType::ToolUse => {
                                assistant_tool_calls.push(ToolCall {
                                    namespace: None,
                                    id: std::sync::Arc::<str>::from(state.tool_id),
                                    name: state.tool_name,
                                    // R7: the authoritative `input` wins over
                                    // the accumulated deltas when present.
                                    arguments: std::sync::Arc::<str>::from(
                                        state
                                            .authoritative_args
                                            .unwrap_or_else(|| state.args_acc),
                                    ),
                                });
                            }
                            // apex-xk51 (R1): reconstruct the exact provider
                            // block and decode it onto the Discovery carrier.
                            // For `server_tool_use` the `input` is rebuilt
                            // from the authoritative start (if any) or the
                            // accumulated `input_json_delta`;
                            // `tool_search_tool_result` carries its full
                            // `content` from start (no deltas). The arm never
                            // fatals (brief §0): a reconstruction that does not
                            // parse is dropped, not an error.
                            BlockType::Discovery => {
                                let raw = state.discovery_raw;
                                let authoritative_args = state.authoritative_args;
                                let args_acc = state.args_acc;
                                if let Some(mut raw) = raw {
                                    if raw
                                        .get("type")
                                        .and_then(serde_json::Value::as_str)
                                        == Some("server_tool_use")
                                    {
                                        let input_str =
                                            authoritative_args.unwrap_or(args_acc);
                                        if !input_str.is_empty() {
                                            if let Ok(v) =
                                                serde_json::from_str::<serde_json::Value>(
                                                    &input_str,
                                                )
                                            {
                                                raw["input"] = v;
                                            }
                                        }
                                    }
                                    if let Ok(item) = ToolSearchItem::from_wire(raw) {
                                        let native_search = item.raw().get("type").and_then(serde_json::Value::as_str) == Some("tool_search_tool_result")
                                            || matches!(item.raw().get("name").and_then(serde_json::Value::as_str), Some("tool_search_tool_bm25" | "tool_search_tool_regex"));
                                        if native_search {
                                            yield SamplingEvent::MessagesToolSearchDisplay { request_id: request_id.clone(), item: item.clone() };
                                        }
                                        items.push(ConversationItem::Discovery { item });
                                    }
                                }
                            }
                            BlockType::RedactedThinking => {
                                if !state.redacted_data.is_empty() {
                                    items.push(ConversationItem::Reasoning(
                                        xai_grok_sampling_types::ReasoningItemStore {
                                            item: rs::ReasoningItem {
                                                id: Some(String::new()),
                                                summary: vec![],
                                                content: None,
                                                encrypted_content: None,
                                                status: None,
                                            },
                                            mint_tag: None,
                                            source_backend: None,
                                            redacted_thinking: Some(state.redacted_data),
                                        },
                                    ));
                                }
                            }
                            // D3 phantom / inert: the stop is a no-op.
                            BlockType::Unknown | BlockType::Inert => {}
                        }
                    }
                }

                MessageStreamEvent::MessageDelta { delta, usage } => {
                    // L110 (Q9): terminal replacement — the delta's whole state
                    // (Missing/Null/Value) replaces the start value; never overlays.
                    // L105 (Q4): a non-null delta container replaces the start
                    // value; omission or null retains the exact start state.
                    if let Some(container) = delta.container.as_ref() {
                        final_container = WirePresence::value(container.clone());
                    }
                    if let Some(sr) = delta.stop_reason.as_ref() {
                        final_stop_details = delta.stop_details.clone();
                        final_raw_stop_reason = Some(sr.wire_str());
                        final_wire_stop_reason = Some(sr.clone());
                        final_stop_sequence = delta.stop_sequence.as_ref().cloned();
                        terminal_delta_seen = true;
                        // The public wrapper supplies no capture and retains the fatal pause path.
                        if capture.is_none() || !matches!(&sr, messages::StopReason::PauseTurn) {
                        final_stop_reason = Some(match sr {
                            messages::StopReason::EndTurn => StopReason::Stop,
                            messages::StopReason::MaxTokens => StopReason::Length,
                            messages::StopReason::StopSequence => StopReason::Stop,
                            messages::StopReason::ToolUse => StopReason::ToolCalls,
                            // The model declined to continue; whatever streamed is the complete response, so end the turn cleanly
                            messages::StopReason::Refusal => StopReason::ContentFilter,
                            // A pause that ends the turn is the typed incomplete result.
                            // The shell returns that kind before compaction, recovery, or resubmit.
                            messages::StopReason::PauseTurn => {
                                let err = SamplingError::incomplete_turn("pause_turn");
                                yield SamplingEvent::Failed {
                                    request_id: request_id.clone(),
                                    error: SamplingErrorInfo::from(&err),
                                };
                                return;
                            }
                            // Spec L4280: a context-window completion is its own typed
                            // terminal — NEVER length-salvaged (distinct from `Length`;
                            // the item-1 invariant). Provenance:
                            // frozen-spec@2cbc222c §6.3 L4280.
                            messages::StopReason::ModelContextWindowExceeded => {
                                StopReason::ContextWindowExceeded
                            }
                            // L4282: an unrecognized wire value still maps (so the stream
                            // reaches the post-loop check); the B5 enforcement below
                            // turns it into the stream-protocol error naming the wire
                            // string
                            messages::StopReason::Unknown(_) => StopReason::Stop,
                        });
                        }
                    }
                    let output_incoming = usage.output_tokens;
                    let input_incoming = usage.input_tokens.as_ref().copied();
                    // R2: usage counters are monotonic across
                    // message_start → message_delta; a regressed counter is
                    // warned and SKIPPED (previous kept) — recoverable,
                    // never fatal (R-risk-4: live audit at A6 finalizes the
                    // recoverable-vs-fatal call against L2 wire logs).
                    if let Some(v) =
                        super::messages_invariants::check_usage_counter(
                            "input_tokens",
                            input_incoming,
                            prev_input_tokens,
                        )
                    {
                        tracing::warn!(violation = ?v, "messages-stream:invariant");
                    } else if let Some(input) = input_incoming {
                        prev_input_tokens = input;
                        final_input_tokens = input;
                    }
                    if let Some(v) = super::messages_invariants::check_usage_counter(
                        "output_tokens",
                        Some(output_incoming),
                        prev_output_tokens,
                    ) {
                        tracing::warn!(violation = ?v, "messages-stream:invariant");
                    } else {
                        prev_output_tokens = output_incoming;
                        final_output_tokens = output_incoming;
                    }
                    // L4255 (Q14): a non-null value replaces the start value; omission
                    // or JSON null retains the exact message_start state.
                    if let Some(cache_read) = usage.cache_read_input_tokens.as_ref().copied() {
                        final_cache_read_input_tokens = cache_read;
                    }
                    if let Some(cache_creation) =
                        usage.cache_creation_input_tokens.as_ref().copied()
                    {
                        final_cache_creation_input_tokens = cache_creation;
                    }
                    // Override the message_start value when the terminal delta
                    // carries its own decomposition (preserve otherwise).
                    if let Some(thinking) = usage.output_tokens_details.as_ref()
                        .and_then(|details| details.thinking_tokens.as_ref()) {
                        final_reasoning_tokens = *thinking;
                    }
                }

                MessageStreamEvent::MessageStop => {
                    // R3: `message_stop` while any block is still open is a
                    // truncation — the provider never closed the block it
                    // (claiming) finished (xli eq-11/eq-19 shape).
                    if !blocks.is_empty() {
                        // L1976-1978 carve-out (scope option approved in this cut): a
                        // `max_tokens` terminal with exactly ONE open final `tool_use`
                        // block is the spec's pinned exception — the provider cut the
                        // stream mid-arguments; complete the call with the partial args
                        // (the `LengthPolicy` verdict then makes it non-executing per
                        // L2021-2022). Overlapping opens (SM8b) and any block event after
                        // the terminal delta (m-3, spec-forbidden ordering) are NOT the
                        // exception shape. Provenance: frozen-spec@2cbc222c L1976-1978.
                        let carve_out = matches!(final_stop_reason, Some(StopReason::Length))
                            && !block_event_after_terminal
                            && blocks.len() == 1
                            && matches!(
                                blocks.values().next().map(|b| &b.block_type),
                                Some(BlockType::ToolUse)
                            );
                        if !carve_out {
                            let open: Vec<u32> = blocks.keys().copied().collect();
                            let message = format!(
                                "message_stop before all blocks ended (open indices: {open:?})"
                            );
                            yield SamplingEvent::Failed {
                                request_id: request_id.clone(),
                                error: SamplingErrorInfo::from(&SamplingError::StreamError {
                                    error_type: "unclosed_blocks".to_owned(),
                                    message,
                                    code: None,
                                }),
                            };
                            return;
                        }
                        let (_, state) = blocks
                            .pop_first()
                            .expect("the carve-out above checked exactly one open block");
                        assistant_tool_calls.push(ToolCall {
                            namespace: None,
                            id: std::sync::Arc::<str>::from(state.tool_id),
                            name: state.tool_name,
                            arguments: std::sync::Arc::<str>::from(
                                state
                                    .authoritative_args
                                    .unwrap_or_else(|| state.args_acc),
                            ),
                        });
                    }
                    // Final message complete; the loop exits naturally when the underlying stream ends
                    message_stop_seen = true;
                }

                MessageStreamEvent::Ping => {
                    // Liveness only, no action; the inner timeout was already reset above by the successful `next()`
                }

                MessageStreamEvent::Error { error } => {
                    let error_message = format!("{}: {}", error.r#type, error.message);
                    let err = SamplingError::Api {
                        status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                        message: error_message,
                        model_metadata: None,
                        retry_after_secs: None,
                        should_retry: None,
                        // Messages-style error events carry no code slot.
                        error_code: None,
                    };
                    yield SamplingEvent::Failed {
                        request_id: request_id.clone(),
                        error: SamplingErrorInfo::from(&err),
                    };
                    return;
                }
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
        }

        // R3: the raw stream ended without a `message_stop` — truncated
        // ("without done" shape). Pre-MW-3 this was a silent `Completed`;
        // spec G6: NEW hard failure, live-verified at A6.
        if !message_stop_seen {
            let err = SamplingError::StreamError {
                error_type: "stream_truncated".to_owned(),
                message: "stream ended without done (no message_stop)".to_owned(),
                code: None,
            };
            yield SamplingEvent::Failed {
                request_id: request_id.clone(),
                error: SamplingErrorInfo::from(&err),
            };
            return;
        }

        // L4282 (46b R3): a terminal without a stop_reason is a stream-protocol
        // error. Absent and JSON-null are indistinguishable at the DTO (A3) —
        // both are errors; the stream never completes without a typed terminal.
        let captured_pause = capture.is_some()
            && matches!(final_wire_stop_reason, Some(messages::StopReason::PauseTurn));
        if final_stop_reason.is_none() && !captured_pause {
            let err = SamplingError::StreamError {
                error_type: "stop_reason_absent".to_owned(),
                message: "the terminal message_delta carried no stop_reason".to_owned(),
                code: None,
            };
            yield SamplingEvent::Failed {
                request_id: request_id.clone(),
                error: SamplingErrorInfo::from(&err),
            };
            return;
        }
        // L4282 (46b R3): an unrecognized wire stop_reason is a stream-protocol
        // error naming the wire string (the raw wire value drives this check —
        // the projection above is lossy)
        if let Some(messages::StopReason::Unknown(wire)) = final_wire_stop_reason.as_ref() {
            let err = SamplingError::StreamError {
                error_type: "stop_reason_unknown".to_owned(),
                message: format!("unrecognized stop_reason on the terminal delta: {wire}"),
                code: None,
            };
            yield SamplingEvent::Failed {
                request_id: request_id.clone(),
                error: SamplingErrorInfo::from(&err),
            };
            return;
        }

        // A `Length` stop is NOT failed here
        // The transform completes with `stop_reason=Length` and `drive_l2` decides fail-vs-salvage per the request's `LengthPolicy`

        // ── Build the final response ─────────────────────────────────
        let model_id = final_model.unwrap_or_default();
        // Match the OAI Responses convention: prompt_tokens holds the full prompt, cached_prompt_tokens counts cache hits only
        let total_prompt_tokens = final_input_tokens
            .saturating_add(final_cache_read_input_tokens)
            .saturating_add(final_cache_creation_input_tokens);
        let usage = if total_prompt_tokens > 0 || final_output_tokens > 0 {
            Some(TokenUsage {
                prompt_tokens: total_prompt_tokens,
                completion_tokens: final_output_tokens,
                total_tokens: total_prompt_tokens.saturating_add(final_output_tokens),
                reasoning_tokens: final_reasoning_tokens,
                cached_prompt_tokens: final_cache_read_input_tokens,
                cache_creation_prompt_tokens: final_cache_creation_input_tokens,
                cache_creation_5m_input_tokens: final_cache_creation_5m_input_tokens,
                cache_creation_1h_input_tokens: final_cache_creation_1h_input_tokens,
            })
        } else {
            None
        };

        let stop_reason = if final_stop_reason == Some(StopReason::Length) {
            // Length wins even over completed tool_use blocks
            // The provider closes a block it cut mid-stream, so the trailing call's arguments may be silently truncated
            // Fail-vs-salvage belongs to the `LengthPolicy` gate
            final_stop_reason
        } else if !assistant_tool_calls.is_empty()
            && !matches!(
                final_stop_reason,
                Some(StopReason::ContentFilter) | Some(StopReason::ContextWindowExceeded)
            )
        {
            // Completed tool_use blocks win over a plain stop: the calls are real
            // model output the agent loop must resolve. Refusal (spec L4278) and
            // context-full (spec L4280) keep their typed terminals even with
            // completed tools — the calls stay on the item and the shell rejects
            // them pre-commit (never executing them). Provenance:
            // frozen-spec@2cbc222c §6.3 L4278/L4280.
            Some(StopReason::ToolCalls)
        } else {
            final_stop_reason
        };

        // R3: at a completed (non-Length) terminal, every tool call's
        // arguments must be empty (G5: the proven `""` shape) or valid JSON —
        // the provider asserted the call is complete, so garbage args are a
        // deterministic failure (the eq-10 tool_args_state class). `Length`
        // terminals are EXCLUDED: the provider cut the stream, the
        // intentionally-truncated prefix is the 09-09 proven salvage shape
        // for `drive_l2`'s LengthPolicy (pinned by
        // max_tokens_with_tool_use_keeps_length_stop).
        // `ContextWindowExceeded` terminals are the same cut-stream class
        // (apex-ayl.49): the provider hit the context window mid-generation, so
        // the prefix is as proven as the Length one and the typed terminal flows
        // through unvalidated.
        if !matches!(
            stop_reason,
            Some(StopReason::Length) | Some(StopReason::ContextWindowExceeded)
        ) {
            for tc in &assistant_tool_calls {
                if !tc.arguments.is_empty()
                    && serde_json::from_str::<serde_json::Value>(&tc.arguments).is_err()
                {
                    let message = format!(
                        "tool call `{}` arguments are not valid JSON",
                        tc.name
                    );
                    yield SamplingEvent::Failed {
                        request_id: request_id.clone(),
                        error: SamplingErrorInfo::from(&SamplingError::StreamError {
                            error_type: "invalid_tool_args".to_owned(),
                            message,
                            code: None,
                        }),
                    };
                    return;
                }
            }
        }

        let assistant_item = ConversationItem::Assistant(AssistantItem {
            content: std::sync::Arc::<str>::from(assistant_text),
            tool_calls: assistant_tool_calls,
            model_id: Some(model_id),
            model_fingerprint: None,
            // The Messages API does not echo the applied reasoning effort.
            reasoning_effort: None,
        });

        items.push(assistant_item);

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

        // OQ-2: the retained container state is held but NOT projected onto the
        // port's ConversationResponse (no consumer) — the L105/L4258
        // retain/replace rule is live code, pinned at the DTO level (G12/G13);
        // the drop keeps the zero-new-warnings discipline.
        drop(final_container);

        let response = ConversationResponse {
            items,
            stop_reason,
            usage,
            // Anthropic Messages API carries no cost on the wire.
            cost_usd_ticks: None,
            message_chunks_emitted: message_chunk_count,
            doom_loop_signals: Vec::new(),
            stop_message: final_stop_details.as_ref().and_then(|d| d.explanation.as_ref().cloned()),
            message_id: final_message_id,
            raw_stop_reason: final_raw_stop_reason,
            stop_sequence: final_stop_sequence,
        };

        if let Some(capture) = capture.as_deref_mut()
            && (!capture.is_passive() || capture.failure.is_none()) {
            match capture.finish(&response) {
                Ok(content) => capture.completed = Some(CompletedAttempt {
                    content,
                    response: response.clone(),
                    metrics: metrics.clone(),
                }),
                Err(error) if capture.is_passive() => {
                    capture.failure = Some(error);
                }
                Err(error) => {
                    capture.failure = Some(error);
                    yield SamplingEvent::Failed {
                        request_id: request_id.clone(),
                        error: SamplingErrorInfo::from(&SamplingError::StreamError {
                            error_type: "unfaithful_messages_capture".to_owned(),
                            message: error.message().to_owned(),
                            code: None,
                        }),
                    };
                    return;
                }
            }
        }
        if captured_pause {
            return;
        }
        yield SamplingEvent::Completed {
            request_id: request_id.clone(),
            response: Box::new(response),
            metrics,
        };
    }
}

#[cfg(test)]
#[path = "messages_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "messages_equiv_tests.rs"]
mod equiv_tests;
