use serde::{Deserialize, Serialize};

use xai_grok_sampling_types::{
    ApiErrorCode, ConversationResponse, EmptyResponseContext, ResponseModelMetadata, SamplingError,
    SentCredential,
};

use crate::metrics::InferenceLatencyStats;
use crate::types::RequestId;

/// Which content channel a token belongs to.
///
/// Extensible: adding a new channel (e.g., `Planning`) only requires a new variant here, not new [`SamplingEvent`] variants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SamplingChannel {
    Text,
    Reasoning,
    /// A progress update the model wrote for the user between tool calls.
    /// The deltas stream on `Reasoning`. The finished block is re-emitted whole on this channel.
    Narration,
}

/// Why the in-flight request was stripped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::AsRefStr, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum StripReason {
    /// A coded `invalid_image` rejection: HTTP 400, Responses mid-stream, or StreamError.
    ServerRejected,
    /// A size/transport heuristic (413, connection reset on upload) or a non-deterministic rejection.
    /// Non-deterministic covers a proxy-wrapped 500, a legacy phrase match, or an uncoded mid-stream error.
    /// The failure may be transient and blames no particular image.
    PayloadHeuristic,
}

impl StripReason {
    /// Only a coded rejection with one unique URL can identify a rejected image.
    /// Heuristics and ambiguous rejections affect just the in-flight request.
    pub fn rejected_image(self, urls: &[std::sync::Arc<str>]) -> Option<&str> {
        let first = urls.first()?.as_ref();
        (self == Self::ServerRejected && urls.iter().all(|url| url.as_ref() == first))
            .then_some(first)
    }
}

/// Terminal state of the client's answer to a hosted `tool_search_call`, and the source of the word
/// the shell writes into `raw_output.status` for the three modelled terminals (`in_progress`,
/// `completed`, `error`); an unmodelled one gets no word and the key is omitted. The IR's own type
/// rather than a sampler-local duplicate: the discovery item's status vocabulary lives in
/// `xai-grok-sampling-types`. An earlier, SUPERSEDED revision of this cut did declare a second enum
/// here, and that design would have handed the card a terminal word (`"failed"`) no captured
/// `tool_search_*` item carries; no such enum exists anywhere in this tree now, so do not go looking
/// for it. The count is the IR's own — 235 parsed documents from 76 JSON-bearing files of `captures/`
/// + `ratchet-capture/fixtures/`, per the no-`Serialize` corpus measurement block in
/// `ToolSearchStatus`'s doc, at
/// `xai-grok-sampling-types/src/conversation/tool_search.rs` — and `"failed"` is a word this build has
/// no evidence for, so it is not the card's to write.
pub use xai_grok_sampling_types::conversation::tool_search::ToolSearchStatus;

/// Events emitted by the sampler for a single in-flight request.
/// Events are sent on the shared event channel that callers subscribe to.
/// The session translates these into ACP notifications.
#[derive(Debug, Clone)]
pub enum SamplingEvent {
    /// HTTP stream established, headers read. Emitted before any content.
    StreamStarted {
        request_id: RequestId,
        timestamp_ms: i64,
    },

    /// First content token received for a request.
    FirstToken { request_id: RequestId },

    /// Content token in a named channel (text or reasoning).
    ChannelToken {
        request_id: RequestId,
        channel: SamplingChannel,
        text: String,
        chunk_index: u64,
    },

    /// Streaming delta carrying a fragment of a tool call.
    /// Emitted by the L2 transforms (Chat Completions, Responses, Messages) per-chunk as the model streams tool-call arguments.
    /// Any single `arguments_delta` is NOT necessarily valid JSON in isolation.
    ToolCallDelta {
        request_id: RequestId,
        tool_index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },

    /// The provider opened a response (Messages `message_start`).
    /// Emitted in order so partial-mode consumers can emit the real `message_start` id/usage instead of a synthesized placeholder.
    /// Emitted by the Messages L2 transform only; the Responses/Chat transforms lack these fields at stream open and emit nothing here.
    ResponseStarted {
        request_id: RequestId,
        message_id: String,
        model: String,
        input_tokens: u64,
        cache_read_input_tokens: u64,
        cache_creation_input_tokens: u64,
    },

