//! These tests live outside `messages.rs` so the implementation reads top-to-bottom.
//! `#[path = "messages_tests.rs"] mod tests;` in messages.rs wires them in.

use super::*;
use futures_util::stream;
use std::pin::pin;
use xai_grok_sampling_types::messages::{
    CacheCreation, ContentBlock, MessageDeltaBody, MessageDeltaUsage, MessagesResponse,
    MessagesUsage, OutputTokensDetails, StopDetails, StreamDelta, StreamError,
};
use xai_grok_sampling_types::presence::WirePresence;

#[path = "messages_replay_order_contract_tests.rs"]
mod replay_order_contract;

fn nth<T>(xs: &[T], i: usize) -> &T {
    let Some(x) = xs.get(i) else {
        panic!("expected item {i}, got {} items", xs.len());
    };
    x
}

fn rid() -> RequestId {
    RequestId::from("msg-test")
}

fn message_start() -> MessageStreamEvent {
    MessageStreamEvent::MessageStart {
        message: MessagesResponse {
            id: "msg_1".into(),
            r#type: "message".into(),
            role: "assistant".into(),
            content: vec![],
            model: "messages-compatible-model".into(),
            stop_reason: WirePresence::null(),
            stop_sequence: WirePresence::missing(),
            usage: MessagesUsage {
                input_tokens: 10,
                output_tokens: 0,
                server_tool_use: Default::default(),
                extra: Default::default(),
                cache_creation_input_tokens: WirePresence::missing(),
                cache_read_input_tokens: WirePresence::missing(),
                output_tokens_details: WirePresence::missing(),
                cache_creation: WirePresence::missing(),
            },
            container: WirePresence::missing(),
            stop_details: WirePresence::missing(),
        },
    }
}

// ========================================================================
// 46c WIREPRESENCE-1 (GAP-SA-1): response-side A0 closure helpers +
// accumulator goldens G16-G25 (46c sub-SDD §6). RED-C6: authored against
// the pre-cut-A tree — LABELED compile red: the start-side constructors
// below name the ADDed `MessagesResponse` members (`container`,
// `stop_details`), which do not exist before cut A. The carrier-parameter
// `message_delta_with_cache` / `message_delta_with_thinking` signatures
// (G21-G24) migrate with this batch; their existing call sites adapt with
// GREEN-ACC.
// ========================================================================

/// The refusal stop-details value used by the G16-G19 terminal-replacement proofs.
fn refusal_stop_details(explanation: &str) -> StopDetails {
    StopDetails {
        r#type: WirePresence::value("refusal".to_owned()),
        category: WirePresence::value("frontier_llm".to_owned()),
        explanation: WirePresence::value(explanation.to_owned()),
        extra: Default::default(),
    }
}

/// 46c helper: base start event with the `stop_details` carrier varied; all other carriers missing.
fn message_start_with_stop_details(stop_details: WirePresence<StopDetails>) -> MessageStreamEvent {
    MessageStreamEvent::MessageStart {
        message: MessagesResponse {
            id: "msg_46c".into(),
            r#type: "message".into(),
            role: "assistant".into(),
            content: vec![],
            model: "messages-compatible-model".into(),
            stop_reason: WirePresence::null(),
            stop_sequence: WirePresence::missing(),
            usage: MessagesUsage {
                input_tokens: 10,
                output_tokens: 0,
                server_tool_use: Default::default(),
                extra: Default::default(),
                cache_creation_input_tokens: WirePresence::missing(),
                cache_read_input_tokens: WirePresence::missing(),
                output_tokens_details: WirePresence::missing(),
                cache_creation: WirePresence::missing(),
            },
            container: WirePresence::missing(),
            stop_details,
        },
    }
}

/// 46c helper: base terminal delta with the `stop_details` carrier varied; all other carriers missing.
fn message_delta_with_stop_details(stop_details: WirePresence<StopDetails>) -> MessageStreamEvent {
    MessageStreamEvent::MessageDelta {
        delta: MessageDeltaBody {
            stop_reason: WirePresence::value(messages::StopReason::EndTurn),
            stop_sequence: WirePresence::missing(),
            stop_details,
            container: WirePresence::missing(),
        },
        usage: MessageDeltaUsage {
            output_tokens: 1,
            server_tool_use: Default::default(),
            extra: Default::default(),
            input_tokens: WirePresence::missing(),
            cache_read_input_tokens: WirePresence::missing(),
            cache_creation_input_tokens: WirePresence::missing(),
            output_tokens_details: WirePresence::missing(),
        },
    }
}

/// 46c helper: base start event with the `container` carrier varied; all other carriers missing.
fn message_start_with_container(container: WirePresence<serde_json::Value>) -> MessageStreamEvent {
    MessageStreamEvent::MessageStart {
        message: MessagesResponse {
            id: "msg_46c".into(),
            r#type: "message".into(),
            role: "assistant".into(),
            content: vec![],
            model: "messages-compatible-model".into(),
            stop_reason: WirePresence::null(),
            stop_sequence: WirePresence::missing(),
            usage: MessagesUsage {
                input_tokens: 10,
                output_tokens: 0,
                server_tool_use: Default::default(),
                extra: Default::default(),
                cache_creation_input_tokens: WirePresence::missing(),
                cache_read_input_tokens: WirePresence::missing(),
                output_tokens_details: WirePresence::missing(),
                cache_creation: WirePresence::missing(),
            },
            container,
            stop_details: WirePresence::missing(),
        },
    }
}

/// 46c helper: base terminal delta with the `container` carrier varied; all other carriers missing.
fn message_delta_with_container(container: WirePresence<serde_json::Value>) -> MessageStreamEvent {
    MessageStreamEvent::MessageDelta {
        delta: MessageDeltaBody {
            stop_reason: WirePresence::value(messages::StopReason::EndTurn),
            stop_sequence: WirePresence::missing(),
            stop_details: WirePresence::missing(),
            container,
        },
        usage: MessageDeltaUsage {
            output_tokens: 1,
            server_tool_use: Default::default(),
            extra: Default::default(),
            input_tokens: WirePresence::missing(),
            cache_read_input_tokens: WirePresence::missing(),
            cache_creation_input_tokens: WirePresence::missing(),
            output_tokens_details: WirePresence::missing(),
        },
    }
}

fn text_block_start(index: u32) -> MessageStreamEvent {
    MessageStreamEvent::ContentBlockStart {
        index,
        content_block: ContentBlock::Text {
            text: String::new(),
            citations: xai_grok_sampling_types::presence::WirePresence::missing(),
            cache_control: None,
        },
    }
}

fn text_delta(index: u32, text: &str) -> MessageStreamEvent {
    MessageStreamEvent::ContentBlockDelta {
        index,
        delta: StreamDelta::TextDelta { text: text.into() },
    }
}

fn block_stop(index: u32) -> MessageStreamEvent {
    MessageStreamEvent::ContentBlockStop { index }
}

/// The event sequence for one thinking block: start, one text delta, one signature delta, stop.
fn thinking_block(
    index: u32,
    text: &str,
    sig: &str,
) -> Vec<Result<MessageStreamEvent, SamplingError>> {
    vec![
        Ok(MessageStreamEvent::ContentBlockStart {
            index,
            content_block: ContentBlock::Thinking {
                thinking: String::new(),
                signature: String::new(),
            },
        }),
        Ok(MessageStreamEvent::ContentBlockDelta {
            index,
            delta: StreamDelta::ThinkingDelta {
                thinking: text.into(),
                estimated_tokens: WirePresence::missing(),
            },
        }),
        Ok(MessageStreamEvent::ContentBlockDelta {
            index,
            delta: StreamDelta::SignatureDelta {
                signature: sig.into(),
            },
        }),
        Ok(block_stop(index)),
    ]
}

fn message_delta_with_stop(stop: messages::StopReason) -> MessageStreamEvent {
    MessageStreamEvent::MessageDelta {
        delta: MessageDeltaBody {
            stop_reason: WirePresence::value(stop),
            stop_sequence: WirePresence::missing(),
            stop_details: WirePresence::missing(),
            container: WirePresence::missing(),
        },
        usage: MessageDeltaUsage {
            output_tokens: 5,
            server_tool_use: Default::default(),
            extra: Default::default(),
            input_tokens: WirePresence::value(10),
            cache_read_input_tokens: WirePresence::missing(),
            cache_creation_input_tokens: WirePresence::missing(),
            output_tokens_details: WirePresence::missing(),
        },
    }
}

/// A refusal `message_delta` carrying a provider `stop_details.explanation`, mirroring the Anthropic Messages API ToS auto-refusal wire shape.
fn message_delta_refusal_with_explanation(explanation: &str) -> MessageStreamEvent {
    MessageStreamEvent::MessageDelta {
        delta: MessageDeltaBody {
            stop_reason: WirePresence::value(messages::StopReason::Refusal),
            stop_sequence: WirePresence::missing(),
            stop_details: WirePresence::value(StopDetails {
                r#type: WirePresence::value("refusal".to_string()),
                category: WirePresence::value("frontier_llm".to_string()),
                explanation: WirePresence::value(explanation.to_string()),
                extra: Default::default(),
            }),
            container: WirePresence::missing(),
        },
        usage: MessageDeltaUsage {
            output_tokens: 0,
            server_tool_use: Default::default(),
            extra: Default::default(),
            input_tokens: WirePresence::value(10),
            cache_read_input_tokens: WirePresence::missing(),
            cache_creation_input_tokens: WirePresence::missing(),
            output_tokens_details: WirePresence::missing(),
        },
    }
}

async fn collect(s: impl Stream<Item = SamplingEvent>) -> Vec<SamplingEvent> {
    let mut out = Vec::new();
    let mut s = pin!(s);
    while let Some(ev) = s.next().await {
        out.push(ev);
    }
    out
}

