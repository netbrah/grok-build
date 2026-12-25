//! Layer-2 stream transforms: turn raw HTTP chunk streams into [`SamplingEvent`](crate::events::SamplingEvent) streams.
//!
//! Each backend has its own transform because the raw chunk types differ.
//! Dispatch lives in [`actor::request_task`](crate::actor::request_task), which reads `SamplerConfig.api_backend`.
//! It calls the matching `SamplingClient::conversation_stream*` method and hands the raw stream to the transform here.

pub mod chat_completions;
pub mod collect;
pub mod gemini;
pub mod interactions;
pub mod messages;
pub mod responses;

/// R2 stream-invariant guards consulted by the messages transform (private
/// helper; re-expressed from xli — see the module's doc).
mod messages_invariants;

pub use chat_completions::stream_chat_completions;
pub use collect::collect_response;
pub use gemini::stream_generate_content;
pub use interactions::stream_interactions;
pub use messages::stream_messages;
pub use responses::stream_responses;

/// Retain billing, route identity and the UI explanation on a refused attempt.
pub(crate) fn refusal_response(
    usage: Option<xai_grok_sampling_types::TokenUsage>,
    cost_usd_ticks: Option<i64>,
    model_id: Option<String>,
    stop_message: Option<String>,
) -> xai_grok_sampling_types::ConversationResponse {
    use xai_grok_sampling_types::{ConversationResponse, StopReason};
    ConversationResponse {
        items: vec![refusal_assistant(model_id)],
        stop_reason: Some(StopReason::ContentFilter),
        usage,
        cost_usd_ticks,
        message_chunks_emitted: 0,
        doom_loop_signals: Vec::new(),
        stop_message,
        message_id: None,
        raw_stop_reason: None,
        stop_sequence: None,
    }
}

fn refusal_assistant(model_id: Option<String>) -> xai_grok_sampling_types::ConversationItem {
    use xai_grok_sampling_types::ConversationItem;
    let mut assistant = ConversationItem::assistant("");
    if let ConversationItem::Assistant(item) = &mut assistant {
        item.model_id = model_id;
        item.replay.get_or_insert_with(Default::default).refusal =
            Some(xai_grok_sampling_types::RefusalProvenance::Api);
    }
    assistant
}

/// Do this before either actor or direct collectors expose a typed refusal.
/// Retain billing, route identity and stop metadata for the UI.
pub(crate) fn discard_refused_items(response: &mut xai_grok_sampling_types::ConversationResponse) {
    let model = response
        .assistant()
        .and_then(|assistant| assistant.model_id.clone());
    response.items = vec![refusal_assistant(model)];
    response.doom_loop_signals.clear();
}

fn refusal_without_terminal(request_id: crate::types::RequestId) -> crate::events::SamplingEvent {
    crate::events::SamplingEvent::Failed {
        request_id,
        error: crate::events::SamplingErrorInfo::from(
            &xai_grok_sampling_types::SamplingError::StreamError {
                error_type: "content_filter".into(),
                message: "Provider refusal without a terminal response".into(),
                code: None,
            },
        ),
    }
}

fn invalid_terminal(
    request_id: crate::types::RequestId,
    message: &'static str,
) -> crate::events::SamplingEvent {
    crate::events::SamplingEvent::Failed {
        request_id,
        error: crate::events::SamplingErrorInfo::from(
            &xai_grok_sampling_types::SamplingError::StreamError {
                error_type: "stream_truncated".into(),
                message: message.into(),
                code: None,
            },
        ),
    }
}