    /// The reasoning (thinking) block finished and its encrypted signature is known (Messages thinking `content_block_stop`).
    /// Emitted in order so partial-mode consumers can emit `signature_delta` before the thinking block's `content_block_stop`.
    /// Emitted by the Messages L2 transform only.
    ReasoningCompleted {
        request_id: RequestId,
        signature: String,
    },

    /// Streaming completed successfully.
    Completed {
        request_id: RequestId,
        response: Box<ConversationResponse>,
        metrics: InferenceLatencyStats,
    },

    /// All server-reported doom-loop labels observed on an attempt that is being discarded before `Completed` can carry its response.
    /// Labels only; recovery policy remains encoded separately on `Retrying`.
    DoomLoopSignals {
        request_id: RequestId,
        triggers: Vec<String>,
    },

    /// Images were stripped from the in-flight request before a retry.
    /// This notification carries no authority to change stored history.
    ImagesStripped {
        request_id: RequestId,
        /// URLs actually stripped from this request.
        stripped_urls: Vec<std::sync::Arc<str>>,
        reason: StripReason,
    },

    /// A bound recovery attempt omitted a rejected history sidecar.
    /// This notification carries no authority to change stored history.
    ModelBoundStateStripped {
        request_id: RequestId,
        /// Items actually dropped from this request.
        stripped: usize,
    },

    /// Request is being retried.
    Retrying {
        request_id: RequestId,
        attempt: u32,
        max_retries: u32,
        /// Typed retry class so consumers never have to sniff `reason` (e.g. the shell's doom-loop recovery counter).
        kind: SamplingErrorKind,
        reason: String,
        /// Recovery-action payload when `kind == DoomLoopDetected`.
        /// The confident trigger labels plus the chunk index the mid-stream abort fired at (`None` for terminal-response detections).
        /// Labels only.
        doom_loop_triggers: Option<Vec<String>>,
        doom_loop_aborted_at_chunk: Option<u64>,
    },

    /// Request failed (after exhausting retries or non-retryable error).
    Failed {
        request_id: RequestId,
        error: SamplingErrorInfo,
    },

    /// Model metadata received from response headers.
    ModelMetadata {
        request_id: RequestId,
        metadata: ResponseModelMetadata,
    },

    /// A backend-hosted tool call has started execution on the server (e.g., web search is in progress).
    /// The client does NOT execute these; the backend's agentic sampler handles them.
    BackendToolCallStarted {
        request_id: RequestId,
        call_id: String,
        name: String,
    },

    /// A backend-hosted tool call has completed execution on the server.
    BackendToolCallCompleted {
        request_id: RequestId,
        call_id: String,
        name: String,
        /// Structured result data from the backend tool (tool-specific).
        /// For web search: `{"query": "...", "sources": [{"url": "..."}, ...]}`
        result: Option<serde_json::Value>,
    },

    /// The model asked for tool discovery and the CLIENT executes it.
    /// Emitted by the `rs::OutputItem::ToolSearchCall` arm of the `ResponseOutputItemDone`
    /// match at `xai-grok-sampler/src/stream/responses.rs:686` (apex-waj.5), for a done copy
    /// whose `execution` is `client`, whose `call_id` is non-null, and whose `status` is
    /// `completed`. A server-executed discovery item has no client to run the search, and a
    /// discovery item with no `call_id` has no key to pair against, so both stay event-silent.
    /// `call_id` is the pairing key this variant shares with [`Self::ToolSearchCompleted`].
    ToolSearchCallReceived {
        request_id: RequestId,
        call_id: String,
        query: String,
        limit: u64,
    },

    /// Display-only Messages search item; execution and Discovery history are unchanged.
    MessagesToolSearchDisplay {
        request_id: RequestId,
        item: xai_grok_sampling_types::tool_search::ToolSearchItem,
    },