/// The tokens the stream emitted on one channel, in order.
fn channel_tokens(evs: &[SamplingEvent], channel: SamplingChannel) -> Vec<&str> {
    evs.iter()
        .filter_map(|e| match e {
            SamplingEvent::ChannelToken {
                channel: c, text, ..
            } if *c == channel => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// R3: a stream that ends without `message_stop` is truncated — the pre-MW-3
/// behavior was a silent `Completed`, which is now a hard failure (spec G6:
/// NEW hard failure; live verification at A6 records the observed terminal
/// event of every live turn).
///
/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/pi_messages.rs :: stream_fails_truncated_and_unended_blocks (re-expressed, "without done" half; the pre-MW-3 test of this file pinned the old silent-complete behavior and is amended here, disclosed in the MW-3 R2/R3 commit body)
#[tokio::test]
async fn empty_stream_fails_truncated_without_done() {
    let raw = stream::iter(Vec::<Result<MessageStreamEvent, SamplingError>>::new()).boxed();
    let events = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    assert_eq!(events.len(), 2);
    assert!(matches!(events[0], SamplingEvent::StreamStarted { .. }));
    match &events[1] {
        SamplingEvent::Failed { error, .. } => {
            assert_eq!(error.kind, crate::events::SamplingErrorKind::Api);
            assert!(
                error.message.contains("stream error (stream_truncated)"),
                "got {}",
                error.message
            );
            assert!(error.message.contains("without done"));
            assert!(
                error.is_retryable,
                "stream errors keep the actor retry path"
            );
        }
        other => panic!("expected Failed(stream_truncated), got {other:?}"),
    }
}

#[tokio::test]
async fn empty_stream_yields_started_then_retryable_failure() {
    let raw = stream::iter(Vec::<Result<MessageStreamEvent, SamplingError>>::new()).boxed();
    let events = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    assert_eq!(events.len(), 2);
    assert!(matches!(
        nth(&events, 0),
        SamplingEvent::StreamStarted { .. }
    ));
    let SamplingEvent::Failed { error, .. } = nth(&events, 1) else {
        panic!("empty stream must not report successful completion");
    };
    assert!(error.is_retryable);
    assert!(error.message.contains("stream_truncated"));
    assert!(error.message.contains("without done"));
}

#[tokio::test]
async fn text_block_assembles_into_completed_response() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(text_block_start(0)),
        Ok(text_delta(0, "Hello, ")),
        Ok(text_delta(0, "world!")),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    let text_tokens = channel_tokens(&evs, SamplingChannel::Text);
    assert_eq!(text_tokens, vec!["Hello, ", "world!"]);

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let a = response.assistant().expect("assistant item present");
            assert_eq!(a.content.as_ref(), "Hello, world!");
            assert_eq!(a.model_id.as_deref(), Some("messages-compatible-model"));
            assert_eq!(response.stop_reason, Some(StopReason::Stop));
            // Provider message id and the verbatim wire stop reason survive onto the response (collapsed `stop_reason` loses the string)
            assert_eq!(response.message_id.as_deref(), Some("msg_1"));
            assert_eq!(response.raw_stop_reason.as_deref(), Some("end_turn"));
            let u = response.usage.as_ref().expect("usage extracted");
            assert_eq!(u.prompt_tokens, 10);
            assert_eq!(u.completion_tokens, 5);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[tokio::test]
async fn thinking_block_emits_reasoning_channel_and_preserved_in_response() {
    let thinking_start = MessageStreamEvent::ContentBlockStart {
        index: 0,
        content_block: ContentBlock::Thinking {
            thinking: String::new(),
            signature: String::new(),
        },
    };
    let thinking_delta = MessageStreamEvent::ContentBlockDelta {
        index: 0,
        delta: StreamDelta::ThinkingDelta {
            thinking: "let me think...".into(),
            estimated_tokens: WirePresence::missing(),
        },
    };
    let sig_delta = MessageStreamEvent::ContentBlockDelta {
        index: 0,
        delta: StreamDelta::SignatureDelta {
            signature: "abc123".into(),
        },
    };
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(thinking_start),
        Ok(thinking_delta),
        Ok(sig_delta),
        Ok(block_stop(0)),
        // apex-ayl.49 B5 census (STOP-6, reported in the driver report): the
        // L4282 terminal check makes a stream that ends at `message_stop`
        // without a `message_delta` a protocol error (`stop_reason_absent`).
        // This pre-existing fixture is completed with a terminal delta; every
        // assertion below (thinking channel, signature preservation) is
        // unchanged — the fixture models a spec-conformant stream.
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    let reasoning_tokens = channel_tokens(&evs, SamplingChannel::Reasoning);
    assert_eq!(reasoning_tokens, vec!["let me think..."]);

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let r = response
                .reasoning_items()
                .next()
                .expect("reasoning sibling preserved");
            let Some(part) = r.summary.first() else {
                panic!("expected a summary part");
            };
            let rs::SummaryPart::SummaryText(t) = part;
            assert_eq!(t.text, "let me think...");
            assert_eq!(r.encrypted_content.as_deref(), Some("abc123"));
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

/// `thinking(sig1) → text → thinking(sig2)` must emit each thinking block's own signature, in order, on its own `ReasoningCompleted`.
/// The event fires at the block's stop, so per-index signatures reach the headless reducer instead of collapsing to one.
#[tokio::test]
async fn multiple_thinking_blocks_emit_per_block_signatures_in_order() {
    let mut events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![Ok(message_start())];
    events.extend(thinking_block(0, "first", "sig-1"));
    events.push(Ok(text_block_start(1)));
    events.push(Ok(text_delta(1, "interlude")));
    events.push(Ok(block_stop(1)));
    events.extend(thinking_block(2, "second", "sig-2"));
    events.push(Ok(MessageStreamEvent::MessageStop));

    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    let sigs: Vec<&str> = evs
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::ReasoningCompleted { signature, .. } => Some(signature.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        sigs,
        vec!["sig-1", "sig-2"],
        "each thinking block emits its own signature in order"
    );
}

/// A base64 signature whose readable header names the block kind.
/// Real Anthropic Messages API signatures carry "thinking" or "narration" there.
fn signature_with_kind(kind: &[u8]) -> String {
    use base64::Engine as _;
    let mut bytes = vec![
        0x08, 0x04, 0x12, 0xf3, 0x06, 0x0a, 0x11, 0x08, 0x11, 0x18, 0x02, 0x38,
    ];
    bytes.extend_from_slice(&[0x01, 0x42, kind.len().try_into().expect("kind fits u8")]);
    bytes.extend_from_slice(kind);
    // A fake ciphertext tail. `signature_marks_narration` decodes only the first 48 chars
    bytes.extend_from_slice(&[0xab; 40]);
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// A narration-signed thinking block re-emits its full text on the Narration channel at its stop.
/// A "thinking"-signed block never reaches the Narration channel.
#[tokio::test]
async fn narration_signed_thinking_block_reemits_on_narration_channel() {
    let mut events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![Ok(message_start())];
    events.extend(thinking_block(
        0,
        "internal reasoning",
        &signature_with_kind(b"thinking"),
    ));
    events.extend(thinking_block(
        1,
        "Found the bug; fixing auth.py next.",
        &signature_with_kind(b"narration"),
    ));
    // An empty narration-signed block must emit nothing on the Narration channel
    events.extend(thinking_block(2, "", &signature_with_kind(b"narration")));
    events.push(Ok(text_block_start(3)));
    events.push(Ok(text_delta(3, "final answer")));
    events.push(Ok(block_stop(3)));
    events.push(Ok(message_delta_with_stop(messages::StopReason::EndTurn)));
    events.push(Ok(MessageStreamEvent::MessageStop));

    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    let narration_tokens = channel_tokens(&evs, SamplingChannel::Narration);
    assert_eq!(
        narration_tokens,
        vec!["Found the bug; fixing auth.py next."]
    );

    // Both non-empty blocks still stream on the Reasoning channel
    let reasoning_tokens = channel_tokens(&evs, SamplingChannel::Reasoning);
    assert_eq!(
        reasoning_tokens,
        vec!["internal reasoning", "Found the bug; fixing auth.py next."]
    );

    match evs.last().expect("stream yields events") {
        SamplingEvent::Completed { response, .. } => {
            // Narration stays out of the assistant text. On the wire it is a thinking block
            assert_eq!(response.assistant_text(), "final answer");
            // Every thinking block survives into passback in order; narration must not evict the reasoning block
            let summaries: Vec<String> = response
                .reasoning_items()
                .map(|r| {
                    r.summary
                        .iter()
                        .map(|rs::SummaryPart::SummaryText(t)| t.text.as_str())
                        .collect()
                })
                .collect();
            assert_eq!(
                summaries,
                vec![
                    "internal reasoning",
                    "Found the bug; fixing auth.py next.",
                    ""
                ]
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

/// Signature deltas replace the start-seeded signature and each prior delta.
#[tokio::test]
async fn start_seeded_signature_is_replaced_by_last_delta() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(MessageStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::Thinking {
                thinking: String::new(),
                signature: "seeded".into(),
            },
        }),
        Ok(MessageStreamEvent::ContentBlockDelta {
            index: 0,
            delta: StreamDelta::SignatureDelta {
                signature: "part-a".into(),
            },
        }),
        Ok(MessageStreamEvent::ContentBlockDelta {
            index: 0,
            delta: StreamDelta::SignatureDelta {
                signature: "part-b".into(),
            },
        }),
        Ok(block_stop(0)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    let sigs: Vec<&str> = evs
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::ReasoningCompleted { signature, .. } => Some(signature.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(sigs, vec!["part-b"]);
}

#[test]
fn signature_kind_header_classifies_narration() {
    assert!(!signature_marks_narration(""));
    assert!(!signature_marks_narration("abc123"));
    assert!(!signature_marks_narration("!!!not-base64!!!"));
    assert!(!signature_marks_narration(&signature_with_kind(
        b"thinking"
    )));
    assert!(signature_marks_narration(&signature_with_kind(
        b"narration"
    )));
}

#[tokio::test]
async fn tool_use_block_assembles_into_tool_call() {
    let tool_start = MessageStreamEvent::ContentBlockStart {
        index: 0,
        content_block: ContentBlock::ToolUse {
            id: "call_xyz".into(),
            name: "do_thing".into(),
            input: serde_json::json!({}),
            // Set: a parser matching only the absent case must fail here.
            caller: None,
            cache_control: Some(xai_grok_sampling_types::messages::CacheControl::ephemeral()),
        },
    };
    let arg_delta_1 = MessageStreamEvent::ContentBlockDelta {
        index: 0,
        delta: StreamDelta::InputJsonDelta {
            partial_json: "{\"x\":".into(),
        },
    };
    let arg_delta_2 = MessageStreamEvent::ContentBlockDelta {
        index: 0,
        delta: StreamDelta::InputJsonDelta {
            partial_json: "1}".into(),
        },
    };
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_start),
        Ok(arg_delta_1),
        Ok(arg_delta_2),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::ToolUse)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    let deltas: Vec<_> = evs
        .iter()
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
        .collect();
    assert_eq!(deltas.len(), 3);
    assert_eq!(nth(&deltas, 0).0, 0);
    assert_eq!(nth(&deltas, 0).1.as_deref(), Some("call_xyz"));
    assert_eq!(nth(&deltas, 0).2.as_deref(), Some("do_thing"));
    assert_eq!(nth(&deltas, 0).3, None);
    assert_eq!(nth(&deltas, 1).3.as_deref(), Some("{\"x\":"));
    assert_eq!(nth(&deltas, 2).3.as_deref(), Some("1}"));

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let calls = response.tool_calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(nth(calls, 0).id.as_ref(), "call_xyz");
            assert_eq!(nth(calls, 0).name, "do_thing");
            assert_eq!(nth(calls, 0).arguments.as_ref(), "{\"x\":1}");
            assert_eq!(response.stop_reason, Some(StopReason::ToolCalls));
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

/// Regression: a stream whose terminal `message_delta` carries `stop_reason: "refusal"` must complete cleanly.
/// Erroring out would discard the already-streamed response.
#[tokio::test]
async fn refusal_stop_reason_completes_stream() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(text_block_start(0)),
        Ok(text_delta(0, "I can't help with that.")),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::Refusal)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    assert!(
        !evs.iter()
            .any(|e| matches!(e, SamplingEvent::Failed { .. })),
        "refusal stream must not yield Failed: {evs:?}"
    );
    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let a = response.assistant().expect("assistant item present");
            assert_eq!(a.content.as_ref(), "I can't help with that.");
            assert_eq!(response.stop_reason, Some(StopReason::ContentFilter));
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

/// A refusal `stop_details.explanation` on the terminal delta must land on the completed `ConversationResponse.stop_message`.
/// The agent loop shows the provider's reason from there; otherwise the turn ends empty and silent.
#[tokio::test]
async fn refusal_stop_message_flows_to_response() {
    let explanation = "This request was blocked by the provider's content policy.";
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(message_delta_refusal_with_explanation(explanation)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(response.stop_reason, Some(StopReason::ContentFilter));
            assert_eq!(
                response.stop_message.as_deref(),
                Some(explanation),
                "provider explanation normalized onto stop_message"
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

/// SM2 (= Q2a split, apex-ayl.49 item 2): `pause_turn` is a typed terminal error, not a Stop.
/// The failure terminates the stream before any outcome / projection / persistence exists (spec L1995).
#[tokio::test]
async fn pause_turn_terminal_fails_with_dedicated_error() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(text_block_start(0)),
        Ok(text_delta(0, "partial answer")),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::PauseTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    match evs.last().unwrap() {
        SamplingEvent::Failed { error, .. } => {
            // The dedicated kind (apex-ayl.49 N1): it must survive the
            // SamplingErrorInfo round-trip typed or the retry classifier
            // treats the terminal as a transient 5xx (SH4 proves it)
            assert_eq!(
                error.kind,
                crate::events::SamplingErrorKind::IncompleteTurn,
                "pause_turn surfaces as the typed incomplete result, got {}",
                error.message
            );
            assert!(
                !error.is_retryable,
                "pause_turn is a deterministic typed terminal, never retryable"
            );
            assert!(
                error.message.contains("pause_turn"),
                "the incomplete result names the pause, got {}",
                error.message
            );
        }
        other => panic!("expected Failed(IncompleteTurn), got {other:?}"),
    }
    assert!(
        !evs.iter()
            .any(|e| matches!(e, SamplingEvent::Completed { .. })),
        "a pause_turn turn must never yield a Completed outcome"
    );
}

/// SM3 (= Q2b split, apex-ayl.49 L4282): an unknown terminal stop_reason is a stream-protocol error.
/// The wire string is named in the message (the DTO `Unknown` catch-all stays; the stream layer types the error).
#[tokio::test]
async fn unknown_stop_reason_terminal_is_stream_protocol_error() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(text_block_start(0)),
        Ok(text_delta(0, "partial answer")),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::Unknown(
            "mystery_reason".to_string(),
        ))),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    assert_failed_stream_error(&evs, "stop_reason_unknown", "mystery_reason");
}

/// A plain `max_tokens` stop with only text completes with `stop_reason=Length` and keeps the partial text.
#[tokio::test]
async fn max_tokens_text_only_completes_with_length_stop() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(text_block_start(0)),
        Ok(text_delta(0, "cut answ")),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::MaxTokens)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(response.stop_reason, Some(StopReason::Length));
            assert_eq!(response.assistant_text(), "cut answ");
        }
        other => panic!("expected Completed(Length), got {other:?}"),
    }
}

/// A max_tokens stop carrying a completed tool_use block keeps `stop_reason=Length`.
/// The ToolCalls override must not mask the truncation: the block's arguments may be a silently-truncated prefix.
#[tokio::test]
async fn max_tokens_with_tool_use_keeps_length_stop() {
    let tool_start = MessageStreamEvent::ContentBlockStart {
        index: 0,
        content_block: ContentBlock::ToolUse {
            id: "call_cut".into(),
            name: "do_thing".into(),
            input: serde_json::json!({}),
            caller: None,
            cache_control: None,
        },
    };
    let arg_delta = MessageStreamEvent::ContentBlockDelta {
        index: 0,
        delta: StreamDelta::InputJsonDelta {
            partial_json: "{\"x\": \"trunc".into(),
        },
    };
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_start),
        Ok(arg_delta),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::MaxTokens)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(response.stop_reason, Some(StopReason::Length));
            assert_eq!(response.tool_calls().len(), 1, "tool call still carried");
        }
        other => panic!("expected Completed(Length), got {other:?}"),
    }
}

/// A tool_use block closed with zero argument deltas collects as an empty-arguments tool call.
/// That is the shape `LengthPolicy::verdict` salvages.
#[tokio::test]
async fn max_tokens_tool_use_without_arg_deltas_collects_empty_arguments() {
    let tool_start = MessageStreamEvent::ContentBlockStart {
        index: 0,
        content_block: ContentBlock::ToolUse {
            id: "call_no_args".into(),
            name: "do_thing".into(),
            input: serde_json::json!({}),
            caller: None,
            cache_control: None,
        },
    };
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_start),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::MaxTokens)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(response.stop_reason, Some(StopReason::Length));
            assert_eq!(response.tool_calls().len(), 1);
            let Some(call) = response.tool_calls().first() else {
                panic!("expected a tool call");
            };
            assert_eq!(call.arguments.as_ref(), "");
        }
        other => panic!("expected Completed(Length), got {other:?}"),
    }
}

/// SM1 (= Q1 re-pin, apex-ayl.49 item 1): `model_context_window_exceeded` maps to the TYPED
/// `ContextWindowExceeded` terminal (distinct from `Length`) and COMPLETES with the partial preserved.
/// Fail-vs-salvage belongs to `drive_l2`; a context-full response is never length-salvaged (it `Pass`es
/// every `LengthPolicy`), so the actor gate and the shell salvage gate both structurally exit.
#[tokio::test]
async fn model_context_window_exceeded_maps_to_typed_terminal() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(text_block_start(0)),
        Ok(text_delta(0, "truncated answ")),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(
            messages::StopReason::ModelContextWindowExceeded,
        )),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(
                response.stop_reason,
                Some(StopReason::ContextWindowExceeded),
                "context-full is a distinct typed terminal, not Length"
            );
            assert_eq!(
                response.raw_stop_reason.as_deref(),
                Some("model_context_window_exceeded"),
                "the verbatim wire string is preserved for consumers"
            );
            assert_eq!(
                response.assistant_text(),
                "truncated answ",
                "partial content must be preserved"
            );
        }
        other => panic!("expected Completed(ContextWindowExceeded), got {other:?}"),
    }
}

/// SM5 (= Q3 inverted, apex-ayl.49 item 3): a refusal terminal carrying completed tool_use blocks
/// KEEPS `ContentFilter` — the tool-use-wins override is removed for refusals. The tools stay on the item
/// (native fields preserved, spec L4271) so the shell reject-before-commit gate can act on them.
/// Provenance: frozen-spec@2cbc222c §6.3 L4271-4286.
#[tokio::test]
async fn refusal_with_completed_tools_keeps_refusal_terminal() {
    let tool_start = MessageStreamEvent::ContentBlockStart {
        index: 0,
        content_block: ContentBlock::ToolUse {
            id: "call_refused".into(),
            name: "do_thing".into(),
            input: serde_json::json!({}),
            caller: None,
            cache_control: None,
        },
    };
    let arg_delta = MessageStreamEvent::ContentBlockDelta {
        index: 0,
        delta: StreamDelta::InputJsonDelta {
            partial_json: "{}".into(),
        },
    };
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_start),
        Ok(arg_delta),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::Refusal)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(
                response.stop_reason,
                Some(StopReason::ContentFilter),
                "a refusal keeps its typed terminal even with completed tools"
            );
            assert_eq!(
                response.tool_calls().len(),
                1,
                "the tool call stays on the item (native fields preserved)"
            );
        }
        other => panic!("expected Completed(ContentFilter), got {other:?}"),
    }
}

/// SM4 (apex-ayl.49 L4282): a terminal delta carrying no stop_reason is a stream-protocol error,
/// not a silent `Completed`. Absent and JSON-null are indistinguishable at the DTO (both collapse to
/// `None`), so this single event shape covers both wire forms; the enforcement is the B5 terminal check.
#[tokio::test]
async fn terminal_stop_reason_absent_is_stream_protocol_error() {
    let terminal_no_stop = MessageStreamEvent::MessageDelta {
        delta: MessageDeltaBody {
            stop_reason: WirePresence::null(),
            stop_sequence: WirePresence::missing(),
            stop_details: WirePresence::missing(),
            container: WirePresence::missing(),
        },
        usage: MessageDeltaUsage {
            output_tokens: 5,
            server_tool_use: Default::default(),
            extra: Default::default(),
            input_tokens: WirePresence::value(10),
            cache_read_input_tokens: WirePresence::missing(),
            cache_creation_input_tokens: WirePresence::missing(),
            output_tokens_details: WirePresence::missing(),
        },
    };
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(text_block_start(0)),
        Ok(text_delta(0, "partial answer")),
        Ok(block_stop(0)),
        Ok(terminal_no_stop),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    assert_failed_stream_error(&evs, "stop_reason_absent", "stop_reason");
}

/// SM6 (apex-ayl.49 item 1): a context-full terminal carrying a completed tool_use block KEEPS
/// `ContextWindowExceeded` — it bypasses the Length-wins arm AND the tool-use-wins override.
#[tokio::test]
async fn context_full_with_completed_tools_keeps_context_full_terminal() {
    let tool_start = MessageStreamEvent::ContentBlockStart {
        index: 0,
        content_block: ContentBlock::ToolUse {
            id: "call_full".into(),
            name: "do_thing".into(),
            input: serde_json::json!({}),
            caller: None,
            cache_control: None,
        },
    };
    let arg_delta = MessageStreamEvent::ContentBlockDelta {
        index: 0,
        delta: StreamDelta::InputJsonDelta {
            partial_json: "{}".into(),
        },
    };
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_start),
        Ok(arg_delta),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(
            messages::StopReason::ModelContextWindowExceeded,
        )),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(
                response.stop_reason,
                Some(StopReason::ContextWindowExceeded),
                "context-full keeps its typed terminal (not Length, not ToolCalls)"
            );
            assert_eq!(
                response.tool_calls().len(),
                1,
                "the tool call stays on the item"
            );
        }
        other => panic!("expected Completed(ContextWindowExceeded), got {other:?}"),
    }
}

/// SM7 (apex-ayl.49 R2 / N-4, spec L1980-1981): a second `message_start` after the terminal delta
/// is a typed terminal grammar error — the duplicate-start guard (it previously clobbered the
/// already-final stop/container state silently).
#[tokio::test]
async fn duplicate_message_start_after_terminal_is_typed_error() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(text_block_start(0)),
        Ok(text_delta(0, "hello")),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        // A second start after the terminal delta: the N-4 / L1980-1981 duplicate-start shape.
        Ok(message_start()),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    assert_failed_stream_error(&evs, "duplicate_message_start", "message_start");
}

/// SM8 (apex-ayl.49 scope option, spec L1976-1978): a `max_tokens` (Length) terminal with EXACTLY ONE
/// open final client `tool_use` block and no block event after the terminal delta COMPLETES with
/// `Length`, carrying the (partial) arguments. Pre-fix this shape hard-failed as `unclosed_blocks`;
/// the partial JSON then flows to the `LengthPolicy` verdict, which makes it non-executing (L2021-2022).
/// Provenance: frozen-spec@2cbc222c §6.3 L1976-1978.
#[tokio::test]
async fn max_tokens_with_open_final_tool_block_completes() {
    let tool_start = MessageStreamEvent::ContentBlockStart {
        index: 0,
        content_block: ContentBlock::ToolUse {
            id: "call_open".into(),
            name: "do_thing".into(),
            input: serde_json::json!({}),
            caller: None,
            cache_control: None,
        },
    };
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_start),
        Ok(input_delta(0, r#"{"x": "trunc"#)),
        Ok(message_delta_with_stop(messages::StopReason::MaxTokens)),
        // NO content_block_stop for index 0 — the block is left open at the terminal.
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(
                response.stop_reason,
                Some(StopReason::Length),
                "the pinned exception shape completes as Length"
            );
            assert_eq!(
                response.tool_calls().len(),
                1,
                "the open tool block is carried"
            );
            assert_eq!(
                response.tool_calls()[0].arguments.as_ref(),
                r#"{"x": "trunc"#,
                "the partial arguments are carried (the LengthPolicy verdict decides non-executing)"
            );
        }
        other => panic!("expected Completed(Length), got {other:?}"),
    }
}