    /// Emitted by the `rs::OutputItem::ToolSearchOutput` arm of the same match. Its guards are
    /// the call event's minus the status gate: `execution` is `client` and `call_id` is
    /// non-null. `call_id` is the key the two variants share; a close may arrive with no open
    /// card, and the shell admits it unowned
    /// (`xai-grok-shell/src/session/acp_session_impl/sampling_events.rs:135-139`).
    /// `result_count` is how many tool definitions the search loaded — the definitions
    /// themselves are not in this payload. `status` is the item's own state, so a stream that
    /// only ever delivered the skeleton leaves the card in progress rather than claiming a
    /// terminal the wire never sent.
    ToolSearchCompleted {
        request_id: RequestId,
        call_id: String,
        result_count: usize,
        status: ToolSearchStatus,
    },
}

impl SamplingEvent {
    /// Sampler request that owns this event.
    pub fn request_id(&self) -> &RequestId {
        match self {
            Self::StreamStarted { request_id, .. }
            | Self::FirstToken { request_id }
            | Self::ChannelToken { request_id, .. }
            | Self::ToolCallDelta { request_id, .. }
            | Self::ResponseStarted { request_id, .. }
            | Self::ReasoningCompleted { request_id, .. }
            | Self::Completed { request_id, .. }
            | Self::DoomLoopSignals { request_id, .. }
            | Self::ImagesStripped { request_id, .. }
            | Self::ModelBoundStateStripped { request_id, .. }
            | Self::Retrying { request_id, .. }
            | Self::Failed { request_id, .. }
            | Self::ModelMetadata { request_id, .. }
            | Self::BackendToolCallStarted { request_id, .. }
            | Self::BackendToolCallCompleted { request_id, .. }
            | Self::ToolSearchCallReceived { request_id, .. }
            | Self::MessagesToolSearchDisplay { request_id, .. }
            | Self::ToolSearchCompleted { request_id, .. } => request_id,
        }
    }
}

/// Serializable mirror of [`SamplingError`].
/// The rich `SamplingError` carries non-serializable inner values (`reqwest::Error`, `serde_json::Error`) so it cannot cross a network boundary.
/// `SamplingErrorInfo` extracts the bits that downstream consumers (UIs, gRPC adapters) actually need.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SamplingErrorInfo {
    pub kind: SamplingErrorKind,
    pub status_code: Option<u16>,
    pub message: String,
    pub is_retryable: bool,
    pub retry_after_secs: Option<u64>,
    /// Parsed `x-should-retry` response header.
    /// `Some(false)` means the server blames the request content; never retry.
    /// `None` means the header was absent, or the payload came from an older peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub should_retry: Option<bool>,
    /// The server error envelope's `code` slot (e.g. `invalid_image`).
    /// Serializes as the plain wire string; `None` when absent or from an older peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ApiErrorCode>,
    pub model_metadata: Option<ResponseModelMetadata>,
    /// Present only when `kind == EmptyResponse`.
    /// Carries the structured context from the L2 stream so downstream consumers can distinguish reasoning-only completions from transport failures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_response_context: Option<EmptyResponseContext>,
    /// Present only when `kind == DoomLoopDetected`.
    /// Raw trigger labels (never generation content) so the retry loop can reconstruct the rich error from a synthesized L2 failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doom_loop_triggers: Option<Vec<String>>,
    /// Stream chunk index the mid-stream doom-loop abort fired at.
    /// Telemetry only; `None` for terminal-response detections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doom_loop_aborted_at_chunk: Option<u64>,
    /// Meaningful only when `kind == Auth`: whether the rejected request actually carried a credential on the wire.
    /// Defaults to `Unknown` (charge-the-budget behavior) for payloads from older peers.
    #[serde(default, skip_serializing_if = "SentCredential::is_unknown")]
    pub credential: SentCredential,
}