/// SM8b (apex-ayl.49 m-3 guard pin, green-by-construction — NOT in the RED set): the carve-out requires
/// EXACTLY ONE open block. Two overlapping open tool_use blocks at a `max_tokens` terminal still hard-fail
/// as `unclosed_blocks` (the accumulator tolerates overlapping opens, so the carve-out must not swallow them).
#[tokio::test]
async fn carve_out_rejects_overlapping_open_blocks() {
    let tool0 = MessageStreamEvent::ContentBlockStart {
        index: 0,
        content_block: ContentBlock::ToolUse {
            id: "call_a".into(),
            name: "do_thing".into(),
            input: serde_json::json!({}),
            caller: None,
            cache_control: None,
        },
    };
    let tool1 = MessageStreamEvent::ContentBlockStart {
        index: 1,
        content_block: ContentBlock::ToolUse {
            id: "call_b".into(),
            name: "do_thing".into(),
            input: serde_json::json!({}),
            caller: None,
            cache_control: None,
        },
    };
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool0),
        Ok(input_delta(0, "{\"a\": \"part")),
        Ok(tool1),
        Ok(input_delta(1, "{\"b\": \"part")),
        Ok(message_delta_with_stop(messages::StopReason::MaxTokens)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    assert_failed_stream_error(&evs, "unclosed_blocks", "open indices");
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/tests/stream_invariants.rs :: error_event_propagates_typed (re-expressed; grok surfaces the in-stream `error` event as a `Failed` terminal — already satisfied pre-MW-3, so this is the pinning re-expression, HI-C5-006)
#[tokio::test]
async fn server_error_event_yields_failed_500() {
    let err_event = MessageStreamEvent::Error {
        error: StreamError {
            r#type: "overloaded_error".into(),
            message: "rate limit hit".into(),
        },
    };
    let raw = stream::iter(vec![Ok(message_start()), Ok(err_event)]).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Failed { error, .. } => {
            assert_eq!(error.kind, crate::events::SamplingErrorKind::Api);
            assert_eq!(error.status_code, Some(500));
            assert!(error.message.contains("overloaded_error"));
            // Messages error events have no code slot; a code appearing here would make typed events eligible for a destructive image strip
            assert_eq!(error.error_code, None);
        }
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[tokio::test]
async fn mid_stream_transport_error_yields_failed() {
    let raw = stream::iter(vec![
        Ok(message_start()),
        Err(SamplingError::EventStreamError("conn reset".into())),
    ])
    .boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    assert!(
        evs.iter()
            .any(|e| matches!(e, SamplingEvent::Failed { .. }))
    );
    assert!(
        !evs.iter()
            .any(|e| matches!(e, SamplingEvent::Completed { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn idle_timeout_when_stream_stalls() {
    let raw = stream::iter(vec![Ok(message_start())])
        .chain(stream::pending())
        .boxed();
    let evs = collect(stream_messages(
        raw,
        None,
        rid(),
        Duration::from_millis(100),
    ))
    .await;

    match evs.last().unwrap() {
        SamplingEvent::Failed { error, .. } => {
            assert_eq!(error.kind, crate::events::SamplingErrorKind::IdleTimeout);
        }
        other => panic!("expected Failed(IdleTimeout), got {other:?}"),
    }
}

#[tokio::test]
async fn model_metadata_yielded_after_stream_started() {
    let raw = stream::iter(vec![Ok(MessageStreamEvent::MessageStop)]).boxed();
    let metadata = ResponseModelMetadata {
        context_window: Some(200_000),
        ..Default::default()
    };
    let evs = collect(stream_messages(
        raw,
        Some(metadata),
        rid(),
        Duration::from_secs(60),
    ))
    .await;

    assert!(matches!(nth(&evs, 0), SamplingEvent::StreamStarted { .. }));
    assert!(matches!(nth(&evs, 1), SamplingEvent::ModelMetadata { .. }));
}

#[test]
fn meaningful_content_classifier_treats_ping_as_keepalive() {
    assert!(!messages_event_has_meaningful_content(
        &MessageStreamEvent::Ping
    ));
    assert!(messages_event_has_meaningful_content(
        &MessageStreamEvent::MessageStop
    ));
}

// ── Token usage: Anthropic Messages API cache-bucket accounting ────────────

fn message_start_with_cache(
    input: u32,
    cache_read: u32,
    cache_creation: u32,
) -> MessageStreamEvent {
    MessageStreamEvent::MessageStart {
        message: MessagesResponse {
            id: "msg_cache".into(),
            r#type: "message".into(),
            role: "assistant".into(),
            content: vec![],
            model: "messages-compatible-model".into(),
            stop_reason: WirePresence::null(),
            stop_sequence: WirePresence::missing(),
            usage: MessagesUsage {
                input_tokens: input,
                output_tokens: 0,
                server_tool_use: Default::default(),
                extra: Default::default(),
                cache_creation_input_tokens: WirePresence::value(cache_creation),
                cache_read_input_tokens: WirePresence::value(cache_read),
                output_tokens_details: WirePresence::missing(),
                cache_creation: WirePresence::missing(),
            },
            container: WirePresence::missing(),
            stop_details: WirePresence::missing(),
        },
    }
}

fn message_delta_with_cache(
    output: u32,
    input: WirePresence<u32>,
    cache_read: WirePresence<u32>,
    cache_creation: WirePresence<u32>,
) -> MessageStreamEvent {
    MessageStreamEvent::MessageDelta {
        delta: MessageDeltaBody {
            stop_reason: WirePresence::value(messages::StopReason::EndTurn),
            stop_sequence: WirePresence::missing(),
            stop_details: WirePresence::missing(),
            container: WirePresence::missing(),
        },
        usage: MessageDeltaUsage {
            output_tokens: output,
            server_tool_use: Default::default(),
            extra: Default::default(),
            input_tokens: input,
            cache_read_input_tokens: cache_read,
            cache_creation_input_tokens: cache_creation,
            output_tokens_details: WirePresence::missing(),
        },
    }
}

/// Drive a minimal stream with the supplied usage events and pluck the `TokenUsage` out of the terminal `Completed` event.
async fn usage_from_stream(events: Vec<MessageStreamEvent>) -> TokenUsage {
    let raw = stream::iter(
        events
            .into_iter()
            .map(Ok::<_, SamplingError>)
            .collect::<Vec<_>>(),
    )
    .boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    match evs.last().expect("at least one event") {
        SamplingEvent::Completed { response, .. } => response
            .usage
            .clone()
            .expect("usage should be emitted when prompt or output tokens > 0"),
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[tokio::test]
async fn prompt_tokens_sums_all_three_anthropic_buckets() {
    // cached_prompt_tokens counts cache_read only (writes aren't a hit)
    let usage = usage_from_stream(vec![
        message_start_with_cache(100, 5000, 200),
        text_block_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        message_delta_with_cache(
            7,
            WirePresence::missing(),
            WirePresence::missing(),
            WirePresence::missing(),
        ),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    assert_eq!(usage.prompt_tokens, 100 + 5000 + 200);
    assert_eq!(usage.cached_prompt_tokens, 5000);
    assert_eq!(usage.cache_creation_prompt_tokens, 200);
    assert_eq!(usage.completion_tokens, 7);
    assert_eq!(usage.total_tokens, 100 + 5000 + 200 + 7);
}

#[tokio::test]
async fn message_delta_cache_fields_override_message_start() {
    // Providers can report zero cache at message_start and emit the real values on the final delta; honor the delta when present
    let usage = usage_from_stream(vec![
        message_start_with_cache(10, 0, 0),
        message_delta_with_cache(
            4,
            WirePresence::value(10),
            WirePresence::value(900),
            WirePresence::value(50),
        ),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    assert_eq!(usage.prompt_tokens, 10 + 900 + 50);
    assert_eq!(usage.cached_prompt_tokens, 900);
    assert_eq!(usage.cache_creation_prompt_tokens, 50);
    assert_eq!(usage.completion_tokens, 4);
}

#[tokio::test]
async fn pure_cache_hit_with_zero_uncached_still_emits_usage() {
    // 100% cache hit: Anthropic Messages API reports input_tokens=0 with cache_read>0.
    // Usage must still be emitted so callers see the cached cost
    let usage = usage_from_stream(vec![
        message_start_with_cache(0, 2500, 0),
        message_delta_with_cache(
            1,
            WirePresence::missing(),
            WirePresence::missing(),
            WirePresence::missing(),
        ),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    assert_eq!(usage.prompt_tokens, 2500);
    assert_eq!(usage.cached_prompt_tokens, 2500);
    assert_eq!(usage.total_tokens, 2501);
}

// ── MW-2 R4 — thinking tokens → TokenUsage.reasoning_tokens ───────────────

fn message_start_with_thinking(input: u32, thinking_tokens: u32) -> MessageStreamEvent {
    MessageStreamEvent::MessageStart {
        message: MessagesResponse {
            id: "msg_r4".into(),
            r#type: "message".into(),
            role: "assistant".into(),
            content: vec![],
            model: "messages-compatible-model".into(),
            stop_reason: WirePresence::null(),
            stop_sequence: WirePresence::missing(),
            usage: MessagesUsage {
                input_tokens: input,
                output_tokens: 0,
                server_tool_use: Default::default(),
                extra: Default::default(),
                cache_creation_input_tokens: WirePresence::missing(),
                cache_read_input_tokens: WirePresence::missing(),
                output_tokens_details: WirePresence::value(OutputTokensDetails {
                    thinking_tokens: WirePresence::value(thinking_tokens),
                }),
                cache_creation: WirePresence::missing(),
            },
            container: WirePresence::missing(),
            stop_details: WirePresence::missing(),
        },
    }
}

fn message_delta_with_thinking(
    output: u32,
    output_tokens_details: WirePresence<OutputTokensDetails>,
) -> MessageStreamEvent {
    MessageStreamEvent::MessageDelta {
        delta: MessageDeltaBody {
            stop_reason: WirePresence::value(messages::StopReason::EndTurn),
            stop_sequence: WirePresence::missing(),
            stop_details: WirePresence::missing(),
            container: WirePresence::missing(),
        },
        usage: MessageDeltaUsage {
            output_tokens: output,
            server_tool_use: Default::default(),
            extra: Default::default(),
            input_tokens: WirePresence::missing(),
            cache_read_input_tokens: WirePresence::missing(),
            cache_creation_input_tokens: WirePresence::missing(),
            output_tokens_details,
        },
    }
}

/// Fresh-written: R4 mapping (spec R4 pre-resolved plumbing). The responses wire already
/// maps its `output_tokens_details.reasoning_tokens` into `TokenUsage.reasoning_tokens`
/// (stream/responses.rs:635); the messages route must map `thinking_tokens` the same way
/// instead of hardcoding 0. Field per wirejig/refs/anthropic@d3d5028 messages.ts:2423.
#[tokio::test]
async fn thinking_tokens_from_message_start_map_to_reasoning_tokens() {
    let usage = usage_from_stream(vec![
        message_start_with_thinking(10, 25),
        text_block_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        // No detail object on the delta: the message_start value is preserved,
        // matching the existing cache-bucket preserve pattern.
        message_delta_with_cache(
            7,
            WirePresence::missing(),
            WirePresence::missing(),
            WirePresence::missing(),
        ),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    assert_eq!(usage.reasoning_tokens, 25);
    assert_eq!(usage.completion_tokens, 7);
}

/// Fresh-written: a `message_delta` carrying its own `output_tokens_details`
/// overrides the `message_start` value (same preserve/override pattern as the
/// existing cache buckets).
#[tokio::test]
async fn thinking_tokens_delta_overrides_message_start() {
    let usage = usage_from_stream(vec![
        message_start_with_thinking(10, 25),
        text_block_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        message_delta_with_thinking(
            7,
            WirePresence::value(OutputTokensDetails {
                thinking_tokens: xai_grok_sampling_types::presence::WirePresence::value(40),
            }),
        ),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    assert_eq!(usage.reasoning_tokens, 40);
    assert_eq!(usage.completion_tokens, 7);
}

/// Fresh-written: when neither event carries the detail object, reasoning tokens
/// stay 0 (the pre-R4 value) — absence must not fail the stream nor fabricate.
#[tokio::test]
async fn missing_thinking_details_keep_reasoning_tokens_zero() {
    let usage = usage_from_stream(vec![
        message_start_with_cache(10, 0, 0),
        text_block_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        message_delta_with_cache(
            7,
            WirePresence::missing(),
            WirePresence::missing(),
            WirePresence::missing(),
        ),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    assert_eq!(usage.reasoning_tokens, 0);
}

// ── MW-3 R2 — stream invariants (transform level; xli suite re-expression) ──

fn thinking_block_start(index: u32) -> MessageStreamEvent {
    MessageStreamEvent::ContentBlockStart {
        index,
        content_block: ContentBlock::Thinking {
            thinking: String::new(),
            signature: String::new(),
        },
    }
}

fn thinking_delta(index: u32, thinking: &str) -> MessageStreamEvent {
    MessageStreamEvent::ContentBlockDelta {
        index,
        delta: StreamDelta::ThinkingDelta {
            thinking: thinking.into(),
            estimated_tokens: WirePresence::missing(),
        },
    }
}

fn signature_delta(index: u32, signature: &str) -> MessageStreamEvent {
    MessageStreamEvent::ContentBlockDelta {
        index,
        delta: StreamDelta::SignatureDelta {
            signature: signature.into(),
        },
    }
}

fn tool_use_start(index: u32, id: &str, name: &str) -> MessageStreamEvent {
    MessageStreamEvent::ContentBlockStart {
        index,
        content_block: ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input: serde_json::json!({}),
            caller: None,
            cache_control: None,
        },
    }
}

fn input_delta(index: u32, partial_json: &str) -> MessageStreamEvent {
    MessageStreamEvent::ContentBlockDelta {
        index,
        delta: StreamDelta::InputJsonDelta {
            partial_json: partial_json.into(),
        },
    }
}

/// Assert the terminal is a `Failed` stream error of `error_type` whose
/// message contains `phrase`; returns the error info for extra assertions.
fn assert_failed_stream_error(evs: &[SamplingEvent], error_type: &str, phrase: &str) {
    match evs.last().unwrap() {
        SamplingEvent::Failed { error, .. } => {
            assert_eq!(
                error.kind,
                crate::events::SamplingErrorKind::Api,
                "stream errors surface as the Api kind, got {}",
                error.message
            );
            assert!(
                error.is_retryable,
                "stream errors keep the actor retry path"
            );
            assert!(
                error
                    .message
                    .contains(&format!("stream error ({error_type})")),
                "expected error_type {error_type}, got {}",
                error.message
            );
            assert!(
                error.message.contains(phrase),
                "expected {phrase:?} in {}",
                error.message
            );
        }
        other => panic!("expected Failed({error_type}), got {other:?}"),
    }
}

/// D3 phantom-open (spec G3 ruling, binding): an unknown-kind
/// `content_block_start` opens a swallowed phantom block — the index is
/// recorded, its deltas are swallowed, and its stop is a no-op, so a
/// forward-compat stream COMPLETES instead of hitting the fatal
/// unopened-index classes. Green-from-start pin: this held pre-guard (the
/// transform ignored unknown starts) and must hold with the guard in place.
///
/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/client.rs :: decode_messages_sse_frame_skips_unknown_content_block_kinds (re-expressed, transform half; the serde half mapping the unknown kind to the phantom variant is the sampling-types R1 test unknown_content_block_kind_opens_phantom_block; grok deviates from HY's Ping mapping per the D3 ruling)
#[tokio::test]
async fn unknown_typed_block_stream_fails_without_phantom_success() {
    let phantom_start = MessageStreamEvent::ContentBlockStart {
        index: 1,
        content_block: ContentBlock::Unknown {
            kind: "brand_new_block".into(),
        },
    };
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(text_block_start(0)),
        Ok(text_delta(0, "real")),
        Ok(block_stop(0)),
        Ok(phantom_start),
        Ok(text_delta(1, "phantom")),
        Ok(block_stop(1)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let evs = collect(stream_messages(
        stream::iter(events).boxed(),
        None,
        rid(),
        Duration::from_secs(60),
    ))
    .await;
    let failures: Vec<_> = evs
        .iter()
        .filter_map(|event| match event {
            SamplingEvent::Failed { error, .. } => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0].kind,
        crate::events::SamplingErrorKind::Serialization
    );
    assert!(!failures[0].is_retryable && failures[0].message.contains("brand_new_block"));
    assert!(
        !evs.iter()
            .any(|event| matches!(event, SamplingEvent::Completed { .. }))
    );
    let known = vec![
        Ok(message_start()),
        Ok(text_block_start(0)),
        Ok(text_delta(0, "real")),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let evs = collect(stream_messages(
        stream::iter(known).boxed(),
        None,
        rid(),
        Duration::from_secs(60),
    ))
    .await;
    assert!(
        matches!(evs.last(), Some(SamplingEvent::Completed { response, .. })
        if response.assistant().map(|item| item.content.as_ref()) == Some("real"))
    );
}

/// A delta on an index that never received a start is true wire corruption:
/// FATAL (xli `DeltaForUnopenedIndex`). RED pre-guard: the transform silently
/// dropped such deltas and completed.
///
/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/tests/stream_invariants.rs :: accumulator_delta_for_unopened_index_is_fatal (re-expressed on the grok transform, HI-C5-002)
#[tokio::test]
async fn never_started_index_delta_fails_unopened() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> =
        vec![Ok(message_start()), Ok(text_delta(0, "hi"))];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    assert_failed_stream_error(
        &evs,
        "unopened_index",
        "content_block_delta for unopened index 0",
    );
    assert!(
        !evs.iter()
            .any(|e| matches!(e, SamplingEvent::Completed { .. }))
    );
}

/// A stop on an index that never received a start is true wire corruption:
/// FATAL (xli `StopForUnknownIndex`). RED pre-guard: the transform silently
/// ignored such stops and completed.
///
/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/tests/stream_invariants.rs :: accumulator_stop_for_unknown_index_is_fatal (re-expressed on the grok transform, HI-C5-001)
#[tokio::test]
async fn never_started_index_stop_fails_unopened() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> =
        vec![Ok(message_start()), Ok(block_stop(0))];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    assert_failed_stream_error(
        &evs,
        "unopened_index",
        "content_block_stop for unknown index 0",
    );
    assert!(
        !evs.iter()
            .any(|e| matches!(e, SamplingEvent::Completed { .. }))
    );
}

/// A `content_block_start` for an index that already holds an open block is
/// the NEW `DuplicateToolCallIndex` recoverable violation (R7 row 18; xli
/// overwrites silently, grok warns and keeps the FIRST block).
///
/// Fresh-written: spec R2 note + R7 row-18 duplicate-index subcase (no xli home)
#[tokio::test]
async fn duplicate_open_index_warns_and_keeps_first_block() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_use_start(0, "call_first", "first_tool")),
        Ok(tool_use_start(0, "call_second", "second_tool")),
        Ok(input_delta(0, r#"{"k":1}"#)),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::ToolUse)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    let id_deltas: Vec<Option<String>> = evs
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::ToolCallDelta { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        id_deltas.iter().filter(|id| id.is_some()).count(),
        1,
        "the duplicate start must not re-emit a tool call id"
    );
    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let calls = response.tool_calls();
            assert_eq!(calls.len(), 1, "the first block wins; no second call");
            assert_eq!(calls[0].id.as_ref(), "call_first");
            assert_eq!(calls[0].name, "first_tool");
            assert_eq!(calls[0].arguments.as_ref(), r#"{"k":1}"#);
        }
        other => panic!("expected Completed (recoverable duplicate), got {other:?}"),
    }
}

/// Usage counters are monotonic across `message_start` → `message_delta`; a
/// regressed counter is skipped (previous kept) — recoverable, never fatal
/// (xli `UsageMonotonicityViolation`, R-risk-4 live audit pending at A6).
/// RED pre-guard: the transform overwrote unconditionally.
///
/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/tests/stream_invariants.rs :: accumulator_usage_non_monotonic_clamps (re-expressed on the grok transform, HI-C1-012; grok skips the regressed FIELD, xli drops the whole snapshot — documented divergence)
#[tokio::test]
async fn usage_non_monotonic_deltas_keep_previous_values() {
    let usage = usage_from_stream(vec![
        message_start_with_cache(100, 0, 0),
        text_block_start(0),
        text_delta(0, "ok"),
        block_stop(0),
        // input regresses 100 -> 90 (skipped); output 0 -> 30 (applied)
        message_delta_with_cache(
            30,
            WirePresence::value(90),
            WirePresence::missing(),
            WirePresence::missing(),
        ),
        // output regresses 30 -> 20 (skipped); input 100 -> 110 (applied)
        message_delta_with_cache(
            20,
            WirePresence::value(110),
            WirePresence::missing(),
            WirePresence::missing(),
        ),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    assert_eq!(
        usage.completion_tokens, 30,
        "regressed output must be skipped"
    );
    assert_eq!(usage.prompt_tokens, 110, "monotonic input must still apply");
}

/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/tests/stream_invariants.rs :: ping_event_is_noop (re-expressed on the grok transform, HI-C5-005: pings are liveness-only and never touch accumulation)
#[tokio::test]
async fn ping_events_are_liveness_noop() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(MessageStreamEvent::Ping),
        Ok(text_block_start(0)),
        Ok(MessageStreamEvent::Ping),
        Ok(text_delta(0, "hi")),
        Ok(MessageStreamEvent::Ping),
        Ok(block_stop(0)),
        Ok(MessageStreamEvent::Ping),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::Ping),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(response.assistant().map(|a| a.content.as_ref()), Some("hi"));
        }
        other => panic!("expected Completed (pings are no-ops), got {other:?}"),
    }
}

/// A `signature_delta` that arrives before any thinking text is
/// recoverable (xli `SignatureBeforeThinking`): the stream continues and the
/// signature still lands. (xli asserts the log line; grok asserts the
/// non-fatal continuation — the is_fatal=false classification is pinned in
/// the guard module's unit suite.)
///
/// Provenance: xli@3d4a08271e + audited-ledger xli@6d3784158c — codex-rs/provider-anthropic/tests/stream_invariants.rs :: signature_before_thinking_warns (re-expressed on the grok transform, HI-C5-004)
#[tokio::test]
async fn signature_before_thinking_keeps_stream_alive() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(thinking_block_start(0)),
        Ok(signature_delta(0, "sig-early")),
        Ok(thinking_delta(0, "why")),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let r = response
                .reasoning_items()
                .next()
                .expect("reasoning preserved");
            assert_eq!(r.encrypted_content.as_deref(), Some("sig-early"));
        }
        other => panic!("expected Completed (recoverable), got {other:?}"),
    }
}

/// Repeated signature deltas remain recoverable and keep the last opaque token.
#[tokio::test]
async fn duplicate_signature_delta_keeps_last_signature() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(thinking_block_start(0)),
        Ok(thinking_delta(0, "why")),
        Ok(signature_delta(0, "sig-1")),
        Ok(signature_delta(0, "sig-2")),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    let sigs: Vec<&str> = evs
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::ReasoningCompleted { signature, .. } => Some(signature.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(sigs, vec!["sig-2"], "the last signature delta wins");
    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let r = response
                .reasoning_items()
                .next()
                .expect("reasoning preserved");
            assert_eq!(r.encrypted_content.as_deref(), Some("sig-2"));
        }
        other => panic!("expected Completed (recoverable), got {other:?}"),
    }
}

// ── MW-3 R3 — truncation / unclosed-block failures ─────────────────────────

/// R3: the stream ends (raw `None`) without a `message_stop` →
/// `Failed(stream_truncated)`, the "without done" shape. RED pre-MW-3:
/// silent `Completed` (spec G6: NEW hard failure, live-verified at A6).
///
/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/pi_messages.rs :: stream_fails_truncated_and_unended_blocks (re-expressed, "without done" half, audit row 15)
#[tokio::test]
async fn stream_ends_without_done_fails_truncated() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(text_block_start(0)),
        Ok(text_delta(0, "hi")),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        // no MessageStop: the raw stream ends
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    assert_failed_stream_error(&evs, "stream_truncated", "without done");
}

/// R3: `message_stop` while any block is still open →
/// `Failed(unclosed_blocks)`, the "before all blocks ended" shape
/// (xli eq-11/eq-19 shape). RED pre-MW-3: silent `Completed`.
///
/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/pi_messages.rs :: stream_fails_truncated_and_unended_blocks (re-expressed, "before all blocks ended" half, audit row 15; fixture shape xli codex-api/tests/fixtures/stream_equiv/eq-11-tool-no-stop)
#[tokio::test]
async fn message_stop_with_open_blocks_fails_unclosed() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(text_block_start(0)),
        Ok(text_delta(0, "hi")),
        // block 0 never stops
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    assert_failed_stream_error(&evs, "unclosed_blocks", "before all blocks ended");
}

/// R3: a tool call whose accumulated arguments are non-empty and not valid
/// JSON at a completed (non-Length) terminal → `Failed(invalid_tool_args)`
/// (the eq-10 `tool_args_state` class). RED pre-MW-3: `Completed` with the
/// garbage args. Scoped out: `Length` terminals keep the 09-09 proven
/// salvage surface (`max_tokens_with_tool_use_keeps_length_stop`).
///
/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/pi_messages.rs :: stream_fails_truncated_and_unended_blocks (re-expressed, tool-args class; fixture shape xli codex-api/tests/fixtures/stream_equiv/eq-10-tool-truncated-invalid-json)
#[tokio::test]
async fn tool_args_invalid_json_fails() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_use_start(0, "call_x", "do_thing")),
        Ok(input_delta(0, r#"{"a":"#)),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::ToolUse)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    assert_failed_stream_error(&evs, "invalid_tool_args", "not valid JSON");
}

/// G5: the proven zero-args `""` finalization is EXCLUDED from the
/// invalid_tool_args class — an empty-arguments tool call at a completed
/// terminal still completes. Green-from-start pin.
///
/// Fresh-written: spec G5 ruling (`""` kept; xref the 09-09 pin max_tokens_tool_use_without_arg_deltas_collects_empty_arguments, which covers the Length terminal)
#[tokio::test]
async fn zero_arg_tool_call_empty_string_is_not_invalid() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_use_start(0, "call_e", "do_thing")),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let calls = response.tool_calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(
                calls[0].arguments.as_ref(),
                "",
                "the proven zero-args shape must not trip invalid_tool_args"
            );
        }
        other => panic!("expected Completed (empty args excluded), got {other:?}"),
    }
}

/// R6 (row 16): tool-call ORDER is pinned to wire arrival order on the
/// Anthropic messages wire — both the streaming `ToolCallDelta` id
/// emissions and the final `tool_calls` list. The transform does NOT
/// sort by content index: HY's index sort is a Pi-wire artifact (Pi
/// blocks may open out of order); on the Anthropic wire index order IS
/// arrival order, so arrival order is the pinned behavior
/// (DECISION-1: keep wire-index/arrival order, reject the Pi-wire
/// specific sort).
///
/// Zero-args half (G5): a `tool_use` block with no input deltas
/// finalizes with the proven `""` arguments at a completed terminal.
/// (The Length-terminal half is pinned by
/// `max_tokens_tool_use_without_arg_deltas_collects_empty_arguments`.)
/// Green-from-start pin — re-expresses no HY/xli source.
///
/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/pi_messages.rs:1232 :: stream_emits_toolcall_start_for_zero_args_and_sorts_tool_calls (pinning; DECISION-1 — the HY index-sort assertion is deliberately not adopted: Pi-wire-specific, out-of-order block opens do not occur on the Anthropic wire)
#[tokio::test]
async fn tool_call_order_follows_wire_arrival_and_zero_args_complete() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        // Tool A: two argument deltas (split so neither raw literal ends
        // in a quote, which would merge with the `r#"` closer)
        Ok(tool_use_start(0, "call_a", "tool_a")),
        Ok(input_delta(0, r#"{"a":"1"#)),
        Ok(input_delta(0, r#""}"#)),
        Ok(block_stop(0)),
        // Tool B: zero arguments (no input deltas)
        Ok(tool_use_start(1, "call_b", "tool_b")),
        Ok(block_stop(1)),
        Ok(message_delta_with_stop(messages::StopReason::ToolUse)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    // Streaming side: ToolCallDelta id emissions in arrival order.
    let id_emissions: Vec<&str> = evs
        .iter()
        .filter_map(|ev| match ev {
            SamplingEvent::ToolCallDelta { id: Some(id), .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        id_emissions,
        vec!["call_a", "call_b"],
        "ToolCallDelta id emissions must follow wire arrival order"
    );

    // Terminal side: final tool_calls in the same arrival order (no
    // index sort), and the zero-args tool keeps the proven `""`.
    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let calls = response.tool_calls();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].id.as_ref(), "call_a");
            assert_eq!(calls[0].name, "tool_a");
            assert_eq!(calls[0].arguments.as_ref(), r#"{"a":"1"}"#);
            assert_eq!(calls[1].id.as_ref(), "call_b");
            assert_eq!(calls[1].name, "tool_b");
            assert_eq!(
                calls[1].arguments.as_ref(),
                "",
                "zero-args tool at a completed terminal keeps the proven empty shape (G5)"
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

/// A `tool_use` start carrying a non-empty `input` object (the wire's
/// authoritative payload).
fn tool_use_start_with_input(
    index: u32,
    id: &str,
    name: &str,
    input: serde_json::Value,
) -> MessageStreamEvent {
    MessageStreamEvent::ContentBlockStart {
        index,
        content_block: ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input,
            caller: None,
            cache_control: None,
        },
    }
}

/// R7 (row 17): the wire's authoritative tool-call payload — the
/// `tool_use` block's own non-empty `input` object — WINS over
/// accumulated argument deltas at the block's stop. The normal wire
/// shape is `input: {}` at start with the arguments arriving via
/// `input_json_delta` (all R4 fixtures); a NON-EMPTY start `input` is
/// the anomalous authoritative shape this pins. The "rejects text
/// rewrite" half of HY row 17 has no Anthropic-wire analogue: the
/// messages wire carries no full-content echo at block stop
/// (`content_block_stop` is index-only), so there is no rewrite channel
/// to reject — documented no-analogue, not a skipped requirement.
///
/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/pi_messages.rs:1292 :: stream_accepts_authoritative_tool_arguments_and_rejects_text_rewrite (re-expressed; the text-rewrite half has no messages-wire channel)
#[tokio::test]
async fn authoritative_tool_use_input_wins_over_arg_deltas() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_use_start_with_input(
            0,
            "call_c",
            "tool",
            serde_json::json!({"x": 2}),
        )),
        Ok(input_delta(0, r#"{"x":1"#)),
        Ok(input_delta(0, r#"}"#)),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::ToolUse)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let calls = response.tool_calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(
                calls[0].arguments.as_ref(),
                r#"{"x":2}"#,
                "the block's own non-empty input object must win over the accumulated deltas"
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

/// R8 (row 18 subcase): an unknown delta subtype inside an OPEN tool
/// block. R1 (D2) maps an unknown `content_block_delta` subtype to
/// `Ping` at the serde parse site (pinned by
/// sampling-types `unknown_delta_subtype_maps_to_ping`), so the
/// transform only ever observes a `Ping` here — it must be swallowed
/// (liveness no-op, never fatal) and the tool call must still complete
/// with its accumulated arguments. Together the serde pin and this
/// transform pin cover the row-18 subcase end to end.
///
/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/pi_messages.rs:1358 :: stream_rejects_duplicate_wrong_type_unknown_and_non_object_tool_args (re-expressed; grok classifies the unknown subtype as a swallowed Ping per R1 instead of a rejection — documented divergence, the Pi wire has no unknown-subtype shape because its delta enum is closed)
#[tokio::test]
async fn ping_inside_open_tool_block_is_swallowed_and_tool_completes() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_use_start(0, "call_p", "tool_p")),
        Ok(input_delta(0, r#"{"k":"#)),
        Ok(MessageStreamEvent::Ping),
        Ok(input_delta(0, r#"1}"#)),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::ToolUse)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let calls = response.tool_calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(
                calls[0].arguments.as_ref(),
                r#"{"k":1}"#,
                "a swallowed mid-tool ping must not perturb the argument accumulation"
            );
        }
        other => panic!("expected Completed (unknown delta subtype swallowed), got {other:?}"),
    }
}

/// R8 (row 18 subcase): NON-OBJECT tool arguments. A final arguments
/// string that is valid JSON but not an object (here a JSON array) is
/// RETAINED VERBATIM at a completed terminal — the R3
/// `invalid_tool_args` class (row 18 subcase "invalid args") only
/// fires for non-JSON garbage, pinned by `tool_args_invalid_json_fails`.
/// Divergence from HY: the Pi wire rejects non-object arguments
/// ("is not an object"); the messages wire carries arguments as an
/// opaque string and the agent loop's tool dispatch owns the object
/// shape check, so grok retains verbatim.
///
/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/pi_messages.rs:1358 :: stream_rejects_duplicate_wrong_type_unknown_and_non_object_tool_args (re-expressed; the non-object subcase re-classified from rejection to verbatim retention — documented divergence)
#[tokio::test]
async fn valid_json_non_object_tool_args_retained_verbatim() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_use_start(0, "call_n", "tool_n")),
        Ok(input_delta(0, r#"["a", "#)),
        Ok(input_delta(0, r#""b"]"#)),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::ToolUse)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let calls = response.tool_calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(
                calls[0].arguments.as_ref(),
                r#"["a", "b"]"#,
                "valid-JSON non-object args are retained verbatim (object shape is the tool dispatcher's check)"
            );
        }
        other => panic!("expected Completed (non-object JSON retained), got {other:?}"),
    }
}

/// R8 (row 19): AUDITED + PINNED idle-timeout terminal. A stream that
/// delivers NO events at all (pure pending) must fail terminally with
/// the idle-timeout error class once the per-attempt idle deadline
/// elapses.
///
/// Audit (spec R8 STOP condition — no divergence found):
/// - Transform: pending `next()` past the deadline yields
///   `Failed(SamplingErrorInfo::from(&SamplingError::IdleTimeout))` —
///   terminal, no recovery (stream/messages.rs idle paths).
/// - Actor contract: `IdleTimeout` is `is_retryable() == false`
///   (sampling-types error.rs:424, "replaying the same request would
///   likely stall again") and the actor classifies it Fatal (pinned by
///   `classify_idle_timeout_is_fatal` in retry.rs) — EXACT PARITY with
///   HY, whose retry.rs module doc lists IdleTimeout as
///   "model stuck, retry would stall again" and whose
///   `classify_idle_timeout_is_fatal` test asserts `RetryDecision::Fatal`.
///
/// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/pi_messages.rs:1442 :: stream_fails_idle_timeout (pinning re-expression over the audited worktree behavior; no behavior change)
#[tokio::test(start_paused = true)]
async fn pending_stream_fails_idle_timeout_terminal() {
    let raw = stream::pending::<Result<MessageStreamEvent, SamplingError>>().boxed();
    let evs = collect(stream_messages(
        raw,
        None,
        rid(),
        Duration::from_millis(100),
    ))
    .await;

    match evs.last().unwrap() {
        SamplingEvent::Failed { error, .. } => {
            assert_eq!(error.kind, crate::events::SamplingErrorKind::IdleTimeout);
            // Actor contract (parity-pinned): the idle-timeout class is
            // NOT retryable and the actor treats it as Fatal.
            assert!(!SamplingError::IdleTimeout { elapsed_secs: 100 }.is_retryable());
        }
        other => panic!("expected Failed(IdleTimeout) on a fully-pending stream, got {other:?}"),
    }
}

// ========================================================================
// 46c WIREPRESENCE-1 (GAP-SA-1): accumulator-level goldens G16-G25
// (46c sub-SDD §6; spec A0 L105/L107/L110 + L4254-4260).
// ========================================================================

#[tokio::test]
async fn stop_details_start_value_delta_missing_replaces_to_missing() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start_with_stop_details(WirePresence::value(
            refusal_stop_details("start-blocked"),
        ))),
        Ok(message_delta_with_stop_details(WirePresence::missing())),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(response.stop_reason, Some(StopReason::Stop));
            assert_eq!(
                response.stop_message.as_deref(),
                None,
                "L110 Q9: a MISSING terminal-delta stop_details yields a missing completed field — the start value is NOT retained (terminal replacement, not overlay)"
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[tokio::test]
async fn stop_details_start_value_delta_null_replaces_to_null() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start_with_stop_details(WirePresence::value(
            refusal_stop_details("start-blocked"),
        ))),
        Ok(message_delta_with_stop_details(WirePresence::null())),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(response.stop_reason, Some(StopReason::Stop));
            assert_eq!(
                response.stop_message.as_deref(),
                None,
                "L110 Q9: an explicit NULL terminal-delta stop_details yields null — the start value is NOT retained (the Missing-vs-Null distinction stays DTO-pinned at G11/G14; the port's Option<String> projects both to None — OQ-3)"
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[tokio::test]
async fn stop_details_start_value_delta_value_replaces() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start_with_stop_details(WirePresence::value(
            refusal_stop_details("start-blocked"),
        ))),
        Ok(message_delta_with_stop_details(WirePresence::value(
            refusal_stop_details("delta-blocked"),
        ))),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(response.stop_reason, Some(StopReason::Stop));
            assert_eq!(
                response.stop_message.as_deref(),
                Some("delta-blocked"),
                "L110 Q9: a VALUE terminal-delta stop_details replaces the start value"
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[tokio::test]
async fn stop_details_start_missing_delta_value_establishes() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start_with_stop_details(WirePresence::missing())),
        Ok(message_delta_with_stop_details(WirePresence::value(
            refusal_stop_details("delta-blocked"),
        ))),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            assert_eq!(response.stop_reason, Some(StopReason::Stop));
            assert_eq!(
                response.stop_message.as_deref(),
                Some("delta-blocked"),
                "L110 Q9: the terminal delta establishes the completed field; nothing is retained from the (missing) start"
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[tokio::test]
async fn container_start_crossed_with_missing_null_value_deltas() {
    let sandbox = serde_json::json!({"kind": "sandbox"});
    let start_states: [WirePresence<serde_json::Value>; 3] = [
        WirePresence::missing(),
        WirePresence::null(),
        WirePresence::value(sandbox.clone()),
    ];
    let delta_states: [WirePresence<serde_json::Value>; 3] = [
        WirePresence::missing(),
        WirePresence::null(),
        WirePresence::value(sandbox.clone()),
    ];

    // Container-less baseline: the acceptance + non-interference reference.
    let base_events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start_with_container(WirePresence::missing())),
        Ok(message_delta_with_container(WirePresence::missing())),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let base_evs = collect(stream_messages(
        stream::iter(base_events).boxed(),
        None,
        rid(),
        Duration::from_secs(60),
    ))
    .await;
    let base = match base_evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => response,
        other => panic!("expected Completed baseline, got {other:?}"),
    };
    assert_eq!(base.stop_reason, Some(StopReason::Stop));
    let base_usage = base.usage.clone().expect("baseline usage present");

    for start in &start_states {
        for delta in &delta_states {
            let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
                Ok(message_start_with_container(start.clone())),
                Ok(message_delta_with_container(delta.clone())),
                Ok(MessageStreamEvent::MessageStop),
            ];
            let evs = collect(stream_messages(
                stream::iter(events).boxed(),
                None,
                rid(),
                Duration::from_secs(60),
            ))
            .await;
            match evs.last().unwrap() {
                SamplingEvent::Completed { response, .. } => {
                    // Non-interference: no container state perturbs a projected field.
                    // The retained final_container is NOT projected (no port consumer —
                    // 46c sub-SDD §4.3/OQ-2); the 9-combo golden pins acceptance +
                    // non-interference, the retain/replace state logic is code-pinned
                    // and DTO-pinned by G12/G13.
                    assert_eq!(
                        response.stop_reason,
                        Some(StopReason::Stop),
                        "start {start:?} x delta {delta:?}: the stream completes with a stop"
                    );
                    assert_eq!(
                        response.stop_message, base.stop_message,
                        "start {start:?} x delta {delta:?}: stop_message is container-independent"
                    );
                    let usage = response.usage.clone().expect("usage present");
                    assert_eq!(
                        (
                            usage.prompt_tokens,
                            usage.completion_tokens,
                            usage.total_tokens,
                            usage.reasoning_tokens,
                            usage.cached_prompt_tokens,
                            usage.cache_creation_prompt_tokens,
                        ),
                        (
                            base_usage.prompt_tokens,
                            base_usage.completion_tokens,
                            base_usage.total_tokens,
                            base_usage.reasoning_tokens,
                            base_usage.cached_prompt_tokens,
                            base_usage.cache_creation_prompt_tokens,
                        ),
                        "start {start:?} x delta {delta:?}: usage is container-independent"
                    );
                }
                SamplingEvent::Failed { error, .. } => panic!(
                    "start {start:?} x delta {delta:?}: the stream must complete, got Failed({error:?})"
                ),
                other => {
                    panic!("start {start:?} x delta {delta:?}: expected Completed, got {other:?}")
                }
            }
        }
    }
}

#[tokio::test]
async fn usage_overlay_input_tokens_missing_null_value() {
    let cases: [(&str, WirePresence<u32>, u32); 3] = [
        ("missing", WirePresence::missing(), 100),
        ("null", WirePresence::null(), 100),
        ("value", WirePresence::value(150), 150),
    ];
    for (label, input, want) in cases {
        let usage = usage_from_stream(vec![
            message_start_with_cache(100, 0, 0),
            message_delta_with_cache(
                1,
                input.clone(),
                WirePresence::missing(),
                WirePresence::missing(),
            ),
            MessageStreamEvent::MessageStop,
        ])
        .await;
        assert_eq!(
            usage.prompt_tokens, want,
            "delta input {label}: L4255 Q14 — Missing/Null retain the start state (100), Value replaces (150)"
        );
    }
}

#[tokio::test]
async fn usage_overlay_cache_read_missing_null_value() {
    let cases: [(&str, WirePresence<u32>, u32); 3] = [
        ("missing", WirePresence::missing(), 5000),
        ("null", WirePresence::null(), 5000),
        ("value", WirePresence::value(7000), 7000),
    ];
    for (label, cache_read, want) in cases {
        let usage = usage_from_stream(vec![
            message_start_with_cache(0, 5000, 0),
            message_delta_with_cache(
                1,
                WirePresence::missing(),
                cache_read.clone(),
                WirePresence::missing(),
            ),
            MessageStreamEvent::MessageStop,
        ])
        .await;
        assert_eq!(
            usage.cached_prompt_tokens, want,
            "delta cache_read {label}: L4255 Q14 — Missing/Null retain the start state (5000), Value replaces (7000)"
        );
    }
}

#[tokio::test]
async fn usage_overlay_cache_creation_input_missing_null_value() {
    let cases: [(&str, WirePresence<u32>, u32); 3] = [
        ("missing", WirePresence::missing(), 200),
        ("null", WirePresence::null(), 200),
        ("value", WirePresence::value(300), 300),
    ];
    for (label, cache_creation, want) in cases {
        let usage = usage_from_stream(vec![
            message_start_with_cache(0, 0, 200),
            message_delta_with_cache(
                1,
                WirePresence::missing(),
                WirePresence::missing(),
                cache_creation.clone(),
            ),
            MessageStreamEvent::MessageStop,
        ])
        .await;
        assert_eq!(
            usage.cache_creation_prompt_tokens, want,
            "delta cache_creation {label}: L4255 Q14 — Missing/Null retain the start state (200), Value replaces (300)"
        );
    }
}

#[tokio::test]
async fn usage_overlay_output_tokens_details_missing_null_value() {
    let cases: [(&str, WirePresence<OutputTokensDetails>, u32); 3] = [
        ("missing", WirePresence::missing(), 40),
        ("null", WirePresence::null(), 40),
        (
            "value",
            WirePresence::value(OutputTokensDetails {
                thinking_tokens: xai_grok_sampling_types::presence::WirePresence::value(44),
            }),
            44,
        ),
    ];
    for (label, otd, want) in cases {
        let usage = usage_from_stream(vec![
            message_start_with_thinking(10, 40),
            message_delta_with_thinking(1, otd.clone()),
            MessageStreamEvent::MessageStop,
        ])
        .await;
        assert_eq!(
            usage.reasoning_tokens, want,
            "delta output_tokens_details {label}: L4255 Q14 — Missing/Null retain the start state (40), Value replaces (44); present-zero stays a value (DTO-pinned at G3)"
        );
    }
}

#[tokio::test]
async fn usage_delta_output_tokens_replaces_not_accumulates() {
    // Inline start: the message_start_with_cache family hardcodes
    // start output_tokens: 0 and cannot express start=1 (46c sub-SDD §6).
    let start = MessageStreamEvent::MessageStart {
        message: MessagesResponse {
            id: "msg_46c".into(),
            r#type: "message".into(),
            role: "assistant".into(),
            content: vec![],
            model: "messages-compatible-model".into(),
            stop_reason: WirePresence::null(),
            stop_sequence: WirePresence::missing(),
            usage: MessagesUsage {
                input_tokens: 10,
                output_tokens: 1,
                server_tool_use: Default::default(),
                extra: Default::default(),
                cache_creation_input_tokens: WirePresence::missing(),
                cache_read_input_tokens: WirePresence::missing(),
                output_tokens_details: WirePresence::missing(),
                cache_creation: WirePresence::missing(),
            },
            container: WirePresence::missing(),
            stop_details: WirePresence::missing(),
        },
    };
    let usage = usage_from_stream(vec![
        start,
        message_delta_with_cache(
            7,
            WirePresence::missing(),
            WirePresence::missing(),
            WirePresence::missing(),
        ),
        MessageStreamEvent::MessageStop,
    ])
    .await;
    assert_eq!(
        usage.completion_tokens, 7,
        "L4254 Q14: every message_delta usage.output_tokens REPLACES the current value — 7, neither accumulate (8) nor retain (1)"
    );
}

// ── MGW F12 (apex-ayl.116): the usage TTL split folds out of message_start ──

/// F12 helper: message_start whose `usage.cache_creation` carries the wire TTL split
/// (the G4 golden shape, `ST/presence.rs:765`), alongside the flat
/// `cache_creation_input_tokens` sum.
fn message_start_with_ttl_split(
    input: u32,
    cache_creation: u32,
    ephemeral_5m: u32,
    ephemeral_1h: u32,
) -> MessageStreamEvent {
    MessageStreamEvent::MessageStart {
        message: MessagesResponse {
            id: "msg_ttl".into(),
            r#type: "message".into(),
            role: "assistant".into(),
            content: vec![],
            model: "messages-compatible-model".into(),
            stop_reason: WirePresence::null(),
            stop_sequence: WirePresence::missing(),
            usage: MessagesUsage {
                input_tokens: input,
                output_tokens: 0,
                server_tool_use: Default::default(),
                extra: Default::default(),
                cache_creation_input_tokens: WirePresence::value(cache_creation),
                cache_read_input_tokens: WirePresence::missing(),
                output_tokens_details: WirePresence::missing(),
                cache_creation: WirePresence::value(CacheCreation {
                    ephemeral_5m_input_tokens:
                        xai_grok_sampling_types::presence::WirePresence::value(ephemeral_5m),
                    ephemeral_1h_input_tokens:
                        xai_grok_sampling_types::presence::WirePresence::value(ephemeral_1h),
                }),
            },
            container: WirePresence::missing(),
            stop_details: WirePresence::missing(),
        },
    }
}

#[tokio::test]
async fn message_start_ttl_split_folds_into_token_usage() {
    // U-RED-1 (F12 §4): the message_start TTL split (120/340) must reach the final
    // TokenUsage alongside the flat 460 sum — the L1 stream fold is the first link
    // of the L1–L4 chain that drops the split after parse.
    let usage = usage_from_stream(vec![
        message_start_with_ttl_split(1000, 460, 120, 340),
        message_delta_with_cache(
            7,
            WirePresence::missing(),
            WirePresence::missing(),
            WirePresence::missing(),
        ),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    assert_eq!(
        usage.cache_creation_prompt_tokens, 460,
        "flat cache-creation sum must stay 460"
    );
    assert_eq!(
        usage.cache_creation_5m_input_tokens, 120,
        "5m split bucket must fold out of message_start"
    );
    assert_eq!(
        usage.cache_creation_1h_input_tokens, 340,
        "1h split bucket must fold out of message_start"
    );
}

#[tokio::test]
async fn absent_cache_creation_reports_zero_ttl_split_end_to_end() {
    // U-PARITY-1, L1 half (F12 §4): message_start usage with `cache_creation` ABSENT
    // (the non-caching-backend shape) ⇒ split fields 0 end-to-end; flat fields unchanged.
    let usage = usage_from_stream(vec![
        message_start_with_cache(100, 500, 200),
        message_delta_with_cache(
            7,
            WirePresence::missing(),
            WirePresence::missing(),
            WirePresence::missing(),
        ),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    assert_eq!(
        usage.prompt_tokens,
        100 + 500 + 200,
        "full prompt sum unchanged"
    );
    assert_eq!(usage.cached_prompt_tokens, 500, "cache-read sum unchanged");
    assert_eq!(
        usage.cache_creation_prompt_tokens, 200,
        "flat cache-creation sum unchanged"
    );
    assert_eq!(
        usage.cache_creation_5m_input_tokens, 0,
        "no split reported ⇒ 5m is 0"
    );
    assert_eq!(
        usage.cache_creation_1h_input_tokens, 0,
        "no split reported ⇒ 1h is 0"
    );
}

// ========================================================================
// apex-xk51 (HTS-MSG-DECODE-1) R1: the streaming Messages arm decodes the
// provider's hosted-tool-search pair onto the Discovery carrier.
//
// RED-first over the banked VERBATIM provider capture resp-001.raw — real
// bytes through the REAL production parse site (serde_json::from_str::<
// MessageStreamEvent>, client.rs:3354) and the real stream transform. A
// hand-built frame is NOT the fixture of record here. Pre-cut the arm SILENTLY
// drops both provider-minted kinds (they open as `Unknown` phantoms and are
// swallowed at `ContentBlockStop`), so this fails BY SILENCE — zero discovery
// items — NOT by a stream error (brief §0: the arm must stay non-fatal).
// ========================================================================
#[tokio::test]
async fn resp001_raw_decodes_server_tool_use_and_result_to_discovery() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/resp-001.raw");
    let sse = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("resp-001.raw missing at {path}: {e}"));
    let mut events: Vec<Result<MessageStreamEvent, SamplingError>> = Vec::new();
    for line in sse.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            continue;
        }
        events.push(
            serde_json::from_str::<MessageStreamEvent>(data).map_err(SamplingError::Serialization),
        );
    }
    assert!(!events.is_empty(), "fixture produced no parseable events");
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;

    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let discovery: Vec<_> = response
                .items
                .iter()
                .filter_map(|item| item.discovery())
                .collect();
            assert_eq!(
                discovery.len(),
                2,
                "both provider-minted discovery blocks must decode onto the carrier \
                 (silence, not error); got {}",
                discovery.len()
            );
            // CALL half precedes the ANSWER half; both carry the same provider-minted
            // `srvtoolu_` join key (wire invariant 6).
            assert_eq!(discovery[0].kind().item_type(), "server_tool_use");
            assert_eq!(discovery[1].kind().item_type(), "tool_search_tool_result");
            assert_eq!(
                discovery[0].call_id(),
                discovery[1].call_id(),
                "the pair must join on the provider-minted handle"
            );
        }
        other => panic!("stream did not complete (RED must be by silence, not error): {other:?}"),
    }
}

// ========================================================================
// apex-xk51 (HTS-MSG-DECODE-1) R2 + R5.
//
// R2 — index bookkeeping survives the new provider-minted block types: every
//   start registers its index, so neither `content_block_delta`
//   (input_json_delta) nor `content_block_stop` on a discovery index trips the
//   fatal `unopened_index` arm. BOTH transitions are pinned (the delta on the
//   CALL, which streams its `input`; the stop on the ANSWER, complete at start).
// R5 — mutants, each killed by its own test:
//   - re-fataling either variant (a start that yields `Failed`) kills the
//     "would_fail_stream" test (it asserts the terminal is `Completed`);
//   - re-swallowing each at `ContentBlockStop` (a stop that drops the item)
//     kills the "drops_" test (it asserts exactly one discovery item).
// ========================================================================

fn server_tool_use_start(index: u32) -> MessageStreamEvent {
    MessageStreamEvent::ContentBlockStart {
        index,
        content_block: ContentBlock::ServerToolUse {
            id: "srvtoolu_test_01".into(),
            name: "tool_search_tool_bm25".into(),
            input: serde_json::json!({}),
            caller: None,
        },
    }
}

fn tool_search_tool_result_start(index: u32) -> MessageStreamEvent {
    MessageStreamEvent::ContentBlockStart {
        index,
        content_block: ContentBlock::ToolSearchToolResult {
            tool_use_id: "srvtoolu_test_01".into(),
            content: serde_json::json!({
                "type": "tool_search_tool_search_result",
                "tool_references": [
                    {"type": "tool_reference", "tool_name": "lookup_shipping_eta"}
                ]
            }),
        },
    }
}

/// The discovery items decoded off a completed response, in order.
fn decoded_discovery(
    response: &xai_grok_sampling_types::ConversationResponse,
) -> Vec<&xai_grok_sampling_types::tool_search::ToolSearchItem> {
    response
        .items
        .iter()
        .filter_map(|item| item.discovery())
        .collect()
}

/// R2 (delta transition): an `input_json_delta` on a discovery
/// (`server_tool_use`) index must not trip the fatal `unopened_index` arm — the
/// start registered the index. The stream completes, decodes the CALL, and the
/// streamed `input` is reconstructed onto the carrier.
#[tokio::test]
async fn r2_input_json_delta_on_discovery_index_does_not_fatal() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(server_tool_use_start(0)),
        Ok(MessageStreamEvent::ContentBlockDelta {
            index: 0,
            delta: StreamDelta::InputJsonDelta {
                partial_json: "{\"query\": \"wea".into(),
            },
        }),
        Ok(MessageStreamEvent::ContentBlockDelta {
            index: 0,
            delta: StreamDelta::InputJsonDelta {
                partial_json: "ther\"}".into(),
            },
        }),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let discovery = decoded_discovery(response);
            assert_eq!(discovery.len(), 1, "the CALL must decode (R2 stop)");
            assert_eq!(discovery[0].kind().item_type(), "server_tool_use");
            assert_eq!(
                discovery[0].query(),
                Some("weather"),
                "the streamed `input` must be reconstructed onto the carrier (R2 delta)"
            );
        }
        other => {
            panic!("input_json_delta / stop on a discovery index fataled (R2 violated): {other:?}")
        }
    }
}

/// R2 (stop transition): a `content_block_stop` on a discovery
/// (`tool_search_tool_result`) index must not trip the fatal `unopened_index`
/// arm — the start registered the index. The ANSWER is complete at start (no
/// deltas), so the stop is the transition under test.
#[tokio::test]
async fn r2_content_block_stop_on_discovery_index_does_not_fatal() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_search_tool_result_start(0)),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let discovery = decoded_discovery(response);
            assert_eq!(discovery.len(), 1, "the ANSWER must decode (R2 stop)");
            assert_eq!(discovery[0].kind().item_type(), "tool_search_tool_result");
        }
        other => panic!("content_block_stop on a discovery index fataled (R2 violated): {other:?}"),
    }
}

/// R5 (re-fatal `server_tool_use`): if the start arm yielded `Failed`, the
/// terminal would be a failure — this asserts it is `Completed`.
#[tokio::test]
async fn r5_re_fatal_server_tool_use_start_would_fail_stream() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(server_tool_use_start(0)),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    match evs.last().unwrap() {
        SamplingEvent::Completed { .. } => {}
        SamplingEvent::Failed { error, .. } => {
            panic!(
                "a re-fatal `server_tool_use` start yielded Failed (R5): kind={:?}",
                error.kind
            )
        }
        other => panic!("unexpected terminal: {other:?}"),
    }
}

/// R5 (re-fatal `tool_search_tool_result`): if the start arm yielded `Failed`,
/// the terminal would be a failure — this asserts it is `Completed`.
#[tokio::test]
async fn r5_re_fatal_tool_search_tool_result_start_would_fail_stream() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_search_tool_result_start(0)),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    match evs.last().unwrap() {
        SamplingEvent::Completed { .. } => {}
        SamplingEvent::Failed { error, .. } => {
            panic!(
                "a re-fatal `tool_search_tool_result` start yielded Failed (R5): kind={:?}",
                error.kind
            )
        }
        other => panic!("unexpected terminal: {other:?}"),
    }
}

/// R5 (re-swallow `server_tool_use` at stop): if the stop arm were a no-op, the
/// CALL would be lost — this asserts exactly one discovery item of the CALL kind.
#[tokio::test]
async fn r5_re_swallow_server_tool_use_at_stop_drops_call() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(server_tool_use_start(0)),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let discovery = decoded_discovery(response);
            assert_eq!(
                discovery.len(),
                1,
                "a re-swallow stop would drop the CALL (R5); got {} discovery items",
                discovery.len()
            );
            assert_eq!(discovery[0].kind().item_type(), "server_tool_use");
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

/// R5 (re-swallow `tool_search_tool_result` at stop): if the stop arm were a
/// no-op, the ANSWER would be lost — this asserts exactly one discovery item of
/// the ANSWER kind.
#[tokio::test]
async fn r5_re_swallow_tool_search_tool_result_at_stop_drops_answer() {
    let events: Vec<Result<MessageStreamEvent, SamplingError>> = vec![
        Ok(message_start()),
        Ok(tool_search_tool_result_start(0)),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let raw = stream::iter(events).boxed();
    let evs = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    match evs.last().unwrap() {
        SamplingEvent::Completed { response, .. } => {
            let discovery = decoded_discovery(response);
            assert_eq!(
                discovery.len(),
                1,
                "a re-swallow stop would drop the ANSWER (R5); got {} discovery items",
                discovery.len()
            );
            assert_eq!(discovery[0].kind().item_type(), "tool_search_tool_result");
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[tokio::test]
async fn messages_native_display_preserves_discovery_and_ordinary_calls() {
    let source = include_str!("../../tests/fixtures/resp-001.raw");
    let raw: Vec<_> = source
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter(|data| data.trim() != "[DONE]")
        .map(|data| serde_json::from_str::<MessageStreamEvent>(data.trim()).unwrap())
        .collect();
    let request = rid();
    let events = collect(stream_messages(
        stream::iter(raw.clone().into_iter().map(Ok)).boxed(),
        None,
        request.clone(),
        Duration::from_secs(60),
    ))
    .await;
    assert!(events.iter().all(|event| event.request_id() == &request));
    let displays: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            SamplingEvent::MessagesToolSearchDisplay { item, .. } => Some(item),
            _ => None,
        })
        .collect();
    assert_eq!(displays.len(), 2);
    let SamplingEvent::Completed { response, .. } = events.last().unwrap() else {
        panic!("completed fixture");
    };
    let discovery: Vec<_> = response
        .items
        .iter()
        .filter_map(ConversationItem::discovery)
        .collect();
    assert_eq!(discovery, displays);
    assert_eq!(
        discovery[0].raw(),
        &serde_json::json!({
            "type": "server_tool_use", "id": "srvtoolu_vrtx_01Hh2DfGwhjyYDSnUWDFveu3", "name": "tool_search_tool_bm25",
            "input": {"query": "shipping ETA estimated delivery date order"}
        })
    );
    assert_eq!(
        discovery[1].raw(),
        &serde_json::json!({
            "type": "tool_search_tool_result", "tool_use_id": "srvtoolu_vrtx_01Hh2DfGwhjyYDSnUWDFveu3",
            "content": {"type": "tool_search_tool_search_result", "tool_references": [{"type": "tool_reference", "tool_name": "lookup_shipping_eta"}]}
        })
    );
    assert_eq!(discovery[0].call_id(), discovery[1].call_id());
    let ordinary: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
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
        .collect();
    assert!(!ordinary.is_empty());
    let without_discovery: Vec<_> = raw
        .into_iter()
        .filter(|event| {
            !matches!(
                event,
                MessageStreamEvent::ContentBlockStart { index: 1 | 2, .. }
                    | MessageStreamEvent::ContentBlockDelta { index: 1 | 2, .. }
                    | MessageStreamEvent::ContentBlockStop { index: 1 | 2 }
            )
        })
        .map(Ok)
        .collect();
    let controls = collect(stream_messages(
        stream::iter(without_discovery).boxed(),
        None,
        request.clone(),
        Duration::from_secs(60),
    ))
    .await;
    let ordinary_control: Vec<_> = controls
        .iter()
        .filter_map(|event| match event {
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
        .collect();
    assert_eq!(ordinary, ordinary_control);
    let SamplingEvent::Completed {
        response: control, ..
    } = controls.last().unwrap()
    else {
        panic!("ordinary completed");
    };
    let calls = |response: &ConversationResponse| {
        response
            .tool_calls()
            .iter()
            .map(|call| (call.id.clone(), call.name.clone(), call.arguments.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(calls(response), calls(control));

    for name in [
        "unrelated_server_tool",
        "tool_search_tool_regex",
        "tool_search_tool_bm25",
    ] {
        let raw = vec![
            MessageStreamEvent::ContentBlockStart {
                index: 0,
                content_block: ContentBlock::ServerToolUse {
                    id: "authoritative-search".into(),
                    name: name.into(),
                    input: serde_json::json!({"query": "authoritative", "limit": 2}),
                    caller: None,
                },
            },
            MessageStreamEvent::ContentBlockDelta {
                index: 0,
                delta: StreamDelta::InputJsonDelta {
                    partial_json: "{\"query\":\"fragmented\"}".into(),
                },
            },
            MessageStreamEvent::ContentBlockStop { index: 0 },
        ];
        let events = collect(stream_messages(
            stream::iter(raw.into_iter().map(Ok)).boxed(),
            None,
            request.clone(),
            Duration::from_secs(60),
        ))
        .await;
        let displays: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                SamplingEvent::MessagesToolSearchDisplay { item, .. } => Some(item),
                _ => None,
            })
            .collect();
        assert_eq!(displays.len(), usize::from(name != "unrelated_server_tool"));
        if let Some(item) = displays.first() {
            assert_eq!(item.query(), Some("authoritative"));
            assert_eq!(item.limit(), Some(2));
        }
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, SamplingEvent::ToolCallDelta { .. }))
        );
    }
}

#[tokio::test]
async fn native_history_capture_handoff_preserves_boundaries() {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_test_support::{MockInferenceServer, ScriptedResponse, SseEvent};
    let server = MockInferenceServer::start().await.unwrap();
    let raw_blocks = vec![
        serde_json::json!({"type":"text","text":"before"}),
        serde_json::json!({"type":"server_tool_use","id":"srvtoolu_ordered","name":"tool_search_tool_regex","input":{"query":"account"}}),
        serde_json::json!({"type":"text","text":"after"}),
    ];
    let mut frames = vec![serde_json::json!({"type":"message_start","message":{
        "id":"msg_ordered","type":"message","role":"assistant","model":"test","content":[],"stop_reason":null,"usage":{"input_tokens":1,"output_tokens":0}}})];
    for (index, block) in raw_blocks.iter().enumerate() {
        frames.push(
            serde_json::json!({"type":"content_block_start","index":index,"content_block":block}),
        );
        frames.push(serde_json::json!({"type":"content_block_stop","index":index}));
    }
    frames.push(serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}));
    frames.push(serde_json::json!({"type":"message_stop"}));
    server.enqueue_response(
        "/v1/messages",
        ScriptedResponse::sse(
            frames
                .iter()
                .map(|frame| SseEvent::data(frame.to_string()))
                .collect(),
        ),
    );
    let config = crate::config::SamplerConfig {
        base_url: server.url(),
        model: "test".into(),
        api_key: Some("test-key".into()),
        api_backend: crate::client::ApiBackend::Messages,
        max_completion_tokens: Some(4096),
        max_retries: Some(0),
        ..Default::default()
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sampler = crate::actor::SamplerActor::spawn(
        config.clone(),
        crate::config::RetryPolicy {
            max_retries: 0,
            ..Default::default()
        },
        tx,
    );
    let id = crate::types::RequestId::random();
    let lease = NativeCaptureLease::issue(
        "ordered-fixture".into(),
        id.as_str().into(),
        1,
        1,
        NATIVE_SOURCE_BYTES,
    );
    let request = xai_grok_sampling_types::ConversationRequest {
        items: vec![xai_grok_sampling_types::ConversationItem::user(
            "find the account",
        )],
        ..Default::default()
    };
    let ordinary = sampler
        .submit_and_collect_with_config(
            crate::types::RequestId::random(),
            request.clone(),
            config.clone(),
        )
        .await
        .result
        .expect("R10 F4: ordinary typed output remains intact")
        .0;
    assert_eq!(ordinary.assistant_text(), "before\nafter");
    assert_eq!(ordinary.usage.as_ref().unwrap().completion_tokens, 2);
    let output = |response: &xai_grok_sampling_types::ConversationResponse| {
        serde_json::json!({
            "items": response.items, "usage": response.usage, "stop_reason": response.stop_reason,
            "message_id": response.message_id, "raw_stop_reason": response.raw_stop_reason,
            "stop_message": response.stop_message, "stop_sequence": response.stop_sequence,
            "cost_usd_ticks": response.cost_usd_ticks, "message_chunks_emitted": response.message_chunks_emitted,
        })
    };
    let ordinary = output(&ordinary);
    server.enqueue_response(
        "/v1/messages",
        ScriptedResponse::sse(
            frames
                .iter()
                .map(|frame| SseEvent::data(frame.to_string()))
                .collect(),
        ),
    );
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        sampler.submit_and_collect_with_native_capture(id, request, config, lease),
    )
    .await
    .unwrap();
    let tracked_output = result
        .result
        .as_ref()
        .ok()
        .map(|(response, _)| output(response));
    if let Some(tracked_output) = &tracked_output {
        assert_eq!(
            tracked_output, &ordinary,
            "R10 F4: capture must leave every ordinary output field intact"
        );
    }
    eprintln!("R10 F4: ordinary typed output and usage intact before handoff capture assertion");
    assert_eq!(server.messages_request_count(), 2);
    let mut attempts = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            SamplingEvent::NativeAttemptEvidence {
                evidence: NativeEvidenceEvent::Attempt(attempt),
                ..
            } => attempts.push(attempt),
            SamplingEvent::NativeAttemptEvidence {
                evidence: NativeEvidenceEvent::End,
                ..
            } => break,
            _ => {}
        }
    }
    assert_eq!(attempts.len(), 1);
    let attempt = &attempts[0];
    assert!(
        attempt.admitted && attempt.response_started && attempt.stream_complete,
        "R10 F4: ordinary output survives but ordered capture linkage is missing"
    );
    assert_eq!(
        attempt.provider_response_id,
        Some(serde_json::json!("msg_ordered"))
    );
    assert_eq!(attempt.source_stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(attempt.blocks.len(), 3);
    assert_eq!(
        attempt.view_roles.len(),
        3,
        "R10 F4: the source-to-view boundary must survive handoff"
    );
    let recorded: Vec<serde_json::Value> = attempt
        .blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            assert_eq!(block.wire_index as usize, index);
            assert_eq!(block.arrival_ordinal as usize, index);
            assert_eq!(block.state, NativeBlockState::ClosedFaithful);
            serde_json::from_str(&block.raw).unwrap()
        })
        .collect();
    assert_eq!(
        recorded, raw_blocks,
        "whole ordered response must survive pre-flatten handoff"
    );
    assert_eq!(
        tracked_output,
        Some(ordinary),
        "R10 F4: faithful captured output equals the untracked typed control"
    );
}