/// Coarse-grained classification of a sampling failure.
/// Intentionally narrow: context-window-exceeded has NO variant because the sampler lacks the tracked token counts to detect it reliably.
/// Do not "clean up" with `rename_all`.
#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, strum::AsRefStr, strum::IntoStaticStr,
)]
#[strum(serialize_all = "snake_case")]
pub enum SamplingErrorKind {
    Auth,
    Http,
    Api,
    Serialization,
    IdleTimeout,
    RateLimited,
    EmptyResponse,
    MaxTokensTruncation,
    DoomLoopDetected,
    /// The one deliberate exception to the "intentionally narrow" list above: a
    /// DETERMINISTIC wire control signal (`pause_turn`), not a heuristic. The
    /// dedicated kind is load-bearing — the L2-synthesized failure must survive
    /// the `SamplingErrorInfo` round-trip as its typed non-retryable variant or
    /// the retry classifier treats it as a transient 5xx and re-sends
    /// (apex-ayl.49 N1; the SDD F1 `Api`-kind mapping was proven unable to
    /// deliver N1 — deviation recorded in the driver report).
    UnsupportedStopControl,
    /// A server-tool turn ended without a safe completion; never retry.
    IncompleteTurn,
}
/// [`SamplingErrorKind::from_str`] error: the wire string matched no known kind (a newer peer's kind); callers degrade to untyped via `.ok()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownSamplingErrorKind;

/// Inverse of [`SamplingErrorKind::as_str`]; the round-trip test exercises both maps for every listed variant.
impl std::str::FromStr for SamplingErrorKind {
    type Err = UnknownSamplingErrorKind;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "auth" => Self::Auth,
            "http" => Self::Http,
            "api" => Self::Api,
            "serialization" => Self::Serialization,
            "idle_timeout" => Self::IdleTimeout,
            "rate_limited" => Self::RateLimited,
            "empty_response" => Self::EmptyResponse,
            "max_tokens_truncation" => Self::MaxTokensTruncation,
            "doom_loop_detected" => Self::DoomLoopDetected,
            "unsupported_stop_control" => Self::UnsupportedStopControl,
            "incomplete_turn" => Self::IncompleteTurn,
            _ => return Err(UnknownSamplingErrorKind),
        })
    }
}

impl From<&SamplingError> for SamplingErrorInfo {
    fn from(err: &SamplingError) -> Self {
        let is_retryable = err.is_retryable();
        let message = err.to_string();

        let (kind, status_code, retry_after_secs, model_metadata) = match err {
            SamplingError::Auth { .. } => (SamplingErrorKind::Auth, None, None, None),
            SamplingError::InvalidConfiguration(_) | SamplingError::MtlsConfiguration(_) => {
                (SamplingErrorKind::Api, None, None, None)
            }
            SamplingError::Http(_) => (SamplingErrorKind::Http, None, None, None),
            SamplingError::Serialization(_) => (SamplingErrorKind::Serialization, None, None, None),
            SamplingError::Api {
                status,
                model_metadata,
                retry_after_secs,
                ..
            } => {
                let kind = if err.is_rate_limited() {
                    SamplingErrorKind::RateLimited
                } else {
                    SamplingErrorKind::Api
                };
                (
                    kind,
                    Some(status.as_u16()),
                    *retry_after_secs,
                    model_metadata.clone(),
                )
            }
            SamplingError::EventStreamError(_) => (SamplingErrorKind::Http, None, None, None),
            SamplingError::StreamError { .. } => (SamplingErrorKind::Api, None, None, None),
            SamplingError::IdleTimeout { .. } => (SamplingErrorKind::IdleTimeout, None, None, None),
            SamplingError::EmptyResponse { .. } => {
                (SamplingErrorKind::EmptyResponse, None, None, None)
            }
            SamplingError::MaxTokensTruncation => {
                (SamplingErrorKind::MaxTokensTruncation, None, None, None)
            }
            SamplingError::DoomLoopDetected { .. } => {
                (SamplingErrorKind::DoomLoopDetected, None, None, None)
            }
            // Local pre-HTTP cap violation: no wire status — same house
            // pattern as the other local configuration errors.
            SamplingError::RequestValidation(_) => (SamplingErrorKind::Api, None, None, None),
            SamplingError::IncompleteTurn { .. } => {
                (SamplingErrorKind::IncompleteTurn, None, None, None)
            }
            // Unsupported stop control (pause_turn): a DEDICATED kind (no wire
            // status). The dedicated kind is what keeps `synthesize_from_info`
            // (request_task.rs) from collapsing this L2-synthesized terminal
            // into a generic retryable `Api { 500 }` — see the variant doc.
            SamplingError::UnsupportedStopControl { .. } => (
                SamplingErrorKind::UnsupportedStopControl,
                None,
                None,
                None,
            ),
        };

        let empty_response_context = match err {
            SamplingError::EmptyResponse { context } => Some(context.clone()),
            _ => None,
        };
        let (doom_loop_triggers, doom_loop_aborted_at_chunk) = match err {
            SamplingError::DoomLoopDetected {
                triggers,
                aborted_at_chunk,
            } => (Some(triggers.clone()), *aborted_at_chunk),
            _ => (None, None),
        };
        let credential = match err {
            SamplingError::Auth { credential, .. } => *credential,
            _ => SentCredential::Unknown,
        };
        let error_code = match err {
            SamplingError::Api { error_code, .. } => error_code.clone(),
            SamplingError::StreamError {
                code, error_type, ..
            } if err.is_policy_refusal() => code
                .as_ref()
                .filter(|c| c.is_policy_refusal())
                .cloned()
                .or_else(|| Some(xai_grok_sampling_types::ApiErrorCode::parse(error_type))),
            SamplingError::StreamError { code, .. } => code.clone(),
            _ => None,
        };

        Self {
            kind,
            status_code,
            message,
            should_retry: err.should_retry_header(),
            error_code,
            is_retryable,
            retry_after_secs,
            model_metadata,
            empty_response_context,
            doom_loop_triggers,
            doom_loop_aborted_at_chunk,
            credential,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;
    use xai_grok_sampling_types::ApiErrorCode;

    #[test]
    fn from_sampling_error_carries_should_retry_header() {
        let err = SamplingError::Api {
            status: StatusCode::from_u16(529).expect("valid status"),
            message: "Overloaded".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: Some(false),
            error_code: None,
        };
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.should_retry, Some(false));

        // Non-Api variants have no header
        let stream_err = SamplingError::StreamError {
            error_type: "overloaded_error".into(),
            message: "Overloaded".into(),
            code: None,
        };
        assert_eq!(SamplingErrorInfo::from(&stream_err).should_retry, None);
    }

    #[test]
    fn from_sampling_error_carries_error_code() {
        let api = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "bad image".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: Some(ApiErrorCode::InvalidImage),
        };
        assert_eq!(
            SamplingErrorInfo::from(&api).error_code,
            Some(ApiErrorCode::InvalidImage)
        );

        let stream = SamplingError::StreamError {
            error_type: "invalid_request_error".into(),
            message: "bad image".into(),
            code: Some(ApiErrorCode::InvalidImage),
        };
        assert_eq!(
            SamplingErrorInfo::from(&stream).error_code,
            Some(ApiErrorCode::InvalidImage)
        );

        // Non-wire variants carry none.
        assert_eq!(
            SamplingErrorInfo::from(&SamplingError::auth_unknown("x")).error_code,
            None
        );
    }