#[test]
fn native_history_transient_capture_limits() {
    use crate::messages_continuation::{AttemptCapture, CaptureError, MessagesStreamFrame};
    use xai_grok_sampling_types::messages::MessageStreamEvent;
    use xai_grok_sampling_types::request_validation::{
        MAX_ENCODED_MESSAGES_REQUEST_BYTES, MAX_MESSAGES_REQUEST_ITEMS,
    };
    let ping = "{\"type\":\"ping\"}";
    for over in [0, 1] {
        let mut capture = AttemptCapture::default();
        let mut first = ping.to_owned();
        first.push_str(
            &" ".repeat(MAX_ENCODED_MESSAGES_REQUEST_BYTES as usize - 2 * ping.len() + over),
        );
        capture
            .observe(&MessagesStreamFrame::decoded(MessageStreamEvent::Ping, &first).unwrap())
            .unwrap();
        let result =
            capture.observe(&MessagesStreamFrame::decoded(MessageStreamEvent::Ping, ping).unwrap());
        assert_eq!(
            result,
            if over == 0 {
                Ok(())
            } else {
                Err(CaptureError::LimitExceeded)
            },
            "U2: actual observed event-data bytes include whitespace and refuse the first excess byte"
        );
    }
    let frame = |value: serde_json::Value| {
        let data = value.to_string();
        MessagesStreamFrame::decoded(
            serde_json::from_str::<MessageStreamEvent>(&data).unwrap(),
            &data,
        )
        .unwrap()
    };
    let start = frame(serde_json::json!({"type":"message_start","message":{
        "id":"msg_count","type":"message","role":"assistant","model":"test","content":[],
        "stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}}));
    let mut capture = AttemptCapture::default();
    capture.observe(&start).unwrap();
    for index in 0..MAX_MESSAGES_REQUEST_ITEMS {
        capture
            .observe(&frame(
                serde_json::json!({"type":"content_block_start","index":index,
            "content_block":{"type":"text","text":""}}),
            ))
            .unwrap();
        capture
            .observe(&frame(
                serde_json::json!({"type":"content_block_stop","index":index}),
            ))
            .unwrap();
    }
    assert_eq!(
        capture.observe(&frame(
            serde_json::json!({"type":"content_block_start","index":MAX_MESSAGES_REQUEST_ITEMS,
        "content_block":{"type":"text","text":""}})
        )),
        Err(CaptureError::LimitExceeded),
        "U2: transient block starts do not reset when earlier blocks close"
    );
}

fn native_history_parent_pause_frames() -> Vec<serde_json::Value> {
    serde_json::json!([{"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "content": [], "model": "messages-compatible-model", "stop_reason": null, "usage": {"input_tokens": 10, "output_tokens": 0}}}, {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}, {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "partial answer"}}, {"type": "content_block_stop", "index": 0}, {"type": "message_delta", "delta": {"stop_reason": "pause_turn"}, "usage": {"output_tokens": 5, "input_tokens": 10}}, {"type": "message_stop"}]).as_array().unwrap().clone()
}

#[test]
fn native_history_parent_pause_fixture_matches_transport() {
    let parent = vec![
        message_start(),
        text_block_start(0),
        text_delta(0, "partial answer"),
        block_stop(0),
        message_delta_with_stop(messages::StopReason::PauseTurn),
        MessageStreamEvent::MessageStop,
    ];
    let actual: Vec<_> = parent
        .into_iter()
        .map(|frame| serde_json::to_value(frame).unwrap())
        .collect();
    assert_eq!(
        actual,
        native_history_parent_pause_frames(),
        "R10 F4: actor transport uses the exact unchanged parent pause fixture"
    );
}

fn mss_u5_schema_frames() -> Vec<serde_json::Value> {
    use serde_json::json;
    vec![
        json!({"type":"message_start","message":{"id":"mss-u5","type":"message",
            "role":"assistant","model":"test","content":[],"stop_reason":null,
            "usage":{"input_tokens":3,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":3,"content_block":{"type":"text","text":"safe"}}),
        json!({"type":"content_block_stop","index":3}),
        json!({"type":"content_block_start","index":7,"content_block":{"type":"server_tool_use",
            "id":"srvtoolu_mss5","name":"tool_search_tool_bm25","input":{"query":"read"},
            "caller":{"type":"direct","opaque":{"order":[2,1]}}}}),
        json!({"type":"content_block_stop","index":7}),
        json!({"type":"content_block_start","index":9,"content_block":{"type":"tool_search_tool_result",
            "tool_use_id":"srvtoolu_mss5","content":{"type":"tool_search_tool_search_result","tool_references":[]}}}),
        json!({"type":"content_block_stop","index":9}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}),
        json!({"type":"message_stop"}),
    ]
}

fn mss_u5_unknown_cases() -> Vec<(&'static str, usize, serde_json::Value)> {
    use serde_json::json;
    vec![
        ("top", 1, json!({"type":"future_event","value":"liveness"})),
        (
            "block",
            1,
            json!({"type":"content_block_start","index":2,
            "content_block":{"type":"future_block","opaque":"not-liveness"}}),
        ),
        (
            "delta",
            2,
            json!({"type":"content_block_delta","index":3,
            "delta":{"type":"future_delta","text":"not-liveness"}}),
        ),
        (
            "singular",
            2,
            json!({"type":"content_block_delta","index":3,
            "delta":{"type":"citation_delta","citation":{"type":"char_location","cited_text":"x",
                "document_index":0,"document_title":null,"start_char_index":0,"end_char_index":1}}}),
        ),
    ]
}

#[tokio::test]
async fn mss_u5_unknown_semantics_fail_on_public_and_tracked_paths() {
    for (case, position, unknown) in mss_u5_unknown_cases() {
        for tracked in [false, true] {
            let mut wire = mss_u5_schema_frames();
            wire.insert(position, unknown.clone());
            let parsed: Vec<_> = wire
                .iter()
                .map(|frame| crate::client::parse_messages_stream_event(&frame.to_string()))
                .collect();
            let mut capture = crate::messages_continuation::AttemptCapture::default();
            let output = if tracked {
                collect(stream_messages_tracked(
                    stream::iter(parsed).boxed(),
                    None,
                    rid(),
                    Duration::from_secs(10),
                    Some(&mut capture),
                ))
                .await
            } else {
                collect(stream_messages(
                    stream::iter(
                        parsed
                            .into_iter()
                            .map(|frame| frame.map(|frame| frame.event)),
                    )
                    .boxed(),
                    None,
                    rid(),
                    Duration::from_secs(10),
                ))
                .await
            };
            let failures: Vec<_> = output
                .iter()
                .filter_map(|event| match event {
                    SamplingEvent::Failed { error, .. } => Some(error),
                    _ => None,
                })
                .collect();
            assert_eq!(
                failures.len(),
                1,
                "MSS_U5_PUBLIC_UNKNOWN_FAILED case={case} tracked={tracked}"
            );
            assert_eq!(
                failures[0].kind,
                crate::events::SamplingErrorKind::Serialization,
                "MSS_U5_UNKNOWN_SERIALIZATION_CLASS case={case} tracked={tracked}"
            );
            assert!(!failures[0].is_retryable, "MSS_U5_UNKNOWN_NONRETRYABLE");
            assert!(
                !output
                    .iter()
                    .any(|event| matches!(event, SamplingEvent::Completed { .. })),
                "MSS_U5_UNKNOWN_NO_COMPLETED"
            );
            if tracked {
                assert!(
                    capture.completed.is_none(),
                    "MSS_U5_UNKNOWN_NO_FAITHFUL_SUFFIX"
                );
            }
        }
    }
    let mut typed: Vec<_> = mss_u5_schema_frames()
        .iter()
        .map(|frame| serde_json::from_value::<MessageStreamEvent>(frame.clone()).unwrap())
        .collect();
    typed.insert(
        1,
        MessageStreamEvent::ContentBlockStart {
            index: 2,
            content_block: ContentBlock::Unknown {
                kind: "future_typed_block".into(),
            },
        },
    );
    typed.insert(2, MessageStreamEvent::ContentBlockStop { index: 2 });
    let output = collect(stream_messages(
        stream::iter(typed.into_iter().map(Ok)).boxed(),
        None,
        rid(),
        Duration::from_secs(10),
    ))
    .await;
    let failures: Vec<_> = output
        .iter()
        .filter_map(|event| match event {
            SamplingEvent::Failed { error, .. } => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "MSS_U5_TABLE_TYPED_UNKNOWN_FAILED");
    assert_eq!(
        failures[0].kind,
        crate::events::SamplingErrorKind::Serialization
    );
    assert!(!failures[0].is_retryable);
    assert!(
        !output
            .iter()
            .any(|event| matches!(event, SamplingEvent::Completed { .. })),
        "MSS_U5_TABLE_TYPED_UNKNOWN_NO_COMPLETED"
    );
}

#[tokio::test]
async fn mss_u5_direct_typed_unknown_cannot_complete() {
    let mut events: Vec<_> = mss_u5_schema_frames()
        .iter()
        .map(|frame| serde_json::from_value::<MessageStreamEvent>(frame.clone()).unwrap())
        .collect();
    events.insert(
        1,
        MessageStreamEvent::ContentBlockStart {
            index: 2,
            content_block: ContentBlock::Unknown {
                kind: "future_typed_block".into(),
            },
        },
    );
    events.insert(2, MessageStreamEvent::ContentBlockStop { index: 2 });
    let output = collect(stream_messages(
        stream::iter(events.into_iter().map(Ok)).boxed(),
        None,
        rid(),
        Duration::from_secs(10),
    ))
    .await;
    let failures: Vec<_> = output
        .iter()
        .filter_map(|event| match event {
            SamplingEvent::Failed { error, .. } => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "MSS_U5_TYPED_UNKNOWN_FAILED");
    assert_eq!(
        failures[0].kind,
        crate::events::SamplingErrorKind::Serialization
    );
    assert!(!failures[0].is_retryable);
    assert!(
        !output
            .iter()
            .any(|event| matches!(event, SamplingEvent::Completed { .. })),
        "MSS_U5_TYPED_UNKNOWN_NO_COMPLETED"
    );
}

#[tokio::test]
async fn mss_u5_tracked_unknown_capture_is_unavailable() {
    for (_, position, unknown) in mss_u5_unknown_cases() {
        let mut wire = mss_u5_schema_frames();
        wire.insert(position, unknown);
        let parsed: Vec<_> = wire
            .iter()
            .map(|frame| crate::client::parse_messages_stream_event(&frame.to_string()))
            .collect();
        let mut capture = crate::messages_continuation::AttemptCapture::default();
        let output = collect(stream_messages_tracked(
            stream::iter(parsed).boxed(),
            None,
            rid(),
            Duration::from_secs(10),
            Some(&mut capture),
        ))
        .await;
        assert!(
            capture.completed.is_none(),
            "MSS_U5_TRACKED_PRESERVATION_UNAVAILABLE"
        );
        assert!(
            !output
                .iter()
                .any(|event| matches!(event, SamplingEvent::Completed { .. })),
            "MSS_U5_TRACKED_PRESERVATION_NO_COMPLETED"
        );
    }
}

#[tokio::test]
async fn mss_u5_ping_does_not_reset_meaningful_idle() {
    let ping: MessageStreamEvent = serde_json::from_str(r#"{"type":"ping"}"#).unwrap();
    assert!(
        matches!(
            crate::stream_classify::message_event_class(&ping),
            crate::span_timing::ItemClass::Other
        ),
        "MSS_U5_PING_CLASSIFIER_NOT_PROGRESS"
    );
    // Ready events exercise the real meaningful-content deadline without a sleep or a fake clock.
    let events = vec![
        Ok(message_start()),
        Ok(ping),
        Ok(message_delta_with_stop(messages::StopReason::EndTurn)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let output = collect(stream_messages(
        stream::iter(events).boxed(),
        None,
        rid(),
        Duration::ZERO,
    ))
    .await;
    let failures: Vec<_> = output
        .iter()
        .filter_map(|event| match event {
            SamplingEvent::Failed { error, .. } => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "MSS_U5_PING_MEANINGFUL_IDLE_EXPIRES");
    assert_eq!(
        failures[0].kind,
        crate::events::SamplingErrorKind::IdleTimeout
    );
    assert!(
        !output
            .iter()
            .any(|event| matches!(event, SamplingEvent::Completed { .. })),
        "MSS_U5_PING_IDLE_NO_COMPLETED"
    );
}

fn redacted_test_message_start(model: &str) -> MessageStreamEvent {
    MessageStreamEvent::MessageStart {
        message: MessagesResponse {
            id: "msg_redacted_test".into(),
            r#type: "message".into(),
            role: "assistant".into(),
            content: vec![],
            model: model.into(),
            stop_reason: WirePresence::null(),
            stop_sequence: WirePresence::missing(),
            usage: MessagesUsage {
                input_tokens: 10,
                output_tokens: 0,
                server_tool_use: Default::default(),
                extra: Default::default(),
                cache_creation_input_tokens: WirePresence::missing(),
                cache_read_input_tokens: WirePresence::missing(),
                output_tokens_details: WirePresence::missing(),
                cache_creation: WirePresence::missing(),
            },
            container: WirePresence::missing(),
            stop_details: WirePresence::missing(),
        },
    }
}

async fn run_redacted_stream(events: Vec<MessageStreamEvent>) -> Vec<ConversationItem> {
    let raw = stream::iter(events.into_iter().map(Ok)).boxed();
    let out = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    let response = out
        .into_iter()
        .find_map(|event| match event {
            SamplingEvent::Completed { response, .. } => Some(response),
            _ => None,
        })
        .expect("stream must complete");
    let json = serde_json::to_string(&response.items).expect("serialize items");
    serde_json::from_str(&json).expect("deserialize items")
}

fn assistant_messages_blocks(
    req: &xai_grok_sampling_types::ConversationRequest,
) -> Vec<Vec<serde_json::Value>> {
    let built = xai_grok_sampling_types::build_messages_request(req);
    let body = serde_json::to_value(&built).expect("serialize MessagesRequest");
    body["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .filter(|m| m["role"] == "assistant")
        .map(|m| {
            m["content"]
                .as_array()
                .expect("assistant content blocks")
                .iter()
                .map(|b| {
                    let mut b = b.clone();
                    if let Some(obj) = b.as_object_mut() {
                        obj.remove("cache_control");
                    }
                    b
                })
                .collect()
        })
        .collect()
}

#[tokio::test]
async fn redacted_thinking_replay_latest_tool_result() {
    let model = "claude-sonnet-4-6";
    let streamed = run_redacted_stream(vec![
        redacted_test_message_start(model),
        MessageStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::Thinking {
                thinking: "step one".into(),
                signature: "sig-one".into(),
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 0 },
        MessageStreamEvent::ContentBlockStart {
            index: 1,
            content_block: ContentBlock::RedactedThinking {
                data: "opaque-redacted-latest".into(),
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 1 },
        MessageStreamEvent::ContentBlockStart {
            index: 2,
            content_block: ContentBlock::ToolUse {
                id: "toolu_1".into(),
                name: "probe".into(),
                input: serde_json::json!({"value": "a"}),
                caller: None,
                cache_control: None,
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 2 },
        message_delta_with_stop(messages::StopReason::ToolUse),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    let mut items = vec![ConversationItem::user("run probe")];
    items.extend(streamed);
    items.push(ConversationItem::tool_result("toolu_1", "ok"));

    let req = xai_grok_sampling_types::ConversationRequest {
        model: Some(model.into()),
        items,
        ..Default::default()
    };
    let assistants = assistant_messages_blocks(&req);
    assert_eq!(assistants.len(), 1);
    assert_eq!(
        assistants[0],
        vec![
            serde_json::json!({"type": "thinking", "thinking": "step one", "signature": "sig-one"}),
            serde_json::json!({"type": "redacted_thinking", "data": "opaque-redacted-latest"}),
            serde_json::json!({"type": "tool_use", "id": "toolu_1", "name": "probe", "input": {"value": "a"}}),
        ]
    );
}

#[tokio::test]
async fn redacted_thinking_replay_older_message() {
    let model = "claude-sonnet-4-6";
    let streamed = run_redacted_stream(vec![
        redacted_test_message_start(model),
        MessageStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::Thinking {
                thinking: "older think".into(),
                signature: "sig-old".into(),
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 0 },
        MessageStreamEvent::ContentBlockStart {
            index: 1,
            content_block: ContentBlock::RedactedThinking {
                data: "opaque-redacted-older".into(),
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 1 },
        MessageStreamEvent::ContentBlockStart {
            index: 2,
            content_block: ContentBlock::ToolUse {
                id: "toolu_older".into(),
                name: "probe".into(),
                input: serde_json::json!({"value": "b"}),
                caller: None,
                cache_control: None,
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 2 },
        message_delta_with_stop(messages::StopReason::ToolUse),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    let mut items = vec![ConversationItem::user("first")];
    items.extend(streamed);
    items.push(ConversationItem::tool_result("toolu_older", "ok"));
    items.push(ConversationItem::assistant_with_model("later reply", model));
    items.push(ConversationItem::user("follow up"));

    let req = xai_grok_sampling_types::ConversationRequest {
        model: Some(model.into()),
        items,
        ..Default::default()
    };
    let assistants = assistant_messages_blocks(&req);
    assert_eq!(assistants.len(), 2);
    assert_eq!(
        assistants[0],
        vec![
            serde_json::json!({"type": "thinking", "thinking": "older think", "signature": "sig-old"}),
            serde_json::json!({"type": "redacted_thinking", "data": "opaque-redacted-older"}),
            serde_json::json!({"type": "tool_use", "id": "toolu_older", "name": "probe", "input": {"value": "b"}}),
        ]
    );
}

#[tokio::test]
async fn redacted_thinking_replay_off_legacy() {
    let model = "claude-sonnet-4-6";
    let older = run_redacted_stream(vec![
        redacted_test_message_start(model),
        MessageStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::Thinking {
                thinking: "older think".into(),
                signature: "sig-old".into(),
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 0 },
        MessageStreamEvent::ContentBlockStart {
            index: 1,
            content_block: ContentBlock::RedactedThinking {
                data: "opaque-old".into(),
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 1 },
        MessageStreamEvent::ContentBlockStart {
            index: 2,
            content_block: ContentBlock::Text {
                text: "older reply".into(),
                citations: WirePresence::missing(),
                cache_control: None,
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 2 },
        message_delta_with_stop(messages::StopReason::EndTurn),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    let latest = run_redacted_stream(vec![
        redacted_test_message_start(model),
        MessageStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::Thinking {
                thinking: "latest think".into(),
                signature: "sig-latest".into(),
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 0 },
        MessageStreamEvent::ContentBlockStart {
            index: 1,
            content_block: ContentBlock::RedactedThinking {
                data: "opaque-latest".into(),
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 1 },
        MessageStreamEvent::ContentBlockStart {
            index: 2,
            content_block: ContentBlock::ToolUse {
                id: "toolu_latest".into(),
                name: "probe".into(),
                input: serde_json::json!({"value": "c"}),
                caller: None,
                cache_control: None,
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 2 },
        message_delta_with_stop(messages::StopReason::ToolUse),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    let mut items = vec![ConversationItem::user("q1")];
    items.extend(older);
    items.push(ConversationItem::user("q2"));
    items.extend(latest);
    items.push(ConversationItem::tool_result("toolu_latest", "ok"));

    let req = xai_grok_sampling_types::ConversationRequest {
        model: Some(model.into()),
        thinking_replay: Some("off".into()),
        items,
        ..Default::default()
    };
    let assistants = assistant_messages_blocks(&req);
    assert_eq!(assistants.len(), 2);
    assert_eq!(
        assistants[0],
        vec![serde_json::json!({"type": "text", "text": "older reply"})],
        "non-latest assistant loses both thinking and redacted when thinking_replay=off"
    );
    assert_eq!(
        assistants[1],
        vec![
            serde_json::json!({"type": "thinking", "thinking": "latest think", "signature": "sig-latest"}),
            serde_json::json!({"type": "redacted_thinking", "data": "opaque-latest"}),
            serde_json::json!({"type": "tool_use", "id": "toolu_latest", "name": "probe", "input": {"value": "c"}}),
        ],
        "latest assistant keeps its redacted block when thinking_replay=off"
    );
}

#[tokio::test]
async fn redacted_thinking_only_block_replayed() {
    let model = "claude-sonnet-4-6";
    let streamed = run_redacted_stream(vec![
        redacted_test_message_start(model),
        MessageStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::RedactedThinking {
                data: "opaque_encrypted_data_xyz".into(),
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 0 },
        MessageStreamEvent::ContentBlockStart {
            index: 1,
            content_block: ContentBlock::ToolUse {
                id: "toolu_only".into(),
                name: "probe".into(),
                input: serde_json::json!({"value": "only"}),
                caller: None,
                cache_control: None,
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 1 },
        message_delta_with_stop(messages::StopReason::ToolUse),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    let mut items = vec![ConversationItem::user("only redacted")];
    items.extend(streamed);
    items.push(ConversationItem::tool_result("toolu_only", "ok"));

    let req = xai_grok_sampling_types::ConversationRequest {
        model: Some(model.into()),
        items,
        ..Default::default()
    };
    let assistants = assistant_messages_blocks(&req);
    assert_eq!(assistants.len(), 1);
    assert_eq!(
        assistants[0],
        vec![
            serde_json::json!({"type": "redacted_thinking", "data": "opaque_encrypted_data_xyz"}),
            serde_json::json!({"type": "tool_use", "id": "toolu_only", "name": "probe", "input": {"value": "only"}}),
        ]
    );
}

#[tokio::test]
async fn redacted_thinking_empty_data_is_not_pushed() {
    let model = "claude-sonnet-4-6";
    let streamed = run_redacted_stream(vec![
        redacted_test_message_start(model),
        MessageStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::RedactedThinking {
                data: String::new(),
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 0 },
        MessageStreamEvent::ContentBlockStart {
            index: 1,
            content_block: ContentBlock::Text {
                text: "done".into(),
                citations: WirePresence::missing(),
                cache_control: None,
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 1 },
        message_delta_with_stop(messages::StopReason::EndTurn),
        MessageStreamEvent::MessageStop,
    ])
    .await;

    assert!(
        !streamed
            .iter()
            .any(|item| matches!(item, ConversationItem::Reasoning(_))),
        "empty redacted_thinking data must not push a Reasoning item"
    );
}

#[tokio::test]
async fn redacted_thinking_swallows_non_citation_deltas_and_rejects_citations_delta() {
    let model = "claude-sonnet-4-6";
    // Non-citation deltas on a redacted_thinking block are swallowed without corrupting data.
    let streamed = run_redacted_stream(vec![
        redacted_test_message_start(model),
        MessageStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::RedactedThinking {
                data: "opaque-intact".into(),
            },
        },
        thinking_delta(0, "ignored-delta"),
        MessageStreamEvent::ContentBlockStop { index: 0 },
        MessageStreamEvent::ContentBlockStart {
            index: 1,
            content_block: ContentBlock::Text {
                text: "ok".into(),
                citations: WirePresence::missing(),
                cache_control: None,
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 1 },
        message_delta_with_stop(messages::StopReason::EndTurn),
        MessageStreamEvent::MessageStop,
    ])
    .await;
    let redacted = streamed
        .iter()
        .find_map(|item| match item {
            ConversationItem::Reasoning(r) => Some(r),
            _ => None,
        })
        .expect("redacted_thinking carrier must still be pushed");
    assert!(redacted.summary.is_empty());
    assert_eq!(redacted.encrypted_content, None);
    assert_eq!(redacted.redacted_thinking.as_deref(), Some("opaque-intact"));

    // CitationsDelta on a redacted_thinking block must fail with invalid_citation_index.
    let citation: messages::TextCitation = serde_json::from_value(serde_json::json!({
        "type": "char_location",
        "cited_text": "x",
        "document_index": 0,
        "document_title": "doc",
        "file_id": null,
        "start_char_index": 0,
        "end_char_index": 1
    }))
    .expect("deserialize TextCitation");
    let events = vec![
        redacted_test_message_start(model),
        MessageStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::RedactedThinking {
                data: "opaque-cit".into(),
            },
        },
        MessageStreamEvent::ContentBlockDelta {
            index: 0,
            delta: StreamDelta::CitationsDelta { citation },
        },
    ];
    let raw = stream::iter(events.into_iter().map(Ok)).boxed();
    let out = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    assert!(
        out.iter().any(|ev| matches!(
            ev,
            SamplingEvent::Failed { error, .. }
                if error.message.contains("invalid_citation_index")
                    && error.message.contains("citations_delta requires an open text index 0")
        )),
        "CitationsDelta on redacted_thinking must fail with invalid_citation_index: {out:?}"
    );
}

#[tokio::test]
async fn redacted_thinking_does_not_emit_first_token() {
    let model = "claude-sonnet-4-6";
    let events = vec![
        redacted_test_message_start(model),
        MessageStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::RedactedThinking {
                data: "opaque-no-first-token".into(),
            },
        },
        MessageStreamEvent::ContentBlockStop { index: 0 },
        message_delta_with_stop(messages::StopReason::EndTurn),
        MessageStreamEvent::MessageStop,
    ];
    let raw = stream::iter(events.into_iter().map(Ok)).boxed();
    let out = collect(stream_messages(raw, None, rid(), Duration::from_secs(60))).await;
    assert!(
        !out.iter()
            .any(|ev| matches!(ev, SamplingEvent::FirstToken { .. })),
        "redacted_thinking must not emit FirstToken: {out:?}"
    );
    let response = out
        .iter()
        .find_map(|ev| match ev {
            SamplingEvent::Completed { response, .. } => Some(response),
            _ => None,
        })
        .expect("stream must complete");
    let carrier = response
        .items
        .iter()
        .find_map(|item| match item {
            ConversationItem::Reasoning(r) => Some(r),
            _ => None,
        })
        .expect("redacted_thinking must still be recorded");
    assert_eq!(
        carrier.redacted_thinking.as_deref(),
        Some("opaque-no-first-token")
    );
}

/// Acceptance #4 (C1): `stream/messages.rs` never classifies `search_tool` — it yields
/// an ordinary ToolCall on the Assistant item, with no Discovery item.
#[tokio::test]
async fn m2_stream_does_not_classify() {
    let events = vec![
        Ok(message_start()),
        Ok(tool_use_start_with_input(
            0,
            "toolu_m2_stream_1",
            xai_grok_sampling_types::TOOL_SEARCH_CARRIER_NAME,
            serde_json::json!({ "query": "select:lookup_shipping_eta", "max_results": 3 }),
        )),
        Ok(block_stop(0)),
        Ok(message_delta_with_stop(messages::StopReason::ToolUse)),
        Ok(MessageStreamEvent::MessageStop),
    ];
    let output = collect(stream_messages(
        stream::iter(events).boxed(),
        None,
        rid(),
        Duration::from_secs(30),
    ))
    .await;
    assert!(
        !output.iter().any(|event| matches!(
            event,
            SamplingEvent::ToolSearchCallReceived { .. }
                | SamplingEvent::MessagesToolSearchDisplay { .. }
        )),
        "stream must not emit discovery events for client search_tool"
    );
    let response = output
        .iter()
        .find_map(|event| match event {
            SamplingEvent::Completed { response, .. } => Some(response),
            _ => None,
        })
        .expect("stream must complete");
    assert!(
        response.items.iter().all(|item| item.discovery().is_none()),
        "stream must not mint ConversationItem::Discovery for search_tool: {:#?}",
        response.items
    );
    let calls = response.tool_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id.as_ref(), "toolu_m2_stream_1");
    assert_eq!(
        calls[0].name,
        xai_grok_sampling_types::TOOL_SEARCH_CARRIER_NAME
    );
}