    #[test]
    fn auth_variant_classified_as_auth() {
        let err = SamplingError::auth_unknown("bad token");
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Auth);
        assert_eq!(info.status_code, None);
        assert!(!info.is_retryable);
        assert_eq!(info.retry_after_secs, None);
        assert!(info.model_metadata.is_none());
        assert!(info.message.contains("bad token"));
    }

    /// A payload from a peer that predates `credential` must still parse, defaulting to `Unknown` (charge-the-budget behavior).
    #[test]
    fn info_without_credential_field_deserializes_to_unknown() {
        let info: SamplingErrorInfo = serde_json::from_str(
            r#"{"kind":"Auth","status_code":401,"message":"x","is_retryable":false,
                "retry_after_secs":null,"model_metadata":null}"#,
        )
        .unwrap();
        assert_eq!(info.credential, SentCredential::Unknown);
    }

    #[test]
    fn invalid_configuration_classified_as_api() {
        let err = SamplingError::InvalidConfiguration("missing model");
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Api);
        assert_eq!(info.status_code, None);
        assert!(!info.is_retryable);
    }

    #[test]
    fn serialization_variant_classified_as_serialization() {
        let json_err = serde_json::from_str::<i32>("not a number").unwrap_err();
        let err: SamplingError = json_err.into();
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Serialization);
        assert!(!info.is_retryable);
    }

    #[test]
    fn api_500_classified_as_api_and_retryable() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "boom".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
        };
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Api);
        assert_eq!(info.status_code, Some(500));
        assert!(info.is_retryable, "5xx should be retryable");
    }

    #[test]
    fn api_429_classified_as_rate_limited_and_extracts_retry_after() {
        let err = SamplingError::Api {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "slow down".into(),
            model_metadata: None,
            retry_after_secs: Some(15),
            should_retry: None,
            error_code: None,
        };
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::RateLimited);
        assert_eq!(info.status_code, Some(429));
        assert_eq!(info.retry_after_secs, Some(15));
        assert!(info.is_retryable, "429 should be retryable");
    }

    #[test]
    fn api_400_classified_as_api_and_not_retryable() {
        let err = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "context window exceeded".into(),
            model_metadata: Some(ResponseModelMetadata {
                context_window: Some(8000),
                ..Default::default()
            }),
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
        };
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Api);
        assert_eq!(info.status_code, Some(400));
        assert!(!info.is_retryable, "4xx (non-429) should not be retryable");
        let metadata = info.model_metadata.expect("metadata preserved");
        assert_eq!(metadata.context_window, Some(8000));
    }

    #[test]
    fn event_stream_error_classified_as_http_and_retryable() {
        let err = SamplingError::EventStreamError("conn reset".into());
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Http);
        assert!(info.is_retryable);
    }

    #[test]
    fn stream_error_classified_as_api_and_retryable() {
        let err = SamplingError::StreamError {
            error_type: "server_error".into(),
            message: "transient".into(),
            code: None,
        };
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::Api);
        assert_eq!(info.status_code, None);
        assert!(info.is_retryable, "stream errors should be retryable");
    }

    #[test]
    fn idle_timeout_classified_as_idle_timeout_and_not_retryable() {
        let err = SamplingError::IdleTimeout { elapsed_secs: 300 };
        let info = SamplingErrorInfo::from(&err);
        assert_eq!(info.kind, SamplingErrorKind::IdleTimeout);
        assert!(!info.is_retryable);
        assert!(info.message.contains("300s"));
    }

    #[test]
    fn error_kind_wire_string_round_trips_for_every_variant() {
        use SamplingErrorKind::*;
        let all = [
            Auth,
            Http,
            Api,
            Serialization,
            IdleTimeout,
            RateLimited,
            EmptyResponse,
            MaxTokensTruncation,
            DoomLoopDetected,
            UnsupportedStopControl,
            IncompleteTurn,
        ];
        for kind in all {
            // Exhaustive match, no `_` arm: a new variant refuses to compile this test until an arm is added
            // That failure is the reminder to also extend `all` and `from_str`
            // Only variants listed in `all` are round-trip-checked; the compiler cannot force those two edits
            match kind {
                Auth | Http | Api | Serialization | IdleTimeout | RateLimited | EmptyResponse
                | MaxTokensTruncation
                | DoomLoopDetected
                | UnsupportedStopControl
                | IncompleteTurn => {}
            }
            assert_eq!(kind.as_ref().parse(), Ok(kind));
        }
        assert_eq!(
            "nope".parse::<SamplingErrorKind>(),
            Err(UnknownSamplingErrorKind)
        );
    }

    /// The shell's ownership gate admits or drops an event purely by `request_id()`; a search
    /// event carrying the wrong id would open or close a card on the wrong turn. The two events
    /// carry different ids so neither arm can borrow the other's.
    #[test]
    fn tool_search_events_report_their_own_request_id() {
        let call_request = RequestId::from("search-call-request");
        let completion_request = RequestId::from("search-completion-request");
        let call = SamplingEvent::ToolSearchCallReceived {
            request_id: call_request.clone(),
            call_id: "call_1".to_string(),
            query: "deploy the canary".to_string(),
            limit: 5,
        };
        let completion = SamplingEvent::ToolSearchCompleted {
            request_id: completion_request.clone(),
            call_id: "call_1".to_string(),
            result_count: 2,
            status: ToolSearchStatus::Completed,
        };
        assert_eq!(call.request_id(), &call_request);
        assert_eq!(completion.request_id(), &completion_request);
    }
}
