//! HTTP client for the xAI sampling APIs.
//!
//! Owns the `reqwest::Client`, default request headers, and per-method defaults.
//! Talks to three backend shapes:
//!
//! * Chat Completions (`/chat/completions`)
//! * Responses API (`/responses`)
//! * Anthropic Messages API (`/messages`)
//!
//! All trace-upload and URL-based header injection is intentionally *not* here.
//! The session puts per-request headers (proxy auth, OTel context, etc.) into [`SamplerConfig::extra_headers`] before constructing the client.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use indexmap::IndexMap;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue,
    USER_AGENT,
};
use serde::Serialize;
use tracing::Instrument;

use xai_grok_sampling_types::conversation::native_search_history::{
    NativeFinalCarrier, NativeHistoryBoundary, NativeHistoryCapture, NativeHistoryExecution,
    NativeHistoryRequestContext, NativeHistoryRequirement, NativeHistoryVersions,
    NativeHistoryWriteAuthority, NativeLineage, NativePlanRefusal, NativeReplayDialect,
    NativeReplayDomain,
};
use xai_grok_sampling_types::error::{
    parse_error_code, parse_error_retry_delay, try_parse_stream_error,
    user_facing_api_error_message,
};
use xai_grok_sampling_types::gemini::{FinishReason, GenerateContentResponse, UsageMetadata};
use xai_grok_sampling_types::request_validation::{
    EncodedMessagesRequest, NativeHistoryRequest, RequestValidationError,
    check_native_history_request, validate_native_messages_send,
};
use xai_grok_sampling_types::interactions::{InteractionResponse, InteractionsSseEvent};
use xai_grok_sampling_types::{
    ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse, ConversationRequest,
    ConversationResponse, CreateResponseWrapper, DEFAULT_EXACT_REPETITION_MIN_TOKENS,
    DOOM_LOOP_CHECK_HEADER, EXACT_REPETITION_CHECK_HEADER, GenerateContentRequestWrapper,
    InteractionsRequestWrapper, MessagesRequestWrapper, ReasoningEffort, ResponseModelMetadata,
    Result, SamplingError, SentCredential, build_generate_content_request,
    build_interactions_stream_request, is_check_event, messages, rs,
};

use crate::config::{AuthScheme, OriginClientInfo, RequestCompression, SamplerConfig};
use crate::events::SamplingErrorInfo;
use crate::provider::{
    DAnchorState, MultiAgentModeAnchor, ResponsesWireDialect,
    responses_wire_dialect_for_model_family,
};
use crate::request_compression::{compress_body, should_compress};
use crate::span_timing::{ERROR, STATUS_CODE, SUCCESS, StreamSpanTiming};
use crate::stream_classify::{
    chat_chunk_class, generate_content_chunk_class, interactions_event_class, message_event_class,
    responses_stream_item_class,
};
use crate::types::ResponsesStreamItem;
use xai_grok_auth::bearer_suffix;

#[path = "responses_wire.rs"]
mod responses_wire;

pub use xai_grok_sampling_types::ApiBackend;

const STOP_EXTENSION_DIAGNOSTIC: &[u8] = b"\"[REDACTED_STOP_EXTENSION]\"";
const UNPROJECTABLE_STOP_DIAGNOSTIC: &str = "[UNAVAILABLE: unprojectable sensitive stop metadata]";

enum MessageDiagnostic<'a> {
    Unchanged(&'a [u8]),
    Masked(Vec<u8>),
    Unprojectable(&'static str),
}

impl MessageDiagnostic<'_> {
    fn unavailable_reason(&self) -> Option<&'static str> {
        match self {
            Self::Unchanged(_) | Self::Masked(_) => None,
            Self::Unprojectable(reason) => Some(reason),
        }
    }
}

impl std::fmt::Display for MessageDiagnostic<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut bytes = match self {
            Self::Unchanged(bytes) => *bytes,
            Self::Masked(bytes) => bytes.as_slice(),
            Self::Unprojectable(_) => return formatter.write_str(UNPROJECTABLE_STOP_DIAGNOSTIC),
        };
        loop {
            match std::str::from_utf8(bytes) {
                Ok(text) => return formatter.write_str(text),
                Err(error) => {
                    let valid = bytes.get(..error.valid_up_to()).ok_or(std::fmt::Error)?;
                    formatter
                        .write_str(std::str::from_utf8(valid).map_err(|_| std::fmt::Error)?)?;
                    formatter.write_str("\u{fffd}")?;
                    let Some(invalid_len) = error.error_len() else {
                        return Ok(());
                    };
                    let next = error
                        .valid_up_to()
                        .checked_add(invalid_len)
                        .ok_or(std::fmt::Error)?;
                    bytes = bytes.get(next..).ok_or(std::fmt::Error)?;
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum DiagnosticPath {
    Root,
    Envelope,
    StopDetails,
}

impl DiagnosticPath {
    fn relevant_keys(self) -> &'static [&'static str] {
        match self {
            Self::Root => &["message", "delta", "stop_details"],
            Self::Envelope => &["stop_details"],
            Self::StopDetails => &["fallback_credit_token"],
        }
    }

    fn child(self, key: &str) -> Option<Self> {
        match (self, key) {
            (Self::Root, "message" | "delta") => Some(Self::Envelope),
            (Self::Root | Self::Envelope, "stop_details") => Some(Self::StopDetails),
            _ => None,
        }
    }
}

type DiagnosticScanResult<T> = std::result::Result<T, &'static str>;

#[derive(PartialEq, Eq)]
enum DiagnosticExtent {
    Complete,
    Truncated,
}

struct DiagnosticSpanScanner<'a> {
    input: &'a [u8],
    offset: usize,
    spans: Vec<std::ops::Range<usize>>,
}

fn diagnostic_key_may_match(raw: &[u8], keys: &[&str]) -> bool {
    let mut remaining = raw.get(1..).unwrap_or_default();
    let mut prefix = Vec::new();
    while let Some((&byte, rest)) = remaining.split_first() {
        remaining = rest;
        let decoded = match byte {
            b'"' => return keys.iter().any(|key| key.as_bytes() == prefix),
            b'\\' => {
                let Some((&escape, rest)) = remaining.split_first() else {
                    return true;
                };
                remaining = rest;
                match escape {
                    b'u' => {
                        let Some((digits, rest)) = remaining.split_at_checked(4) else {
                            return true;
                        };
                        let mut code = 0_u16;
                        for digit in digits {
                            let Some(value) = char::from(*digit).to_digit(16) else {
                                return true;
                            };
                            code = (code << 4) | value as u16;
                        }
                        remaining = rest;
                        if code > 0x7f {
                            return false;
                        }
                        code as u8
                    }
                    b'"' | b'\\' | b'/' => escape,
                    b'b' => 8,
                    b'f' => 12,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    _ => return true,
                }
            }
            0x80..=0xff => return true,
            byte => byte,
        };
        prefix.push(decoded);
        if !keys.iter().any(|key| key.as_bytes().starts_with(&prefix)) {
            return false;
        }
    }
    true
}

impl DiagnosticSpanScanner<'_> {
    fn skip_space(&mut self) {
        while self
            .input
            .get(self.offset)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        {
            self.offset += 1;
        }
    }

    fn skip_string(&mut self) -> DiagnosticExtent {
        self.offset += 1;
        while let Some(byte) = self.input.get(self.offset) {
            self.offset += 1;
            match byte {
                b'"' => return DiagnosticExtent::Complete,
                b'\\' if self.offset < self.input.len() => self.offset += 1,
                _ => {}
            }
        }
        DiagnosticExtent::Truncated
    }

    fn skip_value(&mut self) -> DiagnosticScanResult<DiagnosticExtent> {
        match self.input.get(self.offset) {
            Some(b'"') => Ok(self.skip_string()),
            Some(b'{' | b'[') => {
                let mut closes = [0_u8; 128];
                let mut depth = 0;
                while let Some(byte) = self.input.get(self.offset) {
                    match byte {
                        b'"' => {
                            if self.skip_string() == DiagnosticExtent::Truncated {
                                return Ok(DiagnosticExtent::Truncated);
                            }
                            continue;
                        }
                        b'{' | b'[' => {
                            let slot = closes.get_mut(depth).ok_or("container_depth_unresolved")?;
                            *slot = if *byte == b'{' { b'}' } else { b']' };
                            depth += 1;
                        }
                        b'}' | b']' => {
                            let next = depth.checked_sub(1).ok_or("unbalanced_container")?;
                            if closes.get(next) != Some(byte) {
                                return Err("unbalanced_container");
                            }
                            depth = next;
                            if depth == 0 {
                                self.offset += 1;
                                return Ok(DiagnosticExtent::Complete);
                            }
                        }
                        _ => {}
                    }
                    self.offset += 1;
                }
                Ok(DiagnosticExtent::Truncated)
            }
            _ => {
                while let Some(byte) = self.input.get(self.offset) {
                    match byte {
                        b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']' => break,
                        b'"' | b'{' | b'[' => return Err("ambiguous_value_boundary"),
                        _ => self.offset += 1,
                    }
                }
                Ok(DiagnosticExtent::Complete)
            }
        }
    }
}

impl DiagnosticSpanScanner<'_> {
    // Only the three protocol envelope levels recurse; other subtrees are skipped.
    fn scan_object(&mut self, path: DiagnosticPath) -> DiagnosticScanResult<()> {
        self.offset += 1;
        loop {
            self.skip_space();
            match self.input.get(self.offset) {
                None => return Ok(()),
                Some(b'}') => {
                    self.offset += 1;
                    return Ok(());
                }
                Some(b',') => {
                    self.offset += 1;
                    continue;
                }
                Some(b'"') => {}
                _ => return Err("ambiguous_object_member"),
            }
            let key_start = self.offset;
            self.skip_string();
            let raw_key = self
                .input
                .get(key_start..self.offset)
                .ok_or("invalid_key_offset")?;
            let key = match serde_json::from_slice::<String>(raw_key) {
                Ok(key) => key,
                Err(_) if !diagnostic_key_may_match(raw_key, path.relevant_keys()) => String::new(),
                Err(_) => {
                    return Err(if std::str::from_utf8(raw_key).is_err() {
                        "invalid_relevant_key_utf8"
                    } else {
                        "ambiguous_relevant_key"
                    });
                }
            };
            self.skip_space();
            match self.input.get(self.offset) {
                Some(b':') => self.offset += 1,
                None => return Ok(()),
                _ if matches!(path, DiagnosticPath::StopDetails)
                    && key == "fallback_credit_token" =>
                {
                    return Err("ambiguous_selected_member_separator");
                }
                _ => return Err("ambiguous_member_separator"),
            }
            self.skip_space();
            let start = self.offset;
            if matches!(path, DiagnosticPath::StopDetails) && key == "fallback_credit_token" {
                let extent = self.skip_value().map_err(|reason| match reason {
                    "unbalanced_container" => "unbalanced_selected_value",
                    "container_depth_unresolved" => "selected_container_depth_unresolved",
                    "ambiguous_value_boundary" => "ambiguous_selected_value",
                    reason => reason,
                })?;
                if extent == DiagnosticExtent::Truncated || start == self.offset {
                    return Err("truncated_selected_value");
                }
                let end = self.offset;
                self.skip_space();
                let value = self.input.get(start..end).ok_or("invalid_value_offset")?;
                if !matches!(value.first(), Some(b'"' | b'{' | b'['))
                    && !matches!(self.input.get(self.offset), None | Some(b',' | b'}' | b']'))
                    && serde_json::from_slice::<serde::de::IgnoredAny>(value).is_err()
                {
                    return Err("ambiguous_selected_value");
                }
                if value != b"null" {
                    self.spans
                        .try_reserve(1)
                        .map_err(|_| "projection_capacity")?;
                    self.spans.push(start..end);
                }
            } else if let Some(child) = path.child(&key)
                && self.input.get(self.offset) == Some(&b'{')
            {
                self.scan_object(child)?;
            } else {
                self.skip_value()?;
            }
            self.skip_space();
            match self.input.get(self.offset) {
                Some(b',' | b'}' | b'"') | None => {}
                _ => return Err("ambiguous_object_boundary"),
            }
        }
    }
}

impl<'a> DiagnosticSpanScanner<'a> {
    fn project(mut self) -> DiagnosticScanResult<MessageDiagnostic<'a>> {
        self.skip_space();
        let scanned = if self.input.get(self.offset) == Some(&b'{') {
            self.scan_object(DiagnosticPath::Root)
        } else {
            self.skip_value().map(|_| ())
        };
        let scanned = scanned.and_then(|()| {
            self.skip_space();
            if self.offset == self.input.len() {
                Ok(())
            } else {
                Err("ambiguous_trailing_input")
            }
        });
        if let Err(reason) = scanned {
            let ordinary_structure = matches!(
                reason,
                "ambiguous_object_member"
                    | "ambiguous_member_separator"
                    | "ambiguous_object_boundary"
                    | "unbalanced_container"
                    | "container_depth_unresolved"
                    | "ambiguous_value_boundary"
                    | "ambiguous_trailing_input"
            );
            if !ordinary_structure || self.remainder_may_contain_stop_token() {
                return Err(reason);
            }
        }
        if self.spans.is_empty() {
            return Ok(MessageDiagnostic::Unchanged(self.input));
        }
        let mut length = self.input.len();
        for span in &self.spans {
            length = length
                .checked_sub(span.len())
                .and_then(|length| length.checked_add(STOP_EXTENSION_DIAGNOSTIC.len()))
                .ok_or("projection_size_overflow")?;
        }
        let mut output = Vec::new();
        output
            .try_reserve_exact(length)
            .map_err(|_| "projection_capacity")?;
        let mut copied = 0;
        for span in self.spans {
            output.extend_from_slice(
                self.input
                    .get(copied..span.start)
                    .ok_or("invalid_copy_offset")?,
            );
            output.extend_from_slice(STOP_EXTENSION_DIAGNOSTIC);
            copied = span.end;
        }
        output.extend_from_slice(self.input.get(copied..).ok_or("invalid_copy_offset")?);
        Ok(MessageDiagnostic::Masked(output))
    }
}

fn message_diagnostic(input: &[u8]) -> MessageDiagnostic<'_> {
    DiagnosticSpanScanner {
        input,
        offset: 0,
        spans: Vec::new(),
    }
    .project()
    .unwrap_or_else(MessageDiagnostic::Unprojectable)
}

impl DiagnosticSpanScanner<'_> {
    // After an ordinary structural error, only the unindexed suffix remains uncertain.
    fn remainder_may_contain_stop_token(&mut self) -> bool {
        const KEY: &[u8] = b"fallback_credit_token";
        while let Some(byte) = self.input.get(self.offset) {
            if *byte == b'"' {
                let start = self.offset;
                self.skip_string();
                let Some(raw) = self.input.get(start..self.offset) else {
                    return true;
                };
                if diagnostic_key_may_match(raw, &["fallback_credit_token"]) {
                    return true;
                }
            } else if byte.is_ascii_alphanumeric() || *byte == b'_' {
                let start = self.offset;
                while self
                    .input
                    .get(self.offset)
                    .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                {
                    self.offset += 1;
                }
                let Some(atom) = self.input.get(start..self.offset) else {
                    return true;
                };
                if KEY.starts_with(atom) {
                    return true;
                }
            } else if *byte == b'\\' || !byte.is_ascii() {
                return true;
            } else {
                self.offset += 1;
            }
        }
        false
    }
}

fn serde_diagnostic_detail(error: &serde_json::Error) -> String {
    let rendered = error.to_string();
    let location = format!(" at line {} column {}", error.line(), error.column());
    rendered
        .strip_suffix(&location)
        .unwrap_or(&rendered)
        .to_owned()
}

fn fixed_serde_diagnostic_detail(detail: &str) -> Option<&'static str> {
    // These serde syntax/EOF reasons contain no payload-derived value detail.
    const REASONS: &[&str] = &[
        "EOF while parsing a list",
        "EOF while parsing an object",
        "EOF while parsing a string",
        "EOF while parsing a value",
        "expected `:`",
        "expected `,` or `]`",
        "expected `,` or `}`",
        "expected ident",
        "expected value",
        "invalid escape",
        "invalid number",
        "number out of range",
        "invalid unicode code point",
        "control character (\\u0000-\\u001F) found while parsing a string",
        "key must be a string",
        "lone leading surrogate in hex escape",
        "unexpected end of hex escape",
        "trailing characters",
        "trailing comma",
        "recursion limit exceeded",
    ];
    REASONS.iter().copied().find(|reason| *reason == detail)
}

fn reflected_serde_diagnostic_detail(primary: &str, safe: &str) -> Option<String> {
    let (_, primary_expected) = primary.rsplit_once(", expected ")?;
    let (_, safe_expected) = safe.rsplit_once(", expected ")?;
    if primary_expected != safe_expected || !safe.contains("[REDACTED_STOP_EXTENSION]") {
        return None;
    }
    [
        "invalid type: string ",
        "invalid value: string ",
        "unknown variant ",
    ]
    .into_iter()
    .any(|prefix| primary.starts_with(prefix) && safe.starts_with(prefix))
    .then(|| safe.to_owned())
}

impl MessageDiagnostic<'_> {
    fn error_view<T: serde::de::DeserializeOwned>(&self, primary: &serde_json::Error) -> String {
        if matches!(self, Self::Unchanged(_)) {
            return primary.to_string();
        }
        let primary_detail = serde_diagnostic_detail(primary);
        let safe_detail = match self {
            Self::Masked(bytes) => serde_json::from_slice::<T>(bytes).err().and_then(|safe| {
                if safe.classify() != primary.classify() {
                    return None;
                }
                let detail = serde_diagnostic_detail(&safe);
                if detail == primary_detail {
                    Some(detail)
                } else {
                    reflected_serde_diagnostic_detail(&primary_detail, &detail)
                }
            }),
            Self::Unchanged(_) | Self::Unprojectable(_) => None,
        };
        let detail = safe_detail
            .or_else(|| fixed_serde_diagnostic_detail(&primary_detail).map(str::to_owned))
            .unwrap_or_else(|| {
                format!(
                    "[UNAVAILABLE: sensitive stop-metadata error detail] ({:?})",
                    primary.classify()
                )
            });
        if primary.line() == 0 && primary.column() == 0 {
            detail
        } else {
            format!(
                "{detail} at line {} column {}",
                primary.line(),
                primary.column()
            )
        }
    }
}

pub(crate) fn parse_messages_stream_event(
    data: &str,
) -> Result<crate::messages_continuation::MessagesStreamFrame> {
    if let Some(stream_error) = try_parse_stream_error(data) {
        return Err(stream_error);
    }
    let event = serde_json::from_str::<messages::MessageStreamEvent>(data).map_err(|e| {
        if tracing::enabled!(tracing::Level::ERROR) {
            let diagnostic = message_diagnostic(data.as_bytes());
            let error = diagnostic.error_view::<messages::MessageStreamEvent>(&e);
            tracing::error!(
                error = %error,
                raw_data = %diagnostic,
                stop_metadata_projection = diagnostic.unavailable_reason(),
                "Failed to deserialize MessageStreamEvent from stream"
            );
        }
        SamplingError::Serialization(e)
    })?;
    crate::messages_continuation::MessagesStreamFrame::decoded(event, data)
}

/// Parse one Gemini `streamGenerateContent` SSE `data:` payload. A mid-stream
/// `{"error": {...}}` envelope (the service's gRPC-status shape) surfaces as a
/// [`SamplingError::StreamError`] rather than a deserialization failure.
pub(crate) fn parse_generate_content_chunk(data: &str) -> Result<GenerateContentResponse> {
    if let Some(stream_error) =
        try_parse_stream_error(data).or_else(|| generate_content_error_body(data))
    {
        return Err(stream_error);
    }
    serde_json::from_str::<GenerateContentResponse>(data).map_err(|e| {
        tracing::error!(
            error = %e,
            raw_data = %SamplingClient::body_preview(data.as_bytes()),
            "Failed to deserialize GenerateContentResponse from stream"
        );
        SamplingError::Serialization(e)
    })
}

/// Decode a 2xx Gemini body that did NOT arrive as an event stream into the
/// chunk sequence the SSE decoder would have produced. Two proxy shapes land
/// here: a LiteLLM guardrail block, relayed as HTTP 200 with a JSON error
/// envelope (`{"error": {"type": "content_filter", ...}}`), and a proxy that
/// dropped `alt=sse` and answered with the unary object or the JSON array of
/// `GenerateContentResponse` chunks. Fed to `eventsource()` these bodies
/// carry no `data:` line, so the stream ended as a silent truncation.
pub(crate) fn decode_generate_content_json_body(
    bytes: &[u8],
) -> Vec<Result<GenerateContentResponse>> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text.trim_start_matches('\u{feff}').trim(),
        Err(e) => {
            return vec![Err(SamplingError::EventStreamError(format!(
                "non-UTF-8 generateContent response body: {e}"
            )))];
        }
    };
    if text.starts_with('[') {
        return match serde_json::from_str::<Vec<serde_json::Value>>(text) {
            Ok(chunks) if chunks.is_empty() => vec![Err(SamplingError::EventStreamError(
                "generateContent response body was an empty JSON array".to_owned(),
            ))],
            Ok(chunks) => chunks
                .into_iter()
                .map(|chunk| {
                    let json = serde_json::to_string(&chunk)?;
                    parse_generate_content_chunk(&json)
                })
                .collect(),
            Err(e) => {
                tracing::error!(
                    error = %e,
                    raw_data = %SamplingClient::body_preview(bytes),
                    "Failed to deserialize a generateContent JSON array"
                );
                vec![Err(SamplingError::Serialization(e))]
            }
        };
    }
    vec![parse_generate_content_chunk(text)]
}

/// Keep the HTTP transport cause distinct from UTF-8 and SSE framing errors.
fn sse_error(error: eventsource_stream::EventStreamError<reqwest::Error>) -> SamplingError {
    match error {
        eventsource_stream::EventStreamError::Transport(error) => SamplingError::Http(error),
        other => SamplingError::EventStreamError(other.to_string()),
    }
}

/// Parse one Gemini `/v1beta/interactions` SSE `data:` payload.
///
/// Deserializes `InteractionsSseEvent` before falling back to generic `try_parse_stream_error`
/// so first-party `{"event_type": "error", "error": {"code": "...", "message": "..."}}` frames
/// reach `stream_interactions` with their Interactions error code preserved.
pub(crate) fn parse_interactions_event(
    event_name: &str,
    data: &str,
) -> Result<InteractionsSseEvent> {
    match serde_json::from_str::<InteractionsSseEvent>(data) {
        Ok(mut parsed) => {
            retain_interactions_policy(&mut parsed, data);
            if parsed.event_type.is_empty() && !event_name.is_empty() {
                parsed.event_type = event_name.to_owned();
            }
            if parsed.event_type.is_empty() && parsed.error.is_some() {
                parsed.event_type = "error".to_owned();
            }
            if !parsed.event_type.is_empty()
                || parsed.step.is_some()
                || parsed.delta.is_some()
                || parsed.interaction.is_some()
                || parsed.error.is_some()
            {
                return Ok(parsed);
            }
            if let Some(stream_error) = try_parse_stream_error(data) {
                return Err(stream_error);
            }
            Ok(parsed)
        }
        Err(e) => {
            if let Some(error) = policy_error(data).or_else(|| try_parse_stream_error(data)) {
                return Err(error);
            }
            tracing::error!(
                error = %e,
                raw_data = %SamplingClient::body_preview(data.as_bytes()),
                "Failed to deserialize InteractionsSseEvent from stream"
            );
            Err(SamplingError::Serialization(e))
        }
    }
}

/// The Interactions DTO retains code and message only. A provider may also
/// classify an error in type or status, including under the unary wrapper.
fn retain_interactions_policy(event: &mut InteractionsSseEvent, data: &str) {
    if (event.error.is_some()
        || event.interaction.as_ref().is_some_and(|i| i.error.is_some()))
        && let Some(SamplingError::StreamError { error_type, .. }) = policy_error(data)
    {
        event.error.get_or_insert_with(Default::default).code = Some(error_type);
    }
}

fn chat_policy_error(bytes: &[u8]) -> Option<SamplingError> {
    let value = serde_json::from_slice::<serde_json::Value>(bytes).ok()?;
    let refused = value.get("choices")?.as_array()?.iter().any(|choice| {
        choice.pointer("/delta/refusal").is_some_and(serde_json::Value::is_string)
            || choice.pointer("/message/refusal").is_some_and(serde_json::Value::is_string)
            || matches!(
                choice.get("finish_reason").and_then(serde_json::Value::as_str),
                Some("refusal" | "content_filter")
            )
    });
    refused.then(|| SamplingError::StreamError {
        error_type: "content_filter".into(),
        message: "Provider policy refusal".into(),
        code: None,
    })
}

fn policy_error(data: &str) -> Option<SamplingError> {
    let value = serde_json::from_str::<serde_json::Value>(data).ok()?;
    let code = structured_policy_code(&value)?;
    Some(SamplingError::StreamError {
        error_type: code.as_str().to_owned(),
        message: "Provider policy refusal".into(),
        code: Some(code),
    })
}

/// Decode a 2xx Interactions body that arrived as unary JSON rather than SSE
/// into a single `interaction.completed` (or `error`) event.
pub(crate) fn decode_interactions_json_body(bytes: &[u8]) -> Vec<Result<InteractionsSseEvent>> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text.trim_start_matches('\u{feff}').trim(),
        Err(e) => {
            return vec![Err(SamplingError::EventStreamError(format!(
                "non-UTF-8 interactions response body: {e}"
            )))];
        }
    };
    if let Ok(mut wrapped) = serde_json::from_str::<InteractionsSseEvent>(text)
        && wrapped.interaction.is_some()
    {
        retain_interactions_policy(&mut wrapped, text);
        if wrapped.event_type.is_empty() {
            wrapped.event_type = "interaction.completed".to_owned();
        }
        return vec![Ok(wrapped)];
    }
    if text.contains("\"error\"") && let Some(error) = policy_error(text) {
        return vec![Err(error)];
    }
    if let Ok(err_body) =
        serde_json::from_str::<xai_grok_sampling_types::interactions::InteractionErrorBody>(text)
        && (err_body.error.code.is_some() || err_body.error.message.is_some())
    {
        return vec![Ok(InteractionsSseEvent {
            event_type: "error".to_owned(),
            error: Some(err_body.error),
            ..Default::default()
        })];
    }
    if let Some(stream_error) = try_parse_stream_error(text) {
        return vec![Err(stream_error)];
    }
    match serde_json::from_str::<InteractionResponse>(text) {
        Ok(interaction) => vec![Ok(InteractionsSseEvent {
            event_type: "interaction.completed".to_owned(),
            interaction: Some(interaction),
            ..Default::default()
        })],
        Err(e) => {
            tracing::error!(
                error = %e,
                raw_data = %SamplingClient::body_preview(bytes),
                "Failed to deserialize unary InteractionResponse body"
            );
            vec![Err(SamplingError::Serialization(e))]
        }
    }
}

/// Inspect diagnostic envelopes before permissive response deserialization
/// can turn a proxy's `{"detail": ...}` into an empty successful chunk.
fn generate_content_error_body(text: &str) -> Option<SamplingError> {
    let parsed = xai_grok_sampling_types::provider_error::parse_provider_error_str(text)?;
    if parsed.message_is_markup() {
        return None;
    }
    let error_type = parsed
        .slug()
        .map(str::to_owned)
        .unwrap_or_else(|| "unknown".to_owned());
    let message = parsed.display_message();
    tracing::warn!(error_type, message, "generateContent diagnostic envelope");
    Some(SamplingError::StreamError {
        error_type,
        message,
        code: None,
    })
}

fn normalize_generate_content_usage(usage: &UsageMetadata) -> UsageMetadata {
    let completion = usage
        .candidates_token_count
        .saturating_add(usage.thoughts_token_count);
    let prompt = if usage.prompt_token_count > 0 {
        usage.prompt_token_count
    } else {
        usage.total_token_count.saturating_sub(completion)
    };
    UsageMetadata {
        prompt_token_count: prompt,
        total_token_count: if usage.total_token_count > 0 {
            usage.total_token_count
        } else {
            prompt.saturating_add(completion)
        },
        cached_content_token_count: usage.cached_content_token_count.min(prompt),
        ..usage.clone()
    }
}

fn accumulate_generate_content_usage(
    previous: &UsageMetadata,
    current: &UsageMetadata,
) -> UsageMetadata {
    // Apply missing-field fallbacks per hop, before their sums hide omissions.
    let previous = normalize_generate_content_usage(previous);
    let current = normalize_generate_content_usage(current);
    UsageMetadata {
        prompt_token_count: previous
            .prompt_token_count
            .saturating_add(current.prompt_token_count),
        candidates_token_count: previous
            .candidates_token_count
            .saturating_add(current.candidates_token_count),
        total_token_count: previous
            .total_token_count
            .saturating_add(current.total_token_count),
        thoughts_token_count: previous
            .thoughts_token_count
            .saturating_add(current.thoughts_token_count),
        cached_content_token_count: previous
            .cached_content_token_count
            .saturating_add(current.cached_content_token_count),
        tool_use_prompt_token_count: previous
            .tool_use_prompt_token_count
            .saturating_add(current.tool_use_prompt_token_count),
    }
}

/// Whether a response announces itself as an SSE stream. A missing header is
/// treated as a stream (the service always sets it; only a proxy swap of the
/// body shape is worth buffering for).
pub(crate) fn is_event_stream_response(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|ct| {
            ct.trim_start()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
        })
}

/// Append the Gemini SSE selector (`alt=sse`) to a request URL that may
/// already carry configured query parameters.
pub(crate) fn with_alt_sse(url: String) -> String {
    if url.contains("alt=sse") {
        url
    } else if url.contains('?') {
        format!("{url}&alt=sse")
    } else {
        format!("{url}?alt=sse")
    }
}

/// Process-level fallback for the `x-grok-client-identifier` header.
const DEFAULT_CLIENT_IDENTIFIER: &str = "grok-shell";

/// Product identifier baked into User-Agent strings.
const AGENT_PRODUCT: &str = "grok-shell";
const ANTHROPIC_DEFAULT_MAX_TOKENS: u32 = 128_000;
const RESPONSES_AUXILIARY_EVENT_TYPES: [&str; 2] = ["keepalive", "response.metadata"];
/// Feature-advertising header for Codex protocol extensions.
const X_CODEX_BETA_FEATURES_HEADER: &str = "x-codex-beta-features";
/// Header feature flag for remote compaction v2 over the streaming `/responses` endpoint.
const REMOTE_COMPACTION_V2_FEATURE: &str = "remote_compaction_v2";
/// Total-request ceiling for a compaction stream: 4x the open-grok default
/// idle timeout (300s). Compaction runs server-side over the whole history,
/// so it legitimately outlasts a normal turn's idle window.
const CODEX_REMOTE_COMPACTION_V2_TIMEOUT_SECS: u64 = 1200;

/// Every top-level event discriminator modeled by this async-openai build.
/// Only dialects with an explicit forward-compatibility policy may ignore a
/// type outside this list; malformed instances of a listed type stay fatal.
const RESPONSES_KNOWN_EVENT_TYPES: [&str; 49] = [
    "response.created",
    "response.in_progress",
    "response.completed",
    "response.failed",
    "response.incomplete",
    "response.output_item.added",
    "response.output_item.done",
    "response.content_part.added",
    "response.content_part.done",
    "response.output_text.delta",
    "response.output_text.done",
    "response.refusal.delta",
    "response.refusal.done",
    "response.function_call_arguments.delta",
    "response.function_call_arguments.done",
    "response.file_search_call.in_progress",
    "response.file_search_call.searching",
    "response.file_search_call.completed",
    "response.web_search_call.in_progress",
    "response.web_search_call.searching",
    "response.web_search_call.completed",
    "response.reasoning_summary_part.added",
    "response.reasoning_summary_part.done",
    "response.reasoning_summary_text.delta",
    "response.reasoning_summary_text.done",
    "response.reasoning_text.delta",
    "response.reasoning_text.done",
    "response.image_generation_call.completed",
    "response.image_generation_call.generating",
    "response.image_generation_call.in_progress",
    "response.image_generation_call.partial_image",
    "response.mcp_call_arguments.delta",
    "response.mcp_call_arguments.done",
    "response.mcp_call.completed",
    "response.mcp_call.failed",
    "response.mcp_call.in_progress",
    "response.mcp_list_tools.completed",
    "response.mcp_list_tools.failed",
    "response.mcp_list_tools.in_progress",
    "response.code_interpreter_call.in_progress",
    "response.code_interpreter_call.interpreting",
    "response.code_interpreter_call.completed",
    "response.code_interpreter_call_code.delta",
    "response.code_interpreter_call_code.done",
    "response.output_text.annotation.added",
    "response.queued",
    "response.custom_tool_call_input.delta",
    "response.custom_tool_call_input.done",
    "error",
];

/// Per-request `x-grok-*` headers. Empty values and absent optional fields are omitted.
struct GrokRequestHeaders<'a> {
    conv_id: &'a str,
    req_id: &'a str,
    model_id: &'a str,
    session_id: &'a str,
    turn_idx: Option<&'a str>,
    /// Turn-level resubmit attempt; the proxy counts retry traffic by it.
    transient_retry: Option<&'a str>,
    agent_id: &'a str,
    deployment_id: Option<&'a str>,
    user_id: Option<&'a str>,
}

impl GrokRequestHeaders<'_> {
    fn apply(
        &self,
        client: &SamplingClient,
        builder: reqwest::RequestBuilder,
    ) -> reqwest::RequestBuilder {
        if !client
            .provider
            .permits_header("x-grok-req-id", &client.base_url)
        {
            return builder;
        }
        let mut b = builder;
        for (name, value) in [
            ("x-grok-conv-id", self.conv_id),
            ("x-grok-req-id", self.req_id),
            ("x-grok-model-override", self.model_id),
            ("x-grok-session-id", self.session_id),
            ("x-grok-agent-id", self.agent_id),
        ] {
            if !value.is_empty() {
                b = b.header(name, value);
            }
        }
        if let Some(idx) = self.turn_idx.filter(|s| !s.is_empty()) {
            b = b.header("x-grok-turn-idx", idx);
        }
        if let Some(attempt) = self.transient_retry.filter(|s| !s.is_empty()) {
            b = b.header("x-grok-transient-retry", attempt);
        }
        if let Some(id) = self.deployment_id.filter(|s| !s.is_empty()) {
            b = b.header("x-grok-deployment-id", id);
        }
        if let Some(id) = self.user_id.filter(|s| !s.is_empty()) {
            b = b.header("x-grok-user-id", id);
        }
        b
    }
}

fn is_responses_auxiliary_event(event_name: &str, data: &str) -> bool {
    if RESPONSES_AUXILIARY_EVENT_TYPES.contains(&event_name) {
        return true;
    }
    if !RESPONSES_AUXILIARY_EVENT_TYPES
        .iter()
        .any(|event_type| data.contains(event_type))
    {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(data)
        .ok()
        .and_then(|value| {
            value
                .get("type")
                .and_then(serde_json::Value::as_str)
                .map(|event_type| RESPONSES_AUXILIARY_EVENT_TYPES.contains(&event_type))
        })
        .unwrap_or(false)
}

fn normalize_response_event_for_dialect(
    value: &mut serde_json::Value,
    dialect: ResponsesWireDialect,
    requested_model: &str,
) {
    let Some(mut event_type) = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    // xAI accepts `response.done` as its terminal spelling. Keep this alias
    // provider-scoped and translate it only at the typed SDK boundary.
    if dialect == ResponsesWireDialect::Xai && event_type == "response.done" {
        value["type"] = serde_json::Value::String("response.completed".to_owned());
        event_type = "response.completed".to_owned();
    }
    if !event_type.starts_with("response.")
        || !matches!(
            dialect,
            ResponsesWireDialect::Xai | ResponsesWireDialect::Codex
        )
    {
        return;
    }

    let Some(event) = value.as_object_mut() else {
        return;
    };
    event
        .entry("sequence_number")
        .or_insert(serde_json::Value::from(0));

    // LiteLLM's responses-compat synthesis omits `summary_index` on reasoning-summary
    // frames (OpenAI always sends it); the SDK's four summary event structs declare it
    // required (async-openai stream.rs). Default it for the same lenient-dialect scope
    // as `sequence_number` — no-op when present (never clobbered).
    if matches!(
        event_type.as_str(),
        "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
    ) {
        event
            .entry("summary_index")
            .or_insert(serde_json::Value::from(0));
    }

    // LiteLLM's gemini responses-compat adapter synthesizes Gemini thinking as a
    // `reasoning_text` content part whose payload field is `reasoning` (OpenAI's
    // `reasoning_text` part uses `text`); the SDK's `ReasoningTextContent` declares
    // `text` required. Default it for the same lenient-dialect scope as
    // `sequence_number` — no-op when present (never clobbered).
    if matches!(
        event_type.as_str(),
        "response.content_part.added" | "response.content_part.done"
    ) {
        if let Some(part) = event
            .get_mut("part")
            .and_then(serde_json::Value::as_object_mut)
        {
            if part.get("type").and_then(serde_json::Value::as_str) == Some("reasoning_text")
                && !part.contains_key("text")
            {
                let text = part
                    .get("reasoning")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_default();
                part.insert("text".to_owned(), serde_json::Value::String(text));
            }
        }
    }

    let status = match event_type.as_str() {
        "response.created" | "response.in_progress" => Some("in_progress"),
        "response.completed" => Some("completed"),
        "response.failed" => Some("failed"),
        "response.incomplete" => Some("incomplete"),
        "response.queued" => Some("queued"),
        _ => None,
    };
    let Some(status) = status else {
        return;
    };
    let Some(response) = event
        .get_mut("response")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };

    // xAI may echo the default text configuration as an empty object. The
    // SDK requires the otherwise implicit default format to be explicit.
    if let Some(text) = response
        .get_mut("text")
        .and_then(serde_json::Value::as_object_mut)
    {
        text.entry("format")
            .or_insert_with(|| serde_json::json!({"type": "text"}));
    }

    // Both compatible dialects may omit token-detail buckets from otherwise
    // complete usage. Populate only missing fields; supplied values (including
    // invalid nulls) remain untouched and therefore fail typed decoding.
    if let Some(usage) = response
        .get_mut("usage")
        .and_then(serde_json::Value::as_object_mut)
    {
        usage
            .entry("input_tokens")
            .or_insert(serde_json::Value::from(0));
        usage
            .entry("output_tokens")
            .or_insert(serde_json::Value::from(0));
        usage
            .entry("total_tokens")
            .or_insert(serde_json::Value::from(0));
        let input_details = usage
            .entry("input_tokens_details")
            .or_insert_with(|| serde_json::json!({}));
        if let Some(input_details) = input_details.as_object_mut() {
            input_details
                .entry("cached_tokens")
                .or_insert(serde_json::Value::from(0));
        }
        let output_details = usage
            .entry("output_tokens_details")
            .or_insert_with(|| serde_json::json!({}));
        if let Some(output_details) = output_details.as_object_mut() {
            output_details
                .entry("reasoning_tokens")
                .or_insert(serde_json::Value::from(0));
        }
    }

    if dialect != ResponsesWireDialect::Codex {
        return;
    }
    response
        .entry("created_at")
        .or_insert(serde_json::Value::from(0));
    response
        .entry("model")
        .or_insert_with(|| serde_json::Value::String(requested_model.to_owned()));
    response
        .entry("object")
        .or_insert_with(|| serde_json::Value::String("response".to_owned()));
    response
        .entry("output")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    response
        .entry("status")
        .or_insert_with(|| serde_json::Value::String(status.to_owned()));
}

/// async-openai 0.42.1 made `WebSearchToolCall.action` optional: an
/// action-less `web_search_call` frame now decodes on the strict pass and
/// short-circuits the salvage chain that used to backfill the sentinel
/// (`fill_missing_web_search_action` runs only after a failed strict parse).
/// Re-apply the same apex-ayl.77 contract on the Ok path of every decode:
/// an action-less call ingests with the empty-search sentinel
/// (`sentinel_web_search_action_json`, `{"type":"search","query":""}`), and
/// replay strips it again before the wire (`strip_sentinel_web_search_actions`).
fn backfill_actionless_web_search_action(event: &mut rs::ResponseStreamEvent) {
    let fill = |item: &mut rs::OutputItem| {
        let rs::OutputItem::WebSearchCall(ws) = item else {
            return;
        };
        if ws.action.is_none() {
            ws.action = Some(sentinel_web_search_action_typed());
        }
    };
    match event {
        rs::ResponseStreamEvent::ResponseOutputItemAdded(evt) => fill(&mut evt.item),
        rs::ResponseStreamEvent::ResponseOutputItemDone(evt) => fill(&mut evt.item),
        evt => {
            let response = match evt {
                rs::ResponseStreamEvent::ResponseCreated(e) => &mut e.response,
                rs::ResponseStreamEvent::ResponseInProgress(e) => &mut e.response,
                rs::ResponseStreamEvent::ResponseCompleted(e) => &mut e.response,
                rs::ResponseStreamEvent::ResponseFailed(e) => &mut e.response,
                rs::ResponseStreamEvent::ResponseIncomplete(e) => &mut e.response,
                _ => return,
            };
            for item in &mut response.output {
                fill(item);
            }
        }
    }
}

/// Typed mirror of [`xai_grok_sampling_types::sentinel_web_search_action_json`]
/// (`{"type":"search","query":""}`): built from the JSON literal itself so the
/// two can never drift. `query` is deprecated in 0.42.1 (superseded by
/// `queries`); the sentinel keeps the deprecated empty `query` so the byte pin
/// and the replay-strip classifier keep working unchanged.
fn sentinel_web_search_action_typed() -> rs::WebSearchToolCallAction {
    serde_json::from_value(xai_grok_sampling_types::sentinel_web_search_action_json())
        .expect("the JSON sentinel is a closed literal; it parses by construction")
}
fn deserialize_response_event_for_dialect(
    data: &str,
    dialect: ResponsesWireDialect,
    requested_model: &str,
) -> Result<Option<rs::ResponseStreamEvent>> {
    let first_err = match serde_json::from_str::<rs::ResponseStreamEvent>(data) {
        Ok(mut event) => {
            apply_terminal_event_overrides(&mut event, data);
            backfill_actionless_web_search_action(&mut event);
            return Ok(Some(event));
        }
        Err(error) => error,
    };
    let mut last_err = first_err;
    let Some(mut value) = serde_json::from_str::<serde_json::Value>(data).ok() else {
        tracing::error!(
            error = %last_err,
            raw_data = %data,
            "Failed to deserialize ResponseStreamEvent from stream"
        );
        return Err(SamplingError::Serialization(last_err));
    };
    let event_type = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    if let Some(error) = responses_policy_error(event_type.as_deref().unwrap_or_default(), &value) {
        return Err(error);
    }
    if let Some(event_type) = event_type.as_deref()
        && !RESPONSES_KNOWN_EVENT_TYPES.contains(&event_type)
        && dialect == ResponsesWireDialect::Codex
    {
        tracing::debug!(
            event_type,
            "skipping unknown Codex Responses event as a liveness-only frame"
        );
        return Ok(None);
    }

    normalize_response_event_for_dialect(&mut value, dialect, requested_model);

    // Strip tools that async_openai's rs::Tool can't deserialize (e.g., xAI-specific "x_search").
    // Instead of maintaining a hardcoded allowlist, try deserializing each tool entry; if it fails, drop it.
    if let Some(tools) = value
        .pointer_mut("/response/tools")
        .and_then(|v| v.as_array_mut())
    {
        tools.retain(|tool| serde_json::from_value::<rs::Tool>(tool.clone()).is_ok());
    }
    match serde_json::from_value::<rs::ResponseStreamEvent>(value.clone()) {
        Ok(mut event) => {
            apply_terminal_event_overrides(&mut event, data);
            backfill_actionless_web_search_action(&mut event);
            return Ok(Some(event));
        }
        Err(error) => last_err = error,
    }

    // Third-party OpenAI-compatible gateways (LiteLLM, Vertex passthrough) emit
    // payloads looser than async_openai's strict structs; backfill the required
    // usage buckets and output-item fields, then retry.
    repair_gateway_event(&mut value);
    match serde_json::from_value::<rs::ResponseStreamEvent>(value.clone()) {
        Ok(mut event) => {
            apply_terminal_event_overrides(&mut event, data);
            backfill_actionless_web_search_action(&mut event);
            return Ok(Some(event));
        }
        Err(error) => last_err = error,
    }

    // Last resort: drop echoed request config the client never reads.
    drop_echoed_request_config(&mut value);
    match serde_json::from_value::<rs::ResponseStreamEvent>(value) {
        Ok(mut event) => {
            apply_terminal_event_overrides(&mut event, data);
            backfill_actionless_web_search_action(&mut event);
            Ok(Some(event))
        }
        Err(_) => {
            tracing::error!(
                error = %last_err,
                raw_data = %data,
                "Failed to deserialize ResponseStreamEvent from stream"
            );
            Err(SamplingError::Serialization(last_err))
        }
    }
}

/// Deserialize an xAI Responses SSE event for existing direct callers.
#[cfg(test)]
pub(crate) fn deserialize_response_event(data: &str) -> Result<rs::ResponseStreamEvent> {
    deserialize_response_event_for_dialect(data, ResponsesWireDialect::Xai, "")
        .map(|event| event.expect("xAI dialect never skips unknown event types"))
}

#[cfg(test)]
fn decode_responses_sse_frame(
    event_name: &str,
    data: &str,
    dialect: ResponsesWireDialect,
) -> Result<ResponsesStreamItem> {
    decode_responses_sse_frame_for_model(event_name, data, dialect, "")
}

fn decode_responses_sse_frame_for_model(
    event_name: &str,
    data: &str,
    dialect: ResponsesWireDialect,
    requested_model: &str,
) -> Result<ResponsesStreamItem> {
    if is_responses_auxiliary_event(event_name, data) {
        return Ok(ResponsesStreamItem::Heartbeat);
    }
    if let Some(stream_error) = try_parse_stream_error(data) {
        return Err(stream_error);
    }
    match deserialize_response_event_for_dialect(data, dialect, requested_model) {
        Ok(Some(event)) => Ok(ResponsesStreamItem::Event(event)),
        Ok(None) => Ok(ResponsesStreamItem::Heartbeat),
        Err(error) => Err(error),
    }
}

/// Fields on a terminal `Response` that only echo back the request configuration.
/// The Responses stream transform reads `output`, `usage`, `status`, and `incomplete_details`
/// (plus `id`/`model`/`metadata` here), never these, so dropping one loses nothing the client uses.
const ECHOED_REQUEST_CONFIG_FIELDS: &[&str] = &[
    "text",
    "tools",
    "tool_choice",
    "reasoning",
    "truncation",
    "prompt",
];

/// In-place repairs for Responses events emitted by third-party OpenAI-compatible gateways
/// (LiteLLM, Vertex passthrough) whose payloads are looser than `async_openai`'s strict structs.
/// Only ever invoked after a strict parse has already failed, so the xAI path is unaffected.
///
/// Deliberately does NOT synthesize `sequence_number`: that is the dialect layer's job
/// (`normalize_response_event_for_dialect` for the lenient dialects). Synthesizing it here
/// would paper over malformed top-level `error` frames and the Strict dialect's no-synthesis
/// contract, which the decoder tests pin as fatal.
fn repair_gateway_event(value: &mut serde_json::Value) {
    // SGLang's direct Responses route emits integral floats; OpenAI types created_at as number.
    if let Some(created_at) = value.pointer_mut("/response/created_at")
        && !created_at.is_u64()
        && let Some(seconds) = created_at.as_f64()
        && seconds.is_finite()
        && seconds.fract() == 0.0
        && (0.0..=9_007_199_254_740_992.0).contains(&seconds)
    {
        *created_at = serde_json::Value::from(seconds as u64);
    }
    // Strip tools that async_openai's rs::Tool can't deserialize (e.g., xAI-specific "x_search").
    // Instead of maintaining a hardcoded allowlist, try deserializing each tool entry; if it fails, drop it.
    if let Some(tools) = value
        .pointer_mut("/response/tools")
        .and_then(|v| v.as_array_mut())
    {
        tools.retain(|t| serde_json::from_value::<rs::Tool>(t.clone()).is_ok());
    }
    // `text.format` is required by `rs::ResponseTextParam`, but gateways echo a bare `text: {}`.
    // The Responses API documents the default as `{"type": "text"}`; restore it instead of failing.
    if let Some(text) = value
        .pointer_mut("/response/text")
        .and_then(|v| v.as_object_mut())
        && !text.contains_key("format")
    {
        text.insert("format".to_owned(), serde_json::json!({ "type": "text" }));
    }
    // `rs::ResponseUsage` requires both token-detail breakdowns and all three counts, but gateways
    // send only the top-level totals. They are additive diagnostics, so synthesize zeroed details
    // rather than lose the terminal event (and with it the whole turn).
    for pointer in ["/response/usage", "/usage"] {
        if let Some(usage) = value.pointer_mut(pointer).and_then(|v| v.as_object_mut()) {
            repair_usage(usage);
        }
    }
    // Output items carry the turn's actual content (assistant text, reasoning, tool calls), so they
    // can never be dropped like echoed config. Backfill the fields async_openai marks required that
    // gateways routinely omit. Streaming item events carry the item at `/item`; the terminal event
    // carries the whole list at `/response/output`.
    if let Some(item) = value.pointer_mut("/item") {
        repair_output_item(item);
    }
    if let Some(output) = value
        .pointer_mut("/response/output")
        .and_then(|v| v.as_array_mut())
    {
        for item in output {
            repair_output_item(item);
        }
    }
}

/// Backfill `rs::ResponseUsage`'s required counts and token-detail breakdowns.
/// LiteLLM/Vertex emit only `input_tokens`/`output_tokens`/`total_tokens`, omitting
/// `input_tokens_details` entirely, which fails the whole terminal event.
fn repair_usage(usage: &mut serde_json::Map<String, serde_json::Value>) {
    let zero = || serde_json::Value::from(0u32);
    for count in ["input_tokens", "output_tokens", "total_tokens"] {
        usage.entry(count).or_insert_with(zero);
    }
    usage
        .entry("input_tokens_details")
        .or_insert_with(|| serde_json::json!({ "cached_tokens": 0 }));
    usage
        .entry("output_tokens_details")
        .or_insert_with(|| serde_json::json!({ "reasoning_tokens": 0 }));
    // The nested breakdowns can also arrive present but partially populated.
    if let Some(details) = usage
        .get_mut("input_tokens_details")
        .and_then(|v| v.as_object_mut())
    {
        details.entry("cached_tokens").or_insert_with(zero);
    }
    if let Some(details) = usage
        .get_mut("output_tokens_details")
        .and_then(|v| v.as_object_mut())
    {
        details.entry("reasoning_tokens").or_insert_with(zero);
    }
}

/// async-openai 0.33.1 requires `action` on every `WebSearchToolCall`, but
/// Codex can omit it on any frame that carries the item — terminal
/// `response.output_item.done` and `response.completed` outputs included, not
/// just the nonterminal announcements projected to progress events above.
/// Fill the shared empty-search sentinel so the frame parses instead of
/// failing the whole turn; request serialization strips this exact sentinel
/// before provider replay.
/// (apex-ayl.77; verbatim from open-grok@049664b5
/// xai-grok-sampler/src/client.rs:503-515.)
fn fill_missing_web_search_action(item: &mut serde_json::Value) {
    let Some(item) = item.as_object_mut() else {
        return;
    };
    if item.get("type").and_then(serde_json::Value::as_str) == Some("web_search_call")
        && item.get("action").is_none_or(serde_json::Value::is_null)
    {
        item.insert(
            "action".to_owned(),
            xai_grok_sampling_types::sentinel_web_search_action_json(),
        );
    }
}

fn normalize_web_search_action(item: &mut serde_json::Value) {
    let Some(item) = item.as_object_mut() else {
        return;
    };
    if item.get("type").and_then(serde_json::Value::as_str) != Some("web_search_call") {
        return;
    }

    let Some(action) = item
        .get_mut("action")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    match action.get("type").and_then(serde_json::Value::as_str) {
        Some("search") => {
            if let Some(sources) = action
                .get_mut("sources")
                .and_then(serde_json::Value::as_array_mut)
            {
                sources
                    .retain(|source| source.get("url").is_some_and(serde_json::Value::is_string));
            }
        }
        Some("find" | "find_in_page")
            if !action.get("url").is_some_and(serde_json::Value::is_string) =>
        {
            item.insert(
                "action".to_owned(),
                xai_grok_sampling_types::sentinel_web_search_action_json(),
            );
        }
        _ => {}
    }
}

/// Project xAI's current hosted `x_search_call` output item into the legacy
/// backend CustomToolCall shape already used throughout Open Grok. This is a
/// typed-SDK adapter only: the tool remains provider-executed and is never
/// exposed to the local tool dispatcher.
/// (apex-ayl.77; verbatim from open-grok@049664b5
/// xai-grok-sampler/src/client.rs:557-591.)
fn normalize_x_search_call(item: &mut serde_json::Value) {
    let Some(item) = item.as_object_mut() else {
        return;
    };
    if item.get("type").and_then(serde_json::Value::as_str) != Some("x_search_call") {
        return;
    }

    let nonempty_string = |key: &str| {
        item.get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let id = nonempty_string("id")
        .or_else(|| nonempty_string("call_id"))
        .unwrap_or_else(|| "x_search".to_owned());
    let call_id = nonempty_string("call_id").unwrap_or_else(|| id.clone());
    let name = nonempty_string("name").unwrap_or_else(|| "x_search".to_owned());
    let input = nonempty_string("input")
        .or_else(|| nonempty_string("arguments"))
        .or_else(|| {
            item.get("action")
                .and_then(|action| serde_json::to_string(action).ok())
        })
        .unwrap_or_else(|| "{}".to_owned());

    item.insert(
        "type".to_owned(),
        serde_json::Value::String("custom_tool_call".to_owned()),
    );
    item.insert("id".to_owned(), serde_json::Value::String(id));
    item.insert("call_id".to_owned(), serde_json::Value::String(call_id));
    item.insert("name".to_owned(), serde_json::Value::String(name));
    item.insert("input".to_owned(), serde_json::Value::String(input));
}

/// (apex-ayl.77; verbatim from open-grok@049664b5
/// xai-grok-sampler/src/client.rs:678-695.)
fn fill_missing_custom_tool_call_id(item: &mut serde_json::Value) {
    let Some(item) = item.as_object_mut() else {
        return;
    };
    if item.get("type").and_then(serde_json::Value::as_str) != Some("custom_tool_call")
        || item.contains_key("id")
    {
        return;
    }
    let Some(call_id) = item
        .get("call_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    item.insert("id".to_owned(), serde_json::Value::String(call_id));
}

/// Backfill required-but-commonly-omitted fields on a single Responses output item.
/// Only non-`Option` fields need this: serde already defaults a bare `Option` to `None`.
fn repair_output_item(item: &mut serde_json::Value) {
    // apex-ayl.77 ingress repairs (donor parity, open-grok@049664b5
    // `normalize_response_output_item` :473-479): each fn is self-guarding
    // and a no-op on non-matching types; the compaction id fill stays the
    // match arm below (the donor's 5th way).
    normalize_x_search_call(item);
    fill_missing_custom_tool_call_id(item);
    fill_missing_web_search_action(item);
    normalize_web_search_action(item);
    let Some(obj) = item.as_object_mut() else {
        return;
    };
    let str_value = |s: &str| serde_json::Value::String(s.to_owned());
    match obj.get("type").and_then(|v| v.as_str()) {
        // `rs::OutputMessage` requires id, role, status, and content.
        Some("message") => {
            obj.entry("id").or_insert_with(|| str_value(""));
            obj.entry("role").or_insert_with(|| str_value("assistant"));
            obj.entry("status")
                .or_insert_with(|| str_value("completed"));
            obj.entry("content")
                .or_insert_with(|| serde_json::Value::Array(Vec::new()));
            // `rs::OutputTextContent` requires `annotations`, which gateways omit when there are none.
            if let Some(content) = obj.get_mut("content").and_then(|v| v.as_array_mut()) {
                for part in content {
                    if let Some(part) = part.as_object_mut()
                        && part.get("type").and_then(|v| v.as_str()) == Some("output_text")
                    {
                        part.entry("annotations")
                            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
                    }
                }
            }
        }
        // `rs::ReasoningItem` requires id and summary; summary is absent unless explicitly requested.
        Some("reasoning") => {
            obj.entry("id").or_insert_with(|| str_value(""));
            obj.entry("summary")
                .or_insert_with(|| serde_json::Value::Array(Vec::new()));
            // async-openai 0.42.1's `ReasoningItemContent` models only the
            // `reasoning_text` tag; a gateway (LiteLLM gemini responses-compat,
            // AT-AZ-VXG-r2 frame 11) that carries the reasoning item's content
            // part as `output_text` dies the strict parse with
            // `unknown variant 'output_text', expected 'reasoning_text'`.
            // Rewrite the part tag in place; the `text` payload is untouched
            // and the echoed `annotations` member is ignored by the SDK.
            if let Some(content) = obj.get_mut("content").and_then(|v| v.as_array_mut()) {
                for part in content {
                    if let Some(part) = part.as_object_mut()
                        && part.get("type").and_then(|v| v.as_str()) == Some("output_text")
                    {
                        part.insert("type".to_owned(), str_value("reasoning_text"));
                    }
                }
            }
        }
        // `rs::CompactionBody` requires an id even though the wire permits
        // it to be absent; the typed-boundary sentinel must stay empty — it
        // must never become a fabricated provider ID.
        Some("compaction") => {
            obj.entry("id").or_insert_with(|| str_value(""));
        }
        _ => {}
    }
}

/// Insert `key` with `default` when it is absent or null.
fn insert_json_default(
    object: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    default: serde_json::Value,
) {
    if object.get(key).is_none_or(serde_json::Value::is_null) {
        object.insert(key.to_owned(), default);
    }
}

/// Restore opaque provider-native input items after async-openai serializes
/// their typed placeholders. Dialect-keyed (apex-ayl.76): Codex replacement
/// history (remote compaction v2) and the xAI native `x_search_call` restore.
fn patch_raw_input_replacements(
    request_body: &mut serde_json::Value,
    replacements: &[xai_grok_sampling_types::RawInputItemReplacement],
) -> Result<()> {
    if replacements.is_empty() {
        return Ok(());
    }
    let input = request_body
        .get_mut("input")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or(SamplingError::InvalidConfiguration(
            "Codex raw input replacements require an input array",
        ))?;
    for replacement in replacements {
        let slot = input.get_mut(replacement.input_item_index).ok_or(
            SamplingError::InvalidConfiguration(
                "Codex raw input replacement index is out of range",
            ),
        )?;
        *slot = replacement.value.clone();
    }
    Ok(())
}

enum RawInputReplacementRebase<'a> {
    Empty,
    Layout {
        input_len: usize,
        removed_policy_indices: Vec<usize>,
        replacements: &'a [xai_grok_sampling_types::RawInputItemReplacement],
    },
}

impl<'a> RawInputReplacementRebase<'a> {
    fn capture(
        request_body: &serde_json::Value,
        replacements: &'a [xai_grok_sampling_types::RawInputItemReplacement],
    ) -> Result<Self> {
        if replacements.is_empty() {
            return Ok(Self::Empty);
        }
        let input = request_body
            .get("input")
            .and_then(serde_json::Value::as_array)
            .ok_or(SamplingError::InvalidConfiguration(
                "Codex raw input replacements require an input array",
            ))?;
        let removed_policy_indices: Vec<usize> = input
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                crate::provider::is_multi_agent_mode_item(item).then_some(index)
            })
            .collect();
        for replacement in replacements {
            if replacement.input_item_index >= input.len() {
                return Err(SamplingError::InvalidConfiguration(
                    "Codex raw input replacement index is out of range",
                ));
            }
            if removed_policy_indices
                .binary_search(&replacement.input_item_index)
                .is_ok()
            {
                return Err(SamplingError::InvalidConfiguration(
                    "raw input replacement targets a removed provider policy item",
                ));
            }
        }
        Ok(Self::Layout {
            input_len: input.len(),
            removed_policy_indices,
            replacements,
        })
    }

    fn restore(
        self,
        request_body: &mut serde_json::Value,
        policy_item_injected: bool,
    ) -> Result<()> {
        let Self::Layout {
            input_len,
            removed_policy_indices,
            replacements,
        } = self
        else {
            return Ok(());
        };
        let input = request_body
            .get_mut("input")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or(SamplingError::InvalidConfiguration(
                "Codex raw input replacements require an input array",
            ))?;
        let expected_len =
            input_len - removed_policy_indices.len() + usize::from(policy_item_injected);
        if input.len() != expected_len {
            return Err(SamplingError::InvalidConfiguration(
                "raw input replacement input length changed unexpectedly",
            ));
        }
        let policy_indices: Vec<usize> = input
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                crate::provider::is_multi_agent_mode_item(item).then_some(index)
            })
            .collect();
        let insert_at = if policy_item_injected {
            let [index] = policy_indices.as_slice() else {
                return Err(SamplingError::InvalidConfiguration(
                    "raw input replacement requires exactly one provider policy item",
                ));
            };
            Some(*index)
        } else {
            if !policy_indices.is_empty() {
                return Err(SamplingError::InvalidConfiguration(
                    "raw input replacement expected no provider policy item when suppressed",
                ));
            }
            None
        };
        // Validate the entire mapping before restoring any opaque value.
        let mapped_indices = replacements
            .iter()
            .map(|replacement| {
                let removed_before = removed_policy_indices
                    .partition_point(|&index| index < replacement.input_item_index);
                let retained_index = replacement.input_item_index - removed_before;
                let mapped_index = match insert_at {
                    Some(pos) => retained_index + usize::from(retained_index >= pos),
                    None => retained_index,
                };
                if mapped_index >= input.len() || insert_at == Some(mapped_index) {
                    return Err(SamplingError::InvalidConfiguration(
                        "raw input replacement mapped index is invalid",
                    ));
                }
                Ok(mapped_index)
            })
            .collect::<Result<Vec<_>>>()?;
        for (replacement, index) in replacements.iter().zip(mapped_indices) {
            let slot = input
                .get_mut(index)
                .ok_or(SamplingError::InvalidConfiguration(
                    "raw input replacement mapped index is invalid",
                ))?;
            *slot = replacement.value.clone();
        }
        Ok(())
    }
}

/// Map the client's wire dialect to the sampling-types replay dialect
/// (apex-ayl.76). The Strict family has no provider-native history
/// contract — fail closed.
fn replay_dialect_for(
    dialect: ResponsesWireDialect,
    rejects_x_search_custom_call: bool,
) -> xai_grok_sampling_types::ResponsesReplayDialect {
    match dialect {
        ResponsesWireDialect::Codex => xai_grok_sampling_types::ResponsesReplayDialect::Codex,
        ResponsesWireDialect::Xai if !rejects_x_search_custom_call => {
            xai_grok_sampling_types::ResponsesReplayDialect::Xai
        }
        ResponsesWireDialect::Strict | ResponsesWireDialect::Xai => {
            xai_grok_sampling_types::ResponsesReplayDialect::Other
        }
    }
}

/// Remote-compaction-v2 fields, including the trigger's required output budget.
/// Other generation knobs are omitted.
fn retain_codex_remote_compaction_v2_request_fields(
    request_body: &mut serde_json::Value,
) -> Result<()> {
    let body = request_body
        .as_object_mut()
        .ok_or(SamplingError::InvalidConfiguration(
            "Codex remote compaction v2 request did not serialize to an object",
        ))?;
    body.retain(|key, _| {
        matches!(
            key.as_str(),
            "model"
                | "input"
                | "instructions"
                | "tools"
                | "tool_choice"
                | "parallel_tool_calls"
                | "reasoning"
                | "service_tier"
                | "prompt_cache_key"
                | "prompt_cache_retention"
                | "prompt_cache_options"
                | "text"
                | "include"
                | "store"
                | "stream"
                | "client_metadata"
                | "max_output_tokens"
        )
    });
    body.retain(|key, value| {
        !value.is_null()
            || matches!(
                key.as_str(),
                "model" | "input" | "parallel_tool_calls" | "store" | "stream"
            )
    });
    Ok(())
}

/// Remove echoed request-configuration fields from a terminal event's `response` object.
/// The escape hatch for a gateway whose echo of the request is shaped differently than
/// `async_openai` expects: the turn's actual content survives instead of the response being lost.
fn drop_echoed_request_config(value: &mut serde_json::Value) {
    let Some(response) = value
        .pointer_mut("/response")
        .and_then(|v| v.as_object_mut())
    else {
        return;
    };
    for field in ECHOED_REQUEST_CONFIG_FIELDS {
        response.remove(*field);
    }
}

/// On `response.completed` / `response.incomplete`, rewrite `usage.total_tokens` to the live context length from `context_details`.
/// Billing fields stay on the cumulative wire values, so telemetry is unaffected.
fn apply_terminal_event_overrides(event: &mut rs::ResponseStreamEvent, data: &str) {
    let response = match event {
        rs::ResponseStreamEvent::ResponseCompleted(e) => &mut e.response,
        rs::ResponseStreamEvent::ResponseIncomplete(e) => &mut e.response,
        _ => return,
    };
    // Re-parse for fields async_openai's types omit (context total, cost ticks).
    let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
        return;
    };
    // Stash cost ticks in metadata for stream_responses.
    if let Some(ticks) = xai_grok_sampling_types::reported_cost_ticks(
        value
            .pointer("/response/usage/cost_in_usd_ticks")
            .and_then(|v| v.as_i64()),
    ) {
        response
            .metadata
            .get_or_insert_with(Default::default)
            .insert(COST_USD_TICKS_METADATA_KEY.to_owned(), ticks.to_string());
    }
    let Some(usage) = response.usage.as_mut() else {
        return;
    };
    let Some(total) = extract_context_total(&value) else {
        return;
    };
    usage.total_tokens = total;
}

/// Metadata key that carries cost ticks through the typed Response events, which have no field for them.
pub(crate) const COST_USD_TICKS_METADATA_KEY: &str = "xai.cost_usd_ticks";

/// Read `response.usage.context_details.{input_tokens, output_tokens}` from the parsed terminal-event JSON and return their sum.
/// Returns `None` if either field is missing or out of `u32` range.
fn extract_context_total(value: &serde_json::Value) -> Option<u32> {
    let cd = value.pointer("/response/usage/context_details")?;
    let i = u32::try_from(cd.get("input_tokens")?.as_u64()?).ok()?;
    let o = u32::try_from(cd.get("output_tokens")?.as_u64()?).ok()?;
    Some(i.saturating_add(o))
}

/// Splice the raw-JSON hosted-tool entries for `web_search` and `x_search` into a serialized Responses request body's `tools` array.
/// `x_search` has no `rs::Tool` variant, and `web_search`'s typed filters cannot carry `excluded_domains`, so both travel as raw JSON.
/// Neither may also be emitted as a typed `rs::Tool`; the API rejects the duplicate.
///
/// A `tool_search` DECLARATION among the entries is hoisted to index 0 of the final array,
/// ahead of the typed `tools` the serialized body already carries; every other entry appends
/// behind them. The hosted Responses `server` entry is exactly `{"type":"tool_search"}`,
/// so this same hoist places it at `tools[0]`.
///
/// Entries with no declaration — a closed route (`search_admission` `None` or
/// `!SearchAdmission::admitted()`), which `extra_tool_entries_for_route` answers with the
/// pre-apex-waj.35 entries — keep exactly the bytes they had, as
/// `unadmitted_route_splices_the_same_bytes_as_today` pins.
fn splice_extra_tool_entries(
    request_body: &mut serde_json::Value,
    entries: Vec<serde_json::Value>,
) {
    // Same hoist as `splice_responses_extra_tools`. One implementation, so the
    // sampler path and the sampling-types path cannot drift.
    xai_grok_sampling_types::splice_responses_extra_tools(request_body, entries);
}

/// Parse `Retry-After` as integer seconds, capped at 120; HTTP-dates yield `None`.
fn extract_retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .map(|s| s.min(120))
}

fn extract_should_retry(headers: &reqwest::header::HeaderMap) -> Option<bool> {
    headers
        .get("x-should-retry")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            if s.eq_ignore_ascii_case("true") {
                Some(true)
            } else if s.eq_ignore_ascii_case("false") {
                Some(false)
            } else {
                None // unknown value, treat as absent
            }
        })
}

fn extract_model_metadata(headers: &reqwest::header::HeaderMap) -> Option<ResponseModelMetadata> {
    let context_window = headers
        .get("x-grok-context-window")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());

    let max_completion_tokens = headers
        .get("x-grok-max-completion-tokens")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u32>().ok());

    let models_etag = headers
        .get("x-models-etag")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    if context_window.is_some() || max_completion_tokens.is_some() || models_etag.is_some() {
        Some(ResponseModelMetadata {
            context_window,
            max_completion_tokens,
            models_etag,
        })
    } else {
        None
    }
}

/// Wrapper for streaming chat completion requests that adds `stream` and `stream_options` without modifying the original `ChatCompletionRequest`.
#[derive(Serialize)]
struct StreamingChatRequest<'a> {
    #[serde(flatten)]
    inner: &'a ChatCompletionRequest,
    stream: bool,
    stream_options: StreamOptions,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

fn append_response_includes(body: &mut serde_json::Value, extra_includes: &[String]) {
    if extra_includes.is_empty() {
        return;
    }
    let Some(body) = body.as_object_mut() else {
        return;
    };
    let include = body.entry("include").or_insert(serde_json::Value::Null);
    if include.is_null() {
        *include = serde_json::Value::Array(Vec::new());
    }
    let Some(include) = include.as_array_mut() else {
        return;
    };
    for value in extra_includes {
        if !include
            .iter()
            .any(|existing| existing.as_str() == Some(value.as_str()))
        {
            include.push(serde_json::Value::String(value.clone()));
        }
    }
}

/// Resolve `env_http_headers` (`header -> env var`) into `headers` via `getenv`, skipping unset/blank/invalid entries and trimming values.
fn apply_env_http_headers(
    env_http_headers: &IndexMap<String, String>,
    getenv: impl Fn(&str) -> Option<String>,
    headers: &mut HeaderMap,
) {
    for (key, env_var) in env_http_headers {
        let Some(value) = getenv(env_var) else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        let (Ok(name), Ok(header_value)) = (
            HeaderName::try_from(key.as_str()),
            HeaderValue::from_str(value),
        ) else {
            tracing::warn!(
                header = %key,
                env_var = %env_var,
                "skipping env_http_header with an invalid header name or value"
            );
            continue;
        };
        headers.insert(name, header_value);
    }
}

/// HTTP client for sampling. Cheap to clone.
/// Carries an `Arc`-backed `reqwest::Client` and the default headers/request-defaults computed from a [`SamplerConfig`] at construction time.
#[derive(Clone)]
pub struct SamplingClient {
    /// Per-operation bound on uncompressed JSON, including all wire defaults.
    input_byte_limit: Option<usize>,
    // Only set on the private client owned by a single sampler request task.
    attempt_status: Option<Arc<std::sync::atomic::AtomicU16>>,
    betas: crate::beta::RouteBetas,
    codex_child: Option<crate::config::CodexChild>,
    provider: xai_grok_shell_base::provider::ProviderConfig,
    wire: xai_grok_sampling_types::WireCapabilities,
    http: reqwest::Client,
    default_headers: HeaderMap,
    base_url: String,
    defaults: ClientDefaults,
    /// Optional 401-attribution hook.
    /// The shell wires this to emit a structured event at every UNAUTHORIZED arm so 401s can be bucketed by stale-snapshot vs. live-token-rejected.
    /// `None` for sampler-only callers and tests.
    attribution_callback: Option<crate::attribution::SharedAttributionCallback>,
    /// Per-request bearer override. See `SamplerConfig::bearer_resolver`.
    bearer_resolver: Option<crate::config::SharedBearerResolver>,
    /// Per-request header injection (OTel traceparent).
    header_injector: Option<crate::config::SharedHeaderInjector>,
    /// Endpoint URL builder, resolved once from `base_url` and `query_params`.
    endpoint: EndpointTemplate,
    first_use_noted: Arc<AtomicBool>,
}

impl std::fmt::Debug for SamplingClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SamplingClient")
            .field("base_url", &self.base_url)
            .field("defaults", &self.defaults)
            .field(
                "has_attribution_callback",
                &self.attribution_callback.is_some(),
            )
            .field("has_bearer_resolver", &self.bearer_resolver.is_some())
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
struct ClientDefaults {
    model: String,
    max_completion_tokens: Option<u32>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    api_backend: ApiBackend,
    auth_scheme: AuthScheme,
    request_compression: RequestCompression,
    stream_tool_calls: bool,
    reasoning_summary: Option<xai_grok_sampling_types::ReasoningSummary>,
    extra_response_includes: Vec<String>,
    doom_loop_recovery: Option<xai_grok_sampling_types::DoomLoopRecoveryPolicy>,
    /// Provider family ("xai", "codex", "glm", etc.). Gates provider-specific request patches.
    model_family: Option<xai_grok_sampling_types::ModelFamily>,
    /// Gates the REPLAY-1 strict-input projection (see
    /// `provider::project_strict_responses_input`).
    strict_responses_input: bool,
    /// Gates the apex-ayl.77 E2 named opt-in (ruling R-B, binding flag
    /// spec): rewrite `input_text`/`output_text` content parts to `"text"`
    /// for a family-less row. Flagless path byte-identical to the pre-cut
    /// status quo.
    normalize_content_types: bool,
    /// Local reasoning effort for Max/Ultra wire mapping and multi-agent v2 policy.
    reasoning_effort: Option<ReasoningEffort>,
    /// Menu-derived wire value for a locally-carried `ultra` (PROACTIVE-ULTRA-1 /
    /// apex-ayl.86, ruling R-MENU-DERIVED) — carried from `SamplerConfig` and
    /// passed to `provider::patch_responses_request` (AXIS 1).
    ultra_wire_effort: Option<ReasoningEffort>,
    /// XW-ENC-AFFINITY-1 (apex-mf6): the target row's deployment-affinity
    /// pin (`extra_headers["x-litellm-tags"]`), or `None` for an untagged
    /// row (an empty-string header is normalized to `None` at construction —
    /// the operator's unpin toggle). Feeds the typed send-boundary gate
    /// (`apply_enc_affinity_gate`) at the drop_orphaned sites.
    enc_affinity_pin: Option<String>,
}

/// Endpoint URL builder, resolved once at client construction so each request only appends its path.
#[derive(Clone, Debug)]
enum EndpointTemplate {
    /// No query params and no query on the base URL (or an unparseable base): append the path to the base verbatim.
    Plain(String),
    /// Query params configured: `{prefix}/{path}{suffix}`.
    /// `suffix` starts with `?` and folds any base-URL params; a configured key wins over the same key in `base_url`.
    /// Pairs are percent-encoded with no duplicates.
    WithQuery { prefix: String, suffix: String },
}

impl EndpointTemplate {
    fn new(base_url: &str, query_params: &IndexMap<String, String>) -> Self {
        let base = base_url.trim_end_matches('/').to_string();
        // The fast path is safe only when there is nothing to fold: no configured params and no query already on the base
        // A base query would otherwise land before the appended path
        if query_params.is_empty() && !base.contains('?') {
            return Self::Plain(base);
        }
        let mut url = match reqwest::Url::parse(&base) {
            Ok(url) => url,
            Err(error) => {
                tracing::warn!(
                    url = %base,
                    %error,
                    "failed to parse base URL for endpoint; sending without folded query"
                );
                return Self::Plain(base);
            }
        };
        let overridden: std::collections::HashSet<&str> =
            query_params.keys().map(String::as_str).collect();
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| !overridden.contains(k.as_ref()))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let prefix = {
            let mut prefix_url = url.clone();
            prefix_url.set_query(None);
            prefix_url.as_str().trim_end_matches('/').to_string()
        };
        {
            let mut pairs = url.query_pairs_mut();
            pairs.clear();
            for (key, value) in &kept {
                pairs.append_pair(key, value);
            }
            for (key, value) in query_params {
                pairs.append_pair(key, value);
            }
        }
        let suffix = url.query().map(|q| format!("?{q}")).unwrap_or_default();
        Self::WithQuery { prefix, suffix }
    }

    fn url_for_path(&self, path: &str) -> String {
        let path = path.trim_start_matches('/');
        match self {
            Self::Plain(base) => format!("{base}/{path}"),
            Self::WithQuery { prefix, suffix } => format!("{prefix}/{path}{suffix}"),
        }
    }
}

// =============================================================================
// User-Agent helpers
// =============================================================================

#[derive(Clone, Debug, Eq, PartialEq)]
struct PlatformInfo {
    os: String,
    arch: String,
}

impl PlatformInfo {
    fn current() -> Self {
        let os = match std::env::consts::OS {
            "macos" => "macos",
            "windows" => "windows",
            other => other,
        }
        .to_string();

        let arch = match std::env::consts::ARCH {
            "arm64" => "aarch64",
            "x86_64" => "x86_64",
            other => other,
        }
        .to_string();

        Self { os, arch }
    }
}

fn agent_version() -> String {
    xai_grok_version::VERSION.to_string()
}

/// Render a User-Agent string for the given origin client.
/// Mirrors the shell's `user_agent_string_for` but uses sampler-local constants.
/// The session typically owns the canonical User-Agent rendering for process-wide HTTP clients.
pub fn user_agent_string_for(origin: &OriginClientInfo) -> String {
    let agent_version = agent_version();
    let platform = PlatformInfo::current();

    let apex_env = std::env::var("APEX_UA");
    // UA-DEFAULT-1 (apex-ayl.126.3, extension): the same proxy application
    // gate applies to the sampling wire, whose per-request UA is sourced
    // only from this mirror — same cfg-split default as
    // `xai_grok_http::UserAgent::render` (operator ruling 2026-09-22).
    #[cfg(feature = "apex-deploy")]
    let apex = apex_env.as_deref() != Ok("false");
    #[cfg(not(feature = "apex-deploy"))]
    let apex = apex_env.as_deref() == Ok("true");
    if apex {
        return format!(
            "Apex/apexai-{} ({}; {})",
            agent_version, platform.os, platform.arch
        );
    }

    if origin.product == AGENT_PRODUCT && origin.version.as_deref() == Some(agent_version.as_str())
    {
        return format!(
            "{}/{} ({}; {})",
            AGENT_PRODUCT, agent_version, platform.os, platform.arch
        );
    }

    match origin.version.as_deref() {
        Some(origin_version) => format!(
            "{}/{} {}/{} ({}; {})",
            origin.product,
            origin_version,
            AGENT_PRODUCT,
            agent_version,
            platform.os,
            platform.arch
        ),
        None => format!(
            "{} {}/{} ({}; {})",
            origin.product, AGENT_PRODUCT, agent_version, platform.os, platform.arch
        ),
    }
}

/// A request builder coupled to the credential state it was built with, so a 401 arm cannot classify from anything but the build-time capture.
/// The wire default (`SentCredential::Unknown`, which charges the retry budget) stays the fail-closed one.
/// Only an explicit `sent_bearer: None` (a send the builder provably stamped no credential onto) reaches the uncharged lane via [`auth_rejected`].
struct SentRequest {
    builder: reqwest::RequestBuilder,
    /// Tail fragment of the credential in the built headers (`None` means no credential header).
    sent_bearer: Option<String>,
}

/// Read structured provider evidence before assigning an authentication failure.
fn classify_rejection(
    backend: ApiBackend,
    status: reqwest::StatusCode,
    should_retry: Option<bool>,
    bytes: &[u8],
) -> Option<SamplingError> {
    let code = parse_error_code(bytes)
        .filter(|c| c.is_policy_refusal())
        .or_else(|| structured_policy_code(&serde_json::from_slice(bytes).ok()?));
    if code.is_some() {
        return Some(SamplingError::Api {
            status,
            message: "Provider policy refusal".to_owned(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: Some(false),
            error_code: code,
        });
    }
    match (backend, status.as_u16()) {
        (ApiBackend::Responses, 400 | 401)
        | (ApiBackend::Messages | ApiBackend::GenerateContent | ApiBackend::Interactions, 400) => {
            let mut error = crate::replay::rejection(status.as_u16(), bytes)?;
            if let SamplingError::Api { should_retry: hint, .. } = &mut error {
                *hint = should_retry;
            }
            Some(error)
        }
        _ => None,
    }
}

/// The one way a 401 becomes a `SamplingError::Auth` with a wire-derived credential classification: from the fragment its [`SentRequest`] captured.
fn auth_rejected(message: String, sent_bearer: Option<&str>) -> SamplingError {
    SamplingError::Auth {
        message,
        credential: SentCredential::from_sent_fragment(sent_bearer),
    }
}

/// Successful Codex remote-compaction-v2 stream result.
///
/// The output item is stored in the unified conversation's opaque Codex
/// carrier. `response_id` and `usage` come from the required terminal
/// `response.completed` event and are exposed for lifecycle telemetry; HTTP
/// callers must not send the ID back as `previous_response_id`.
#[derive(Debug, Clone)]
pub struct CodexRemoteCompactionV2Result {
    pub compaction_item: xai_grok_sampling_types::ConversationItem,
    pub response_id: String,
    pub usage: Option<rs::ResponseUsage>,
}

fn structured_policy_code(value: &serde_json::Value) -> Option<xai_grok_sampling_types::ApiErrorCode> {
    [
        "/error/code", "/error/type", "/error/status", "/code",
        "/response/error/code", "/response/error/type", "/response/incomplete_details/reason",
        "/interaction/error/code", "/interaction/error/type", "/interaction/error/status",
        "/promptFeedback/blockReason",
    ]
    .into_iter()
    .filter_map(|path| value.pointer(path)?.as_str())
    .map(xai_grok_sampling_types::ApiErrorCode::parse)
    .find(|code| code.is_policy_refusal())
}

/// The compact wire and malformed Responses envelopes can contain policy
/// evidence even when the rest of the provider item cannot be decoded.
fn responses_policy_error(event_type: &str, value: &serde_json::Value) -> Option<SamplingError> {
    let has_refusal_part = |item: &serde_json::Value| {
        item.get("type").and_then(|v| v.as_str()) == Some("message")
            && item.get("content").and_then(|v| v.as_array()).is_some_and(|parts| {
                parts.iter().any(|part| part.get("type").and_then(|v| v.as_str()) == Some("refusal"))
            })
    };
    let policy_code = structured_policy_code(value);
    let refused = policy_code.is_some()
        || matches!(event_type, "response.refusal.delta" | "response.refusal.done")
        || value.pointer("/part/type").and_then(|v| v.as_str()) == Some("refusal")
        || value.get("item").is_some_and(has_refusal_part)
        || value.pointer("/response/output").and_then(|v| v.as_array())
            .is_some_and(|items| items.iter().any(has_refusal_part));
    refused.then(|| SamplingError::StreamError {
        error_type: "content_filter".into(),
        message: "Provider policy refusal".into(),
        code: policy_code,
    })
}

#[derive(Default)]
struct CodexRemoteCompactionV2Collector {
    output_item_count: usize,
    compaction_items: Vec<serde_json::Value>,
    completed_response_id: Option<String>,
    completed_usage: Option<rs::ResponseUsage>,
    saw_completed: bool,
}

impl CodexRemoteCompactionV2Collector {
    fn absorb(&mut self, event_name: &str, data: &str) -> Result<()> {
        if let Some(error) = try_parse_stream_error(data) {
            return Err(error);
        }
        let value = serde_json::from_str::<serde_json::Value>(data)
            .map_err(SamplingError::Serialization)?;
        let event_type = value
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(event_name);
        if let Some(error) = responses_policy_error(event_type, &value) {
            return Err(error);
        }
        if matches!(event_type, "error" | "response.failed" | "response.incomplete" | "response.cancelled")
            || (event_type == "response.completed"
                && (value.pointer("/response/status").and_then(|v| v.as_str()).is_some_and(|s| s != "completed")
                    || value.pointer("/response/error").is_some_and(|v| !v.is_null())))
        {
            return Err(SamplingError::StreamError {
                error_type: event_type.to_owned(),
                message: "Remote compaction did not complete".to_owned(),
                code: value.pointer("/response/error/code").or_else(|| value.get("code"))
                    .and_then(|v| v.as_str()).map(xai_grok_sampling_types::ApiErrorCode::parse),
            });
        }
        match event_type {
            "response.output_item.done" => {
                self.output_item_count = self.output_item_count.saturating_add(1);
                let item = value
                    .get("item")
                    .and_then(serde_json::Value::as_object)
                    .ok_or_else(|| {
                        SamplingError::serialization_message(
                            "Codex remote compaction v2 output_item.done contained no item",
                        )
                    })?;
                if item.get("type").and_then(serde_json::Value::as_str) == Some("compaction") {
                    self.compaction_items
                        .push(serde_json::Value::Object(item.clone()));
                }
            }
            "response.completed" => {
                let response = value
                    .get("response")
                    .and_then(serde_json::Value::as_object)
                    .ok_or_else(|| {
                        SamplingError::serialization_message(
                            "Codex remote compaction v2 response.completed contained no response",
                        )
                    })?;
                let response_id = response
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        SamplingError::serialization_message(
                            "Codex remote compaction v2 response.completed contained no response id",
                        )
                    })?;
                self.completed_response_id = Some(response_id.to_owned());
                self.completed_usage = response
                    .get("usage")
                    .filter(|usage| !usage.is_null())
                    .cloned()
                    .map(normalize_codex_remote_compaction_usage)
                    .transpose()?;
                self.saw_completed = true;
            }
            _ => {
                // Compaction streams may include ordinary message, reasoning,
                // progress, and future side-channel events. Only the durable
                // output_item.done compaction and terminal completion matter.
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<CodexRemoteCompactionV2Result> {
        if !self.saw_completed {
            return Err(SamplingError::EventStreamError(
                "Codex remote compaction v2 stream closed before response.completed".to_owned(),
            ));
        }
        if self.compaction_items.len() != 1 {
            return Err(SamplingError::serialization_message(format!(
                "Codex remote compaction v2 expected exactly one compaction output item, got {} from {} output items",
                self.compaction_items.len(),
                self.output_item_count,
            )));
        }
        let mut items = xai_grok_sampling_types::codex_compact_output_to_conversation_items(
            self.compaction_items,
        )
        .map_err(SamplingError::serialization_message)?;
        let compaction_item = items.pop().ok_or_else(|| {
            SamplingError::serialization_message(
                "Codex remote compaction v2 produced no replayable compaction item",
            )
        })?;
        Ok(CodexRemoteCompactionV2Result {
            compaction_item,
            response_id: self.completed_response_id.ok_or_else(|| {
                SamplingError::serialization_message(
                    "Codex remote compaction v2 completed without a response id",
                )
            })?,
            usage: self.completed_usage,
        })
    }
}

/// Backfill the counts/details `rs::ResponseUsage` requires from the
/// compaction terminal event's usage object (gateways may send only the
/// top-level totals).
fn normalize_codex_remote_compaction_usage(usage: serde_json::Value) -> Result<rs::ResponseUsage> {
    let mut usage = usage
        .as_object()
        .cloned()
        .ok_or_else(|| SamplingError::serialization_message("Responses usage is not an object"))?;
    insert_json_default(&mut usage, "input_tokens", serde_json::json!(0));
    insert_json_default(&mut usage, "output_tokens", serde_json::json!(0));
    let total_tokens = usage
        .get("input_tokens")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_default()
        .saturating_add(
            usage
                .get("output_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
        )
        .min(u64::from(u32::MAX));
    insert_json_default(&mut usage, "total_tokens", serde_json::json!(total_tokens));
    insert_json_default(
        &mut usage,
        "input_tokens_details",
        serde_json::json!({"cached_tokens": 0}),
    );
    insert_json_default(
        &mut usage,
        "output_tokens_details",
        serde_json::json!({"reasoning_tokens": 0}),
    );
    if let Some(details) = usage
        .get_mut("input_tokens_details")
        .and_then(serde_json::Value::as_object_mut)
    {
        insert_json_default(details, "cached_tokens", serde_json::json!(0));
    }
    if let Some(details) = usage
        .get_mut("output_tokens_details")
        .and_then(serde_json::Value::as_object_mut)
    {
        insert_json_default(details, "reasoning_tokens", serde_json::json!(0));
    }
    serde_json::from_value(serde_json::Value::Object(usage)).map_err(SamplingError::Serialization)
}

// =============================================================================
// SamplingClient
// =============================================================================

impl SamplingClient {
    /// Uses an identity-specific client for configured mTLS; otherwise grabs the process-wide shared client.
    /// This does not perform any network I/O.
    pub fn new(config: SamplerConfig) -> Result<Self> {
        use xai_grok_shell_base::provider::{AuthMethod, ProviderConfig, ProviderSelection};
        let session = config.uses_session_token
            || config
                .bearer_resolver
                .as_ref()
                .is_some_and(|resolver| resolver.is_session_token());
        let (provider, mut wire) = match &config.route {
            Some(route) => {
                if !route.provider.matches_endpoint(&config.base_url)
                    || route.provider.auth_scheme != config.auth_scheme
                {
                    return Err(SamplingError::InvalidConfiguration(
                        "credential destination changed without rebinding",
                    ));
                }
                (route.provider.clone(), route.wire_capabilities.clone())
            }
            None => {
                let method = if session {
                    AuthMethod::SessionToken
                } else {
                    AuthMethod::ApiKey
                };
                let provider = ProviderConfig::resolve(
                    &ProviderSelection::default(),
                    &config.base_url,
                    config.model_family,
                    method,
                    config.auth_scheme,
                );
                let mut wire = xai_grok_sampling_types::WireCapabilities::default();
                wire.hosted_tools.backend_search = config.supports_backend_search;
                // Standalone callers predate catalog bindings and retain the
                // delegation-tool gate used by the Responses builder.
                wire.multi_agent.supports_multi_agent_mode_tag = true;
                (provider, wire)
            }
        };
        if (session || provider.auth_method == AuthMethod::SessionToken)
            && !provider.allows_session(&config.base_url)
        {
            return Err(SamplingError::InvalidConfiguration(
                "session token requires a trusted HTTPS bearer endpoint",
            ));
        }
        if !provider.admits_lite(&config.base_url) {
            wire.responses_framing = xai_grok_sampling_types::ResponsesFraming::Standard;
        }
        let betas = crate::beta::RouteBetas::new(&config, &provider);
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        // Merge configured and environment headers before applying the bound credential.
        for (key, value) in &config.extra_headers {
            if !provider.permits_header(key, &config.base_url) {
                continue;
            }
            let header_name = HeaderName::try_from(key.as_str())
                .map_err(|_| SamplingError::InvalidConfiguration("Invalid extra header name"))?;
            let header_value = HeaderValue::from_str(value)
                .map_err(|_| SamplingError::InvalidConfiguration("Invalid extra header value"))?;
            headers.insert(header_name, header_value);
        }
        apply_env_http_headers(
            &config.env_http_headers,
            |var| std::env::var(var).ok(),
            &mut headers,
        );
        if let Some(ref api_key) = config.api_key {
            // A configured auth override must not replace or supplement a bound key.
            if config.route.is_some() {
                headers.remove(AUTHORIZATION);
                headers.remove("x-api-key");
                headers.remove("x-goog-api-key");
            }
            match config.auth_scheme {
                AuthScheme::XApiKey | AuthScheme::XGoogApiKey => {
                    let header_value = HeaderValue::from_str(api_key).map_err(|_| {
                        tracing::debug!(
                            "Invalid api_key: cannot be converted to a valid HTTP header"
                        );
                        SamplingError::auth_unknown(
                            "Invalid api_key: cannot be converted to a valid HTTP header",
                        )
                    })?;
                    let name = config
                        .auth_scheme
                        .key_header_name()
                        .expect("key-style scheme has a header name");
                    headers.insert(HeaderName::from_static(name), header_value);
                }
                AuthScheme::Bearer => {
                    let bearer = format!("Bearer {}", api_key);
                    let header_value = HeaderValue::from_str(&bearer).map_err(|_| {
                        tracing::debug!(
                            "Invalid api_key: cannot be converted to a valid HTTP Authorization header"
                        );
                        SamplingError::auth_unknown(
                            "Invalid api_key: cannot be converted to a valid HTTP Authorization header",
                        )
                    })?;
                    headers.insert(AUTHORIZATION, header_value);
                }
            }
        }

        // Add x-grok-client-version header for version gating at the proxy.
        if let Some(client_version) = config.client_version.as_ref()
            && let Ok(header_value) = HeaderValue::from_str(client_version)
        {
            headers.insert(
                HeaderName::from_static("x-grok-client-version"),
                header_value,
            );
        }

        if let Some(deployment_id) = config.deployment_id.as_ref()
            && let Ok(header_value) = HeaderValue::from_str(deployment_id)
        {
            headers.insert(
                HeaderName::from_static("x-grok-deployment-id"),
                header_value,
            );
        }

        if let Some(user_id) = config.user_id.as_ref()
            && let Ok(header_value) = HeaderValue::from_str(user_id)
        {
            headers.insert(HeaderName::from_static("x-grok-user-id"), header_value);
        }

        if let Some(conversation_group_id) = config.conversation_group_id.as_ref()
            && let Ok(header_value) = HeaderValue::from_str(conversation_group_id.as_ref())
        {
            headers.insert(
                HeaderName::from_static("x-grok-conv-group-id"),
                header_value,
            );
        }

        {
            let client_id = config
                .client_identifier
                .clone()
                .unwrap_or_else(|| DEFAULT_CLIENT_IDENTIFIER.to_string());
            if let Ok(header_value) = HeaderValue::from_str(&client_id) {
                headers.insert(
                    HeaderName::from_static("x-grok-client-identifier"),
                    header_value,
                );
            }
        }

        // Always set User-Agent: per-session origin if available, else fallback.
        {
            let ua_string = match config.origin_client.as_ref() {
                Some(origin) => user_agent_string_for(origin),
                None => user_agent_string_for(&OriginClientInfo {
                    product: AGENT_PRODUCT.to_string(),
                    version: Some(agent_version()),
                }),
            };
            if let Ok(v) = HeaderValue::from_str(&ua_string) {
                headers.insert(USER_AGENT, v);
            }
        }

        if config.force_http1 {
            tracing::info!("Using HTTP/1.1 for sampling client (force_http1=true)");
        }
        let http = if let Some(cert_dir) = config.mtls_cert_dir.as_deref() {
            crate::shared_http::mtls_client(cert_dir, config.force_http1)?
        } else if config.force_http1 {
            crate::shared_http::client_http1().map_err(SamplingError::Http)?
        } else {
            crate::shared_http::client().map_err(SamplingError::Http)?
        };

        tracing::info!(
            target: crate::sampling_log::TARGET,
            event = "client_new",
            base_url = %config.base_url,
            model = %config.model,
            api_backend = ?config.api_backend,
            auth_scheme = ?config.auth_scheme,
            request_compression = ?config.request_compression,
            // "unset" (not "none"): `ReasoningEffort::None` is a real wire value; logging the absent Option as "none" looked like we were sending it
            reasoning_effort = config.reasoning_effort.map_or("unset", |e| e.into()),
            has_api_key = config.api_key.is_some(),
            has_bearer_resolver = config.bearer_resolver.is_some(),
            has_authorization_header = headers.get(AUTHORIZATION).is_some(),
            has_x_api_key_header = headers.get(HeaderName::from_static("x-api-key")).is_some(),
        );

        Self::filter_headers(&provider, &config.api_backend, &config.base_url, &mut headers);
        let defaults = ClientDefaults {
            model: config.model,
            max_completion_tokens: config.max_completion_tokens,
            temperature: config.temperature,
            top_p: config.top_p,
            api_backend: config.api_backend,
            auth_scheme: config.auth_scheme,
            request_compression: config.request_compression,
            stream_tool_calls: config.stream_tool_calls,
            reasoning_summary: config.reasoning_summary,
            extra_response_includes: config.extra_response_includes,
            doom_loop_recovery: config.doom_loop_recovery,
            model_family: config.model_family,
            strict_responses_input: config.strict_responses_input,
            normalize_content_types: config.normalize_content_types,
            reasoning_effort: config.reasoning_effort,
            ultra_wire_effort: config.ultra_wire_effort,
            enc_affinity_pin: config
                .extra_headers
                .get(xai_grok_sampling_types::ENC_AFFINITY_PIN_HEADER)
                .map(|value| value.as_str().to_string())
                .filter(|value| !value.is_empty()),
        };

        let endpoint = EndpointTemplate::new(&config.base_url, &config.query_params);

        Ok(Self {
            attempt_status: None,
            provider,
            betas,
            wire,
            http,
            default_headers: headers,
            base_url: config.base_url,
            defaults,
            attribution_callback: config.attribution_callback,
            bearer_resolver: config.bearer_resolver,
            header_injector: config.header_injector,
            codex_child: config.codex_child,
            endpoint,
            input_byte_limit: None,
            first_use_noted: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Bound a side call before any HTTP attempt. The caller reserves output
    /// tokens and treats each input byte as at most one token.
    pub fn with_input_byte_limit(mut self, limit: usize) -> Self {
        self.input_byte_limit = Some(limit);
        self
    }

    fn check_input_bytes(&self, bytes: usize) -> Result<()> {
        if self.input_byte_limit.is_some_and(|limit| bytes > limit) {
            return Err(RequestValidationError::EncodedBodyTooLarge { bytes: bytes as u64 }.into());
        }
        Ok(())
    }

    pub fn api_backend(&self) -> ApiBackend {
        self.defaults.api_backend.clone()
    }

    /// Give the bearer resolver its pre-send hook before [`Self::post`] reads it.
    /// Awaited separately because `post` is sync (its callers hand the builder straight to `send()`).
    async fn prepare_bearer(&self) {
        if let Some(resolver) = &self.bearer_resolver {
            resolver.prepare_for_send().await;
        }
    }

    /// The credential tail is captured at build time — see [`SentRequest`] for
    /// why a record-time re-read would race the recovery a 401 triggers.
    fn post(&self, url: impl reqwest::IntoUrl) -> SentRequest {
        if !self.first_use_noted.load(Ordering::Relaxed)
            && !self.first_use_noted.swap(true, Ordering::Relaxed)
        {
            crate::prewarm::note_first_sampling_use(&self.base_url);
        }
        let mut headers = self.default_headers.clone();
        if let Some(resolver) = &self.bearer_resolver {
            // Sole auth source: without a live bearer, send no credential rather than a stale seed key.
            headers.remove(AUTHORIZATION);
            headers.remove(HeaderName::from_static("x-api-key"));
            headers.remove(HeaderName::from_static("x-goog-api-key"));
            if let Some(fresh) = resolver.current_bearer() {
                match self.defaults.auth_scheme {
                    AuthScheme::XApiKey | AuthScheme::XGoogApiKey => {
                        let name = self
                            .defaults
                            .auth_scheme
                            .key_header_name()
                            .expect("key-style scheme has a header name");
                        if let Ok(v) = HeaderValue::from_str(&fresh) {
                            headers.insert(HeaderName::from_static(name), v);
                        }
                    }
                    AuthScheme::Bearer => {
                        if let Ok(v) = HeaderValue::from_str(&format!("Bearer {fresh}")) {
                            headers.insert(AUTHORIZATION, v);
                        }
                    }
                }
            }
        }
        {
            tracing::info!(
                target: crate::sampling_log::TARGET,
                event = "client_post",
                base_url = %self.base_url,
                model = %self.defaults.model,
                api_backend = ?self.defaults.api_backend,
                auth_scheme = ?self.defaults.auth_scheme,
                has_bearer_resolver = self.bearer_resolver.is_some(),
                has_authorization_header = headers.get(AUTHORIZATION).is_some(),
                has_x_api_key_header = headers.get(HeaderName::from_static("x-api-key")).is_some(),
            );
        }
        let sent_bearer = Self::sent_fragment_from_headers(&headers, &self.defaults.auth_scheme);
        if let Some(injector) = &self.header_injector {
            // Telemetry may add tracing, never credentials.
            let mut injected = HeaderMap::new();
            injector.inject(&mut injected);
            injected.remove(AUTHORIZATION);
            injected.remove("x-api-key");
            injected.remove("x-goog-api-key");
            for (name, value) in &injected {
                headers.append(name, value.clone());
            }
        }
        let empty_grok_names: Vec<_> = headers
            .keys()
            .filter(|name| {
                name.as_str().starts_with("x-grok-")
                    && headers.get_all(*name).iter().any(HeaderValue::is_empty)
            })
            .cloned()
            .collect();
        for name in empty_grok_names {
            let nonempty: Vec<_> = headers
                .get_all(&name)
                .iter()
                .filter(|value| !value.is_empty())
                .cloned()
                .collect();
            // Removing a name must not discard its nonempty siblings.
            headers.remove(&name);
            for value in nonempty {
                headers.append(name.clone(), value);
            }
        }
        Self::filter_headers(
            &self.provider,
            &self.defaults.api_backend,
            &self.base_url,
            &mut headers,
        );
        SentRequest {
            builder: self.http.post(url).headers(headers),
            sent_bearer,
        }
    }

    /// Must run before the span gets its first child, which starts it and freezes its parent.
    fn adopt_traceparent(&self, span: &tracing::Span, traceparent: Option<&str>) {
        if let Some(injector) = &self.header_injector
            && let Some(traceparent) = traceparent
            && !span.is_disabled()
        {
            injector.set_span_parent(span, traceparent);
        }
    }

    /// Tail fragment of the credential in `headers`: the key header of a key-style scheme
    /// (`x-api-key` / `x-goog-api-key`) or `Authorization`.
    /// The fragment length is [`crate::attribution::BEARER_SUFFIX_LEN`].
    fn sent_fragment_from_headers(headers: &HeaderMap, scheme: &AuthScheme) -> Option<String> {
        let raw = match scheme.key_header_name() {
            Some(name) => headers
                .get(HeaderName::from_static(name))
                .and_then(|v| v.to_str().ok()),
            None => headers
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer ")),
        };
        raw.map(|s| bearer_suffix(s).to_string())
    }

    /// Best-effort *build-time* view of what the next request would carry (resolver-authoritative).
    /// For request-start diagnostics ([`Self::auth_info`]) only.
    /// 401 attribution must use the fragment captured by [`Self::post`], which cannot race a recovery.
    fn current_sent_bearer_suffix(&self) -> Option<String> {
        if self.bearer_resolver.is_some() {
            return self
                .bearer_resolver
                .as_ref()
                .and_then(|r| r.current_bearer())
                .map(|s| bearer_suffix(&s).to_string());
        }
        Self::sent_fragment_from_headers(&self.default_headers, &self.defaults.auth_scheme)
    }

    /// Invoke the optional 401 attribution callback for one logical 401 response.
    /// The emit happens at the lowest layer that saw the status, so higher layers that react to a 401 must not emit a duplicate event.
    /// `sent_suffix` is the fragment [`Self::post`] captured for the rejected request.
    fn record_401_attribution(
        &self,
        consumer: crate::attribution::SamplingConsumer,
        sent_suffix: Option<&str>,
    ) {
        if let Some(cb) = self.attribution_callback.as_ref() {
            cb.record_401(consumer, sent_suffix);
        }
    }

    pub fn auth_info(&self) -> crate::sampling_log::AuthInfo {
        let auth_prefix = self.current_sent_bearer_suffix();
        let auth_type = match (&self.defaults.auth_scheme, &auth_prefix) {
            (AuthScheme::XApiKey, Some(_)) => "x-api-key",
            (AuthScheme::XGoogApiKey, Some(_)) => "x-goog-api-key",
            (AuthScheme::Bearer, Some(_)) => "bearer",
            (_, None) => "none",
        };
        crate::sampling_log::AuthInfo {
            auth_type,
            auth_prefix,
        }
    }

    fn is_sensitive_header(name: &str) -> bool {
        let lower = name.to_lowercase();
        lower.contains("authorization")
            || lower.contains("api-key")
            || lower.contains("apikey")
            || lower.contains("token")
            || lower.contains("secret")
    }

    /// Short lossy body snippet for error logs (never user-facing).
    fn body_preview(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).chars().take(500).collect()
    }

    /// Log all headers from a request at debug level (redacting sensitive values).
    fn log_request_headers(request: &reqwest::Request, endpoint_name: &str) {
        for (name, value) in request.headers().iter() {
            let value_str = if Self::is_sensitive_header(name.as_str()) {
                "[REDACTED]"
            } else {
                value.to_str().unwrap_or("[non-utf8]")
            };
            tracing::debug!(
                header_name = %name,
                header_value = %value_str,
                "Request header ({})",
                endpoint_name
            );
        }
    }

    fn output_ceiling(&self) -> u32 {
        self.wire.max_output_tokens.map_or(u32::MAX, std::num::NonZeroU32::get)
    }

    fn validate_output_budget(&self, max_tokens: u32) -> Result<()> {
        let max_output_tokens = self.output_ceiling();
        if !(1..=max_output_tokens).contains(&max_tokens) {
            return Err(RequestValidationError::MaxTokensOutOfRange {
                max_tokens,
                max_output_tokens,
            }.into());
        }
        Ok(())
    }

    /// Check exactly the value about to be encoded, after all raw replacements.
    fn outbound_lint_gate(
        &self,
        model_id: &str,
        body: &serde_json::Value,
        streaming: bool,
    ) -> Result<()> {
        use xai_grok_sampling_types::conversation::{outbound_lint, projection::model_boundary_class};
        let max = body.get("max_output_tokens").and_then(serde_json::Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(RequestValidationError::MissingRequiredField { field: "max_output_tokens" })?;
        self.validate_output_budget(max)?;
        if body.get("stream").and_then(serde_json::Value::as_bool).unwrap_or(false) != streaming {
            return Err(RequestValidationError::WirePolicyMismatch { field: "stream" }.into());
        }
        let violations = outbound_lint::lint_outbound_request(model_boundary_class(model_id), body);
        Self::reject_violations(violations)
    }

    fn reject_violations(
        violations: Vec<xai_grok_sampling_types::conversation::outbound_lint::LintViolation>,
    ) -> Result<()> {
        let Some(first) = violations.first() else {
            return Ok(());
        };
        // Observed values can contain provider data. Emit rule IDs only.
        let rules: Vec<_> = violations.iter().map(|v| v.rule).collect();
        tracing::warn!(
            target: crate::sampling_log::TARGET,
            rules = %rules.join(","),
            n = rules.len(),
            "shell.request.outbound_lint_violations"
        );
        Err(RequestValidationError::WirePolicyMismatch { field: first.rule }.into())
    }

    fn endpoint(&self, path: &str) -> String {
        self.endpoint.url_for_path(path)
    }

    fn apply_defaults(&self, mut request: ChatCompletionRequest) -> Result<ChatCompletionRequest> {
        if request.model.is_none() {
            request.model = Some(self.defaults.model.clone());
        }

        let max = request.max_tokens.get_or_insert_with(|| {
            self.defaults.max_completion_tokens.unwrap_or_else(|| {
                xai_grok_sampling_types::responses_budget_fallback(
                    request.model.as_deref().unwrap_or_default(),
                ).min(self.output_ceiling())
            })
        });
        self.validate_output_budget(*max)?;

        if request.temperature.is_none() {
            request.temperature = self.defaults.temperature;
        }

        if request.top_p.is_none() {
            request.top_p = self.defaults.top_p;
        }

        Ok(request)
    }

    /// `sent_bearer` is the fragment [`Self::post`] captured for the request that produced `response` (401 attribution).
    async fn handle_response(
        &self,
        response: reqwest::Response,
        sent_bearer: Option<&str>,
    ) -> Result<ChatCompletionResponse> {
        let status = response.status();
        let model_metadata = extract_model_metadata(response.headers());
        let retry_after_secs = extract_retry_after(response.headers());
        let should_retry = extract_should_retry(response.headers());
        let bytes = response.bytes().await?;

        if !status.is_success() {
            if let Some(error) = classify_rejection(ApiBackend::ChatCompletions, status, should_retry, &bytes) {
                return Err(error);
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                self.record_401_attribution(
                    crate::attribution::SamplingConsumer::ChatCompletions,
                    sent_bearer,
                );
                let server_message = user_facing_api_error_message(status, bytes.as_ref());
                return Err(auth_rejected(
                    format!("Unauthorized (401): {server_message}"),
                    sent_bearer,
                ));
            }
            let message = user_facing_api_error_message(status, bytes.as_ref());
            return Err(SamplingError::Api {
                status,
                message,
                model_metadata,
                retry_after_secs,
                should_retry,
                error_code: parse_error_code(bytes.as_ref()),
            });
        }

        let mut completion = serde_json::from_slice::<ChatCompletionResponse>(&bytes).map_err(|e| {
            if let Some(refusal) = chat_policy_error(&bytes) {
                return refusal;
            }
            let raw_body = String::from_utf8_lossy(&bytes);
            tracing::error!(
                error = %e,
                raw_body = %raw_body,
                "Failed to deserialize ChatCompletionResponse"
            );
            SamplingError::Serialization(e)
        })?;
        if completion.choices.is_empty()
            || completion.choices.iter().any(|choice| choice.finish_reason.is_none())
        {
            return Err(chat_policy_error(&bytes).unwrap_or_else(|| {
                SamplingError::serialization_message("Missing Chat finish_reason")
            }));
        }
        if completion.choices.iter().any(|choice| {
            choice.message.refusal.is_some()
                || choice.finish_reason == Some(xai_grok_sampling_types::FinishReason::ContentFilter)
        }) {
            for choice in &mut completion.choices {
                choice.finish_reason = Some(xai_grok_sampling_types::FinishReason::ContentFilter);
                choice.message.tool_calls.clear();
                choice.message.content = None;
                choice.message.reasoning_content = None;
            }
        }
        Ok(completion)
    }

    // =========================================================================
    // Chat Completions API
    // =========================================================================

    pub async fn chat_completion(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse> {
        let payload = self.apply_defaults(request)?;
        let x_grok_conv_id = &payload.x_grok_conv_id.clone().unwrap_or_default();
        let x_grok_req_id = &payload.x_grok_req_id.clone().unwrap_or_default();
        let model_id = payload.model.clone().unwrap_or_default();

        let request_region = crate::span_timing::Region::from_span(tracing::info_span!(
            "sampling.nonstream_request",
            model = %model_id,
            status_code = tracing::field::Empty,
            success = tracing::field::Empty,
        ));

        tracing::debug!(
            base_url = %self.base_url,
            model_id = %model_id,
            "Sending chat completion request"
        );

        let grok_headers = GrokRequestHeaders {
            conv_id: x_grok_conv_id,
            req_id: x_grok_req_id,
            model_id: &model_id,
            session_id: payload.x_grok_session_id.as_deref().unwrap_or_default(),
            turn_idx: payload.x_grok_turn_idx.as_deref(),
            transient_retry: payload.x_grok_transient_retry.as_deref(),
            agent_id: payload.x_grok_agent_id.as_deref().unwrap_or_default(),
            deployment_id: payload.x_grok_deployment_id.as_deref(),
            user_id: payload.x_grok_user_id.as_deref(),
        };
        self.prepare_bearer().await;
        let SentRequest {
            builder,
            sent_bearer,
        } = self.post(self.endpoint("chat/completions"));
        let built_request = self
            .build_json_request(grok_headers.apply(self, builder), &payload)
            .await?;
        let response = self.send(built_request).await?;

        let status = response.status();
        request_region
            .span()
            .record("status_code", status.as_u16() as i64);
        request_region.span().record("success", status.is_success());

        self.handle_response(response, sent_bearer.as_deref()).await
    }

    /// Embedding requests share the route's auth, mTLS, fixed headers, query
    /// parameters and final origin check. A missing live credential fails closed.
    pub async fn post_embedding(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<reqwest::Response> {
        if self.wire.embeddings == xai_grok_sampling_types::Embeddings::None {
            return Err(SamplingError::InvalidConfiguration(
                "embeddings unavailable",
            ));
        }
        self.prepare_bearer().await;
        let request = self.post(self.endpoint(path));
        if request.sent_bearer.is_none() {
            return Err(SamplingError::InvalidConfiguration(
                "missing embedding credential",
            ));
        }
        let builder = request.builder.timeout(std::time::Duration::from_secs(60));
        let request = self.build_json_request(builder, body).await?;
        self.send(request).await
    }

    /// Serialize `payload` onto `builder` the way `RequestBuilder::json` does
    /// (a caller-set `Content-Type` wins), zstd-compressing large bodies when
    /// the shell marked this endpoint as accepting it.
    async fn build_json_request<T: Serialize + ?Sized>(
        &self,
        builder: reqwest::RequestBuilder,
        payload: &T,
    ) -> Result<reqwest::Request> {
        let json = serde_json::to_vec(payload).map_err(|e| {
            tracing::error!("Failed to serialize request body: {}", e);
            SamplingError::Serialization(e)
        })?;
        let mut request = builder.build().map_err(|e| {
            tracing::error!("Failed to build HTTP request: {}", e);
            SamplingError::Http(e)
        })?;
        if !request.headers().contains_key(CONTENT_TYPE) {
            request
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        self.check_input_bytes(json.len())?;
        let body = if should_compress(self.defaults.request_compression, json.len()) {
            match compress_body(&json).await {
                Some(compressed) => {
                    request
                        .headers_mut()
                        .insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
                    compressed
                }
                None => json,
            }
        } else {
            json
        };
        *request.body_mut() = Some(reqwest::Body::from(body));
        Ok(request)
    }

    fn filter_headers(
        provider: &xai_grok_shell_base::provider::ProviderConfig,
        backend: &ApiBackend,
        url: &str,
        headers: &mut HeaderMap,
    ) {
        if *backend == ApiBackend::Interactions {
            headers.remove("api-revision");
        }
        let forbidden: Vec<_> = headers
            .keys()
            .filter(|key| !provider.permits_header(key.as_str(), url))
            .cloned()
            .collect();
        for key in forbidden {
            headers.remove(key);
        }
    }

    /// Last writer on every send, including the compact endpoint and HTTP/1 retries.
    fn finalize_headers(&self, request: &mut reqwest::Request) -> Result<()> {
        let url = request.url().clone();
        if !reqwest::Url::parse(&self.base_url).is_ok_and(|base| base.origin() == url.origin()) {
            return Err(SamplingError::InvalidConfiguration(
                "request left the bound origin",
            ));
        }
        if self.provider.auth_method == xai_grok_shell_base::provider::AuthMethod::SessionToken
            && (!self.provider.allows_session(&self.base_url)
                || !xai_grok_shell_base::util::is_xai_api_bearer_url(url.as_str()))
        {
            return Err(SamplingError::InvalidConfiguration(
                "session token destination is not trusted",
            ));
        }
        Self::filter_headers(
            &self.provider,
            &self.defaults.api_backend,
            url.as_str(),
            request.headers_mut(),
        );
        self.stamp_responses_headers(request)?;
        let headers: Vec<_> = request.headers().iter()
            .map(|(name, value)| (name.as_str(), value.to_str().unwrap_or_default()))
            .collect();
        Self::reject_violations(
            xai_grok_sampling_types::conversation::outbound_lint::lint_outbound_headers(&headers),
        )
    }

    fn finalize_messages_headers(
        &self,
        request: &mut reqwest::Request,
        attempt: &crate::beta::BetaAttempt,
    ) -> Result<()> {
        self.finalize_headers(request)?;
        if !attempt.sent.is_empty() {
            let value = attempt
                .sent
                .iter()
                .map(|beta| beta.as_str())
                .collect::<Vec<_>>()
                .join(",");
            request.headers_mut().insert(
                "anthropic-beta",
                HeaderValue::from_str(&value).map_err(|_| {
                    SamplingError::InvalidConfiguration("invalid typed beta header")
                })?,
            );
        }
        Ok(())
    }

    async fn send(&self, mut request: reqwest::Request) -> Result<reqwest::Response> {
        self.finalize_headers(&mut request)?;
        self.send_finalized(request).await
    }

    async fn send_finalized(&self, request: reqwest::Request) -> Result<reqwest::Response> {
        self.http
            .execute(request)
            .await
            .inspect_err(|e| tracing::debug!("HTTP request failed: {}", e))
            .map_err(Into::into)
    }

    async fn execute_stream_request(
        &self,
        mut built_request: reqwest::Request,
        span_timing: &mut StreamSpanTiming,
    ) -> Result<reqwest::Response> {
        self.finalize_headers(&mut built_request)?;
        self.execute_finalized_stream(built_request, span_timing)
            .await
    }

    async fn execute_finalized_stream(
        &self,
        built_request: reqwest::Request,
        span_timing: &mut StreamSpanTiming,
    ) -> Result<reqwest::Response> {
        if self.input_byte_limit.is_some() {
            let bytes = built_request.body().and_then(reqwest::Body::as_bytes)
                .ok_or(SamplingError::InvalidConfiguration("unbounded utility request"))?;
            self.check_input_bytes(bytes.len())?;
        }
        span_timing.record_request_build();
        let response = self.http.execute(built_request).await.map_err(|e| {
            tracing::debug!("HTTP request failed: {}", e);
            span_timing.record_transport_failure(&e.to_string());
            e
        })?;
        span_timing.record_response_headers();
        Ok(response)
    }

    /// Start a streaming chat completion request. Returns a stream of typed chunks.
    pub async fn chat_completion_stream(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<(
        BoxStream<'static, Result<ChatCompletionChunk>>,
        Option<ResponseModelMetadata>,
    )> {
        let region = crate::span_timing::stream_span!(
            "http.chat_completion_stream",
            endpoint = %self.endpoint("chat/completions"),
            model_id = request.model.as_deref().unwrap_or(""),
        );
        self.adopt_traceparent(region.span(), request.traceparent.as_deref());
        if region.span().is_disabled() {
            self.chat_completion_stream_inner(request, region).await
        } else {
            let span = region.span().clone();
            self.chat_completion_stream_inner(request, region)
                .instrument(span)
                .await
        }
    }

    async fn chat_completion_stream_inner(
        &self,
        request: ChatCompletionRequest,
        region: crate::span_timing::Region,
    ) -> Result<(
        BoxStream<'static, Result<ChatCompletionChunk>>,
        Option<ResponseModelMetadata>,
    )> {
        let mut span_timing = StreamSpanTiming::start(region);
        let payload = self.apply_defaults(request)?;
        let x_grok_conv_id = &payload.x_grok_conv_id.clone().unwrap_or_default();
        let x_grok_req_id = &payload.x_grok_req_id.clone().unwrap_or_default();
        let model_id = payload.model.clone().unwrap_or_default();

        // Wrap the request with streaming fields and serialize once.
        let streaming_request = StreamingChatRequest {
            inner: &payload,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
        };

        let grok_headers = GrokRequestHeaders {
            conv_id: x_grok_conv_id,
            req_id: x_grok_req_id,
            model_id: &model_id,
            session_id: payload.x_grok_session_id.as_deref().unwrap_or_default(),
            turn_idx: payload.x_grok_turn_idx.as_deref(),
            transient_retry: payload.x_grok_transient_retry.as_deref(),
            agent_id: payload.x_grok_agent_id.as_deref().unwrap_or_default(),
            deployment_id: payload.x_grok_deployment_id.as_deref(),
            user_id: payload.x_grok_user_id.as_deref(),
        };
        self.prepare_bearer().await;
        let SentRequest {
            builder,
            sent_bearer,
        } = self.post(self.endpoint("chat/completions"));
        let http_request = grok_headers
            .apply(self, builder)
            .header(ACCEPT, HeaderValue::from_static("text/event-stream"));
        let built_request = self
            .build_json_request(http_request, &streaming_request)
            .await?;

        tracing::debug!(
            url = %built_request.url(),
            method = %built_request.method(),
            "Sending chat/completions request"
        );
        Self::log_request_headers(&built_request, "chat/completions");
        let response = self
            .execute_stream_request(built_request, &mut span_timing)
            .await?;

        let status = response.status();
        if let Some(received) = &self.attempt_status {
            received.store(status.as_u16(), std::sync::atomic::Ordering::Relaxed);
        }
        span_timing
            .span()
            .record(STATUS_CODE, status.as_u16() as i64);
        span_timing.span().record(SUCCESS, status.is_success());
        let model_metadata = extract_model_metadata(response.headers());
        let retry_after_secs = extract_retry_after(response.headers());
        let should_retry = extract_should_retry(response.headers());
        if !status.is_success() {
            let bytes = response.bytes().await?;
            if let Some(error) = classify_rejection(ApiBackend::ChatCompletions, status, should_retry, &bytes) {
                return Err(error);
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                span_timing.span().record(ERROR, "unauthorized (401)");
                self.record_401_attribution(
                    crate::attribution::SamplingConsumer::ChatCompletionsStream,
                    sent_bearer.as_deref(),
                );
                let endpoint = self.endpoint("chat/completions");
                let server_message = user_facing_api_error_message(status, bytes.as_ref());
                return Err(auth_rejected(
                    format!("Unauthorized (401) from {endpoint}: {server_message}"),
                    sent_bearer.as_deref(),
                ));
            }
            let message = user_facing_api_error_message(status, bytes.as_ref());
            span_timing.span().record(ERROR, message.as_str());
            tracing::error!(
                status = %status,
                error_message = %message,
                body_preview = %Self::body_preview(bytes.as_ref()),
                model_id = %model_id,
                "chat/completions API error"
            );
            return Err(SamplingError::Api {
                status,
                message,
                model_metadata,
                retry_after_secs,
                should_retry,
                error_code: parse_error_code(bytes.as_ref()),
            });
        }

        // Strip UTF-8 BOM if present: eventsource-stream 0.2.3 incorrectly slices BOM at byte 1 instead of 3.
        const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
        let mut is_first = true;
        let byte_stream = response.bytes_stream().map(move |result| {
            result.map(|bytes| {
                if is_first {
                    is_first = false;
                    if bytes.starts_with(UTF8_BOM) {
                        return bytes.slice(UTF8_BOM.len()..);
                    }
                }
                bytes
            })
        });

        let event_stream = byte_stream.eventsource();

        // Map SSE events into ChatCompletionChunk.
        // Uses `scan` so that `[DONE]` and transport errors both terminate the stream (`None`)
        // The first transport error is emitted to the consumer, then subsequent polls return `None`
        let chunks = event_stream
            .scan(false, |had_transport_error, event_res| {
                if *had_transport_error {
                    return std::future::ready(None);
                }
                let item = match event_res {
                    Ok(event) => {
                        let data = &event.data;
                        if data == "[DONE]" {
                            return std::future::ready(None);
                        }

                        tracing::info!(
                            target: crate::sampling_log::TARGET,
                            event = "sse_chunk",
                            backend = "chat_completions",
                            data = %data,
                        );

                        if let Some(stream_error) = try_parse_stream_error(data) {
                            Some(Err(stream_error))
                        } else {
                            Some(
                                serde_json::from_str::<ChatCompletionChunk>(data).map_err(|e| {
                                    if let Some(refusal) = chat_policy_error(data.as_bytes()) {
                                        return refusal;
                                    }
                                    tracing::error!(
                                        error = %e,
                                        raw_data = %data,
                                        "Failed to deserialize ChatCompletionChunk from stream"
                                    );
                                    SamplingError::Serialization(e)
                                }),
                            )
                        }
                    }
                    Err(e) => {
                        *had_transport_error = true;
                        Some(Err(sse_error(e)))
                    }
                };
                std::future::ready(item)
            })
            .boxed();

        Ok((
            span_timing.hold_until_first_content(chunks, chat_chunk_class),
            model_metadata,
        ))
    }

    // =========================================================================
    // Responses API
    // =========================================================================

    fn apply_route_options(&self, body: &mut serde_json::Value) -> Result<()> {
        let quirks = self.provider.quirks;
        if !quirks.supports_store_false
            && body.get("store") == Some(&serde_json::Value::Bool(false))
        {
            return Err(SamplingError::InvalidConfiguration(
                "route cannot honor store=false",
            ));
        }
        if quirks.requires_prompt_cache_key
            && body
                .get("prompt_cache_key")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|key| key.trim().is_empty())
        {
            return Err(SamplingError::InvalidConfiguration(
                "route requires a prompt cache key",
            ));
        }
        if let Some(object) = body.as_object_mut()
            && !self.allow_24h()
        {
            if object
                .get("prompt_cache_retention")
                .and_then(serde_json::Value::as_str)
                == Some("24h")
            {
                object.remove("prompt_cache_retention");
            }
            if let Some(options) = object
                .get_mut("prompt_cache_options")
                .and_then(serde_json::Value::as_object_mut)
                && options.get("retention").and_then(serde_json::Value::as_str) == Some("24h")
            {
                options.remove("retention");
            }
        }
        append_response_includes(body, &self.defaults.extra_response_includes);
        if !(self.defaults.api_backend == ApiBackend::Responses
            && quirks.supports_no_inline_citations
            && self.wire.hosted_tools.backend_search
            && xai_grok_shell_base::util::is_trusted_xai_https_url(&self.base_url))
            && let Some(items) = body
                .get_mut("include")
                .and_then(serde_json::Value::as_array_mut)
        {
            items.retain(|value| value != "no_inline_citations");
        }
        Ok(())
    }

    fn apply_response_defaults(&self, request: &mut CreateResponseWrapper) -> Result<()> {
        if request.inner.model.is_none() {
            request.inner.model = Some(self.defaults.model.clone());
        }

        if request.inner.temperature.is_none() {
            request.inner.temperature = self.defaults.temperature;
        }

        if request.inner.top_p.is_none() {
            request.inner.top_p = self.defaults.top_p;
        }

        if request.inner.max_output_tokens.is_none() {
            request.inner.max_output_tokens = self.defaults.max_completion_tokens;
        }

        // ANTHROPIC-WIRE-1 (cut 1, defense in depth on the raw responses
        // path): the Responses wire must never serialize an omitted
        // max_output_tokens — an omitted field takes the per-model upstream
        // (proxy/LiteLLM) default (4,096 for claude-opus-5, probe A,
        // 2026-09-15), consumed 100% by default-on reasoning. No budget
        // after the model default: the alias-aware R5 table row, else the
        // 64K floor.
        if request.inner.max_output_tokens.is_none() {
            let model = request.inner.model.as_deref().unwrap_or_default();
            request.inner.max_output_tokens =
                Some(xai_grok_sampling_types::responses_budget_fallback(model).min(self.output_ceiling()));
        }

        if self.provider.quirks.requires_prompt_cache_key
            && request
                .inner
                .prompt_cache_key
                .as_deref()
                .is_none_or(|key| key.trim().is_empty())
        {
            request.inner.prompt_cache_key = request
                .x_grok_conv_id
                .clone()
                .or_else(|| request.x_grok_session_id.clone());
        }
        // The API defaults `store` to true, which breaks ZDR compliance
        if request.inner.store.is_none() {
            request.inner.store = Some(false);
        }

        if let Some(summary) = self.defaults.reasoning_summary {
            let summary = summary.to_responses_api();
            match request.inner.reasoning.as_mut() {
                Some(reasoning) => reasoning.summary = summary,
                None if summary.is_some() => {
                    request.inner.reasoning = Some(rs::Reasoning {
                        effort: None,
                        summary,
                        mode: None,
                        context: None,
                    });
                }
                None => {}
            }
        }

        // Include encrypted reasoning content if not specified
        let includes = request.inner.include.get_or_insert_with(Vec::new);
        if !includes.contains(&rs::IncludeEnum::ReasoningEncryptedContent) {
            includes.push(rs::IncludeEnum::ReasoningEncryptedContent);
        }

        Ok(())
    }

    /// Create a response using the Responses API (non-streaming).
    pub async fn create_response(
        &self,
        mut request: CreateResponseWrapper,
        d_anchor: &mut DAnchorState,
    ) -> Result<rs::Response> {
        self.apply_response_defaults(&mut request)?;

        let x_grok_conv_id = request.x_grok_conv_id.as_deref().unwrap_or_default();
        let x_grok_req_id = request.x_grok_req_id.as_deref().unwrap_or_default();
        let model_id = request.inner.model.clone().unwrap_or_default();

        let request_region = crate::span_timing::Region::from_span(tracing::info_span!(
            "sampling.nonstream_request",
            model = %model_id,
            status_code = tracing::field::Empty,
            success = tracing::field::Empty,
        ));

        // The trace field is process-local: upstream session code consumes it (and may upload a payload artifact); the sampler never forwards it
        // Drop it before we send
        request.trace.take();

        tracing::debug!("create_response: {:?}", &request);
        tracing::debug!("endpoint: {:?}", self.endpoint("responses"));

        let grok_headers = GrokRequestHeaders {
            conv_id: x_grok_conv_id,
            req_id: x_grok_req_id,
            model_id: &model_id,
            session_id: request.x_grok_session_id.as_deref().unwrap_or_default(),
            turn_idx: request.x_grok_turn_idx.as_deref(),
            transient_retry: request.x_grok_transient_retry.as_deref(),
            agent_id: request.x_grok_agent_id.as_deref().unwrap_or_default(),
            deployment_id: request.x_grok_deployment_id.as_deref(),
            user_id: request.x_grok_user_id.as_deref(),
        };
        let extra_tool_entries = std::mem::take(&mut request.extra_tool_entries);
        let mut request_body = serde_json::to_value(&request.inner).map_err(|e| {
            tracing::error!("Failed to serialize responses request: {}", e);
            SamplingError::Serialization(e)
        })?;
        splice_extra_tool_entries(&mut request_body, extra_tool_entries);
        // async-openai's ReasoningTextContent struct omits the `type` discriminator that the Responses API requires on input
        // Patch it in after serializing
        xai_grok_sampling_types::patch_reasoning_text_types(&mut request_body);
        // apex-ayl.69 (XW-EMPTYID-1): messages-wire sessions persist reasoning
        // ids as ""; synthesize the shared xw_ id pre-send (strict rows strip
        // it again downstream — REPLAY-1 ordering preserved).
        xai_grok_sampling_types::patch_reasoning_empty_ids(&mut request_body, &model_id);
        let raw_input_rebase =
            RawInputReplacementRebase::capture(&request_body, &request.raw_input_replacements)?;
        // Provider-specific patches (Codex Max/Ultra wire mapping, v2 policy,
        // content-type normalization for non-OpenAI shims). Suppress `<multi_agent_mode>`
        // when no delegation tool is present on the wire.
        let inject_multi_agent_mode = self.wire.multi_agent.supports_multi_agent_mode_tag
            && crate::provider::responses_body_has_delegation_tool(&request_body);
        let policy_item_injected = crate::provider::patch_responses_request_with_policy(
            &mut request_body,
            self.defaults.model_family,
            self.defaults.reasoning_effort,
            self.defaults.normalize_content_types,
            self.defaults.ultra_wire_effort,
            d_anchor,
            inject_multi_agent_mode,
        );
        // apex-ayl.77 (donor parity, open-grok@049664b5 client.rs:2406): strip
        // the ingress sentinel web-search action pre-egress — the wire keeps
        // the provider's original action-less shape.
        xai_grok_sampling_types::strip_sentinel_web_search_actions(&mut request_body);
        // Restore native values after provider edits to their typed placeholders.
        raw_input_rebase.restore(&mut request_body, policy_item_injected)?;
        // Transport seam: strict targets forbid non-empty reasoning.content
        // on replay (REPLAY-1); project per the per-model gate.
        crate::provider::project_strict_responses_input(
            &mut request_body,
            self.defaults.strict_responses_input,
        );
        let (response, sent_bearer, attempt, request_body) = self
            .post_responses(
                request_body,
                &grok_headers,
                &mut request.native_history,
                &request.deferred_seeds,
                responses_wire::ResponsesTransport::Unary,
                self.patch_mode(),
            )
            .await?;
        let status = response.status();
        request_region
            .span()
            .record("status_code", status.as_u16() as i64);
        request_region.span().record("success", status.is_success());
        let model_metadata = extract_model_metadata(response.headers());
        let retry_after_secs = extract_retry_after(response.headers());
        let should_retry = extract_should_retry(response.headers());
        let bytes = response.bytes().await?;

        if !status.is_success() {
            if let Some(error) = classify_rejection(ApiBackend::Responses, status, should_retry, &bytes) {
                return Err(crate::replay::with_responses_coordinate(error, &request_body));
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                self.record_401_attribution(
                    crate::attribution::SamplingConsumer::Responses,
                    sent_bearer.as_deref(),
                );
                let endpoint = self.endpoint("responses");
                let server_message = user_facing_api_error_message(status, bytes.as_ref());
                return Err(auth_rejected(
                    format!("Unauthorized (401) from {endpoint}: {server_message}"),
                    sent_bearer.as_deref(),
                ));
            }

            let message = user_facing_api_error_message(status, bytes.as_ref());
            tracing::warn!(
                status = %status,
                error_message = %message,
                body_preview = %Self::body_preview(bytes.as_ref()),
                model_id = %model_id,
                "responses API error"
            );
            return Err(SamplingError::Api {
                status,
                message,
                model_metadata,
                retry_after_secs,
                should_retry,
                error_code: parse_error_code(bytes.as_ref()),
            });
        }

        let mut response_obj = serde_json::from_slice::<rs::Response>(&bytes).map_err(|e| {
            if let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && let Some(policy) = responses_policy_error("", &serde_json::json!({"response": raw}))
            {
                return policy;
            }
            let raw_body = String::from_utf8_lossy(&bytes);
            tracing::error!(
                error = %e,
                raw_body = %raw_body,
                "Failed to deserialize rs::Response"
            );
            SamplingError::Serialization(e)
        })?;
        crate::stream::responses::validate_unary_terminal(&response_obj)?;
        attempt.terminal(&mut response_obj)?;
        Ok(response_obj)
    }

    /// Create a streaming response using the Responses API.
    ///
    /// Third element is the doom-loop collector, `Some` only when `doom_loop_recovery` is set.
    #[allow(clippy::type_complexity)]
    pub async fn create_response_stream(
        &self,
        request: CreateResponseWrapper,
        d_anchor: &mut DAnchorState,
    ) -> Result<(
        BoxStream<'static, Result<ResponsesStreamItem>>,
        Option<ResponseModelMetadata>,
        Option<crate::doom_loop::DoomLoopSignalCollector>,
    )> {
        let region = crate::span_timing::stream_span!(
            "http.create_response_stream",
            endpoint = %self.endpoint("responses"),
            model_id = request.inner.model.as_deref().unwrap_or(""),
        );
        self.adopt_traceparent(region.span(), request.traceparent.as_deref());
        if region.span().is_disabled() {
            self.create_response_stream_inner(request, region, d_anchor)
                .await
        } else {
            let span = region.span().clone();
            self.create_response_stream_inner(request, region, d_anchor)
                .instrument(span)
                .await
        }
    }

    #[allow(clippy::type_complexity)]
    async fn create_response_stream_inner(
        &self,
        mut request: CreateResponseWrapper,
        region: crate::span_timing::Region,
        d_anchor: &mut DAnchorState,
    ) -> Result<(
        BoxStream<'static, Result<ResponsesStreamItem>>,
        Option<ResponseModelMetadata>,
        Option<crate::doom_loop::DoomLoopSignalCollector>,
    )> {
        let mut span_timing = StreamSpanTiming::start(region);
        self.apply_response_defaults(&mut request)?;

        request.inner.stream = Some(true);

        let x_grok_conv_id = request.x_grok_conv_id.as_deref().unwrap_or_default();
        let x_grok_req_id = request.x_grok_req_id.as_deref().unwrap_or_default();
        let model_id = request.inner.model.clone().unwrap_or_default();

        // Drop process-local trace data (see note in `create_response`).
        request.trace.take();

        tracing::debug!(
            base_url = %self.base_url,
            model_id = model_id.as_str(),
            "Sending responses API stream request"
        );

        let grok_headers = GrokRequestHeaders {
            conv_id: x_grok_conv_id,
            req_id: x_grok_req_id,
            model_id: &model_id,
            session_id: request.x_grok_session_id.as_deref().unwrap_or_default(),
            turn_idx: request.x_grok_turn_idx.as_deref(),
            transient_retry: request.x_grok_transient_retry.as_deref(),
            agent_id: request.x_grok_agent_id.as_deref().unwrap_or_default(),
            deployment_id: request.x_grok_deployment_id.as_deref(),
            user_id: request.x_grok_user_id.as_deref(),
        };
        let extra_tool_entries = std::mem::take(&mut request.extra_tool_entries);
        let mut request_body = serde_json::to_value(&request.inner).map_err(|e| {
            tracing::error!("Failed to serialize responses request: {}", e);
            SamplingError::Serialization(e)
        })?;
        // Inject xAI-specific fields not in async-openai's CreateResponse type.
        if self.defaults.stream_tool_calls
            && let Some(obj) = request_body.as_object_mut()
        {
            obj.insert("stream_tool_calls".to_owned(), serde_json::json!(true));
        }
        splice_extra_tool_entries(&mut request_body, extra_tool_entries);
        xai_grok_sampling_types::patch_reasoning_text_types(&mut request_body);
        // apex-ayl.69 (XW-EMPTYID-1): the streaming send path — same
        // first-send empty-id repair as `create_response` above.
        xai_grok_sampling_types::patch_reasoning_empty_ids(&mut request_body, &model_id);
        let raw_input_rebase =
            RawInputReplacementRebase::capture(&request_body, &request.raw_input_replacements)?;
        // Provider-specific patches (Codex Max/Ultra wire mapping, v2 policy,
        // content-type normalization for non-OpenAI shims). Suppress `<multi_agent_mode>`
        // when no delegation tool is present on the wire.
        let inject_multi_agent_mode = self.wire.multi_agent.supports_multi_agent_mode_tag
            && crate::provider::responses_body_has_delegation_tool(&request_body);
        let policy_item_injected = crate::provider::patch_responses_request_with_policy(
            &mut request_body,
            self.defaults.model_family,
            self.defaults.reasoning_effort,
            self.defaults.normalize_content_types,
            self.defaults.ultra_wire_effort,
            d_anchor,
            inject_multi_agent_mode,
        );
        // apex-ayl.77 (donor parity, open-grok@049664b5 client.rs:2833): strip
        // the ingress sentinel web-search action pre-egress — the wire keeps
        // the provider's original action-less shape.
        xai_grok_sampling_types::strip_sentinel_web_search_actions(&mut request_body);
        // Restore native values after provider edits to their typed placeholders.
        raw_input_rebase.restore(&mut request_body, policy_item_injected)?;
        // Transport seam: strict targets forbid non-empty reasoning.content
        // on replay (REPLAY-1); project per the per-model gate.
        crate::provider::project_strict_responses_input(
            &mut request_body,
            self.defaults.strict_responses_input,
        );
        let doom_loop = self.defaults.doom_loop_recovery.map(crate::doom_loop::DoomLoopSignalCollector::new);
        let (response, sent_bearer, mut attempt, request_body) = self
            .post_responses(
                request_body,
                &grok_headers,
                &mut request.native_history,
                &request.deferred_seeds,
                responses_wire::ResponsesTransport::Stream(&mut span_timing),
                self.patch_mode(),
            )
            .await?;
        let status = response.status();
        if let Some(received) = &self.attempt_status {
            received.store(status.as_u16(), std::sync::atomic::Ordering::Relaxed);
        }
        span_timing
            .span()
            .record(STATUS_CODE, status.as_u16() as i64);
        span_timing.span().record(SUCCESS, status.is_success());
        if !status.is_success() {
            let model_metadata = extract_model_metadata(response.headers());
            let retry_after_secs = extract_retry_after(response.headers());
            let should_retry = extract_should_retry(response.headers());
            let bytes = response.bytes().await?;
            if let Some(error) = classify_rejection(ApiBackend::Responses, status, should_retry, &bytes) {
                return Err(crate::replay::with_responses_coordinate(error, &request_body));
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                span_timing.span().record(ERROR, "unauthorized (401)");
                self.record_401_attribution(
                    crate::attribution::SamplingConsumer::ResponsesStream,
                    sent_bearer.as_deref(),
                );
                let endpoint = self.endpoint("responses");
                let server_message = user_facing_api_error_message(status, bytes.as_ref());
                return Err(auth_rejected(
                    format!("Unauthorized (401) from {endpoint}: {server_message}"),
                    sent_bearer.as_deref(),
                ));
            }
            let message = user_facing_api_error_message(status, bytes.as_ref());
            span_timing.span().record(ERROR, message.as_str());
            tracing::error!(
                status = %status,
                error_message = %message,
                body_preview = %Self::body_preview(bytes.as_ref()),
                model_id = %model_id,
                "responses API error"
            );
            return Err(SamplingError::Api {
                status,
                message,
                model_metadata,
                retry_after_secs,
                should_retry,
                error_code: parse_error_code(bytes.as_ref()),
            });
        }

        let model_metadata = extract_model_metadata(response.headers());

        // Strip UTF-8 BOM if present
        const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
        let mut is_first = true;
        let byte_stream = response.bytes_stream().map(move |result| {
            result.map(|bytes| {
                if is_first {
                    is_first = false;
                    if bytes.starts_with(UTF8_BOM) {
                        return bytes.slice(UTF8_BOM.len()..);
                    }
                }
                bytes
            })
        });

        let event_stream = byte_stream.eventsource();

        let doom_loop_for_stream = doom_loop.clone();
        let responses_wire_dialect =
            responses_wire_dialect_for_model_family(self.defaults.model_family);
        let requested_model = model_id.clone();

        // Every non-terminal wire frame reaches layer 2. Frames without model
        // output become explicit heartbeats so idle accounting still sees
        // transport liveness.
        let events = event_stream
            .scan(false, move |had_transport_error, event_res| {
                if *had_transport_error {
                    return std::future::ready(None);
                }
                let item = match event_res {
                    Ok(event) => {
                        let data = &event.data;
                        if data == "[DONE]" {
                            return std::future::ready(None);
                        }

                        tracing::info!(
                            target: crate::sampling_log::TARGET,
                            event = "sse_chunk",
                            backend = "responses",
                            data = %data,
                        );

                        // Intercept the non-standard doom-loop event before typed deserialization
                        // async-openai's event enum does not know it and would fail to parse it
                        // With the check disabled, `is_check_event` still guards against a server emitting it without opt-in (rollout skew)
                        let swallow = match &doom_loop_for_stream {
                            Some(collector) => collector.absorb(&event.event, data),
                            None => is_check_event(&event.event, data),
                        };
                        if swallow {
                            Some(Ok(ResponsesStreamItem::Heartbeat))
                        } else {
                            Some(decode_responses_sse_frame_for_model(
                                &event.event,
                                data,
                                responses_wire_dialect,
                                &requested_model,
                            ).and_then(|item| attempt.normalize_event(item)))
                        }
                    }
                    Err(e) => {
                        *had_transport_error = true;
                        Some(Err(sse_error(e)))
                    }
                };
                std::future::ready(item)
            })
            .boxed();

        Ok((
            span_timing.hold_until_first_content(events, responses_stream_item_class),
            model_metadata,
            doom_loop,
        ))
    }

    // =========================================================================
    // Codex remote compaction v2 (streaming `/responses`)
    // =========================================================================

    /// Idempotently merge the v2 feature flag into the client's configured
    /// `x-codex-beta-features` default header, preserving any existing flags.
    fn codex_remote_compaction_v2_beta_header(&self) -> Result<HeaderValue> {
        let mut features = self
            .default_headers
            .get(X_CODEX_BETA_FEATURES_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|feature| !feature.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !features
            .iter()
            .any(|feature| feature == REMOTE_COMPACTION_V2_FEATURE)
        {
            features.push(REMOTE_COMPACTION_V2_FEATURE.to_owned());
        }
        HeaderValue::from_str(&features.join(",")).map_err(|_| {
            SamplingError::InvalidConfiguration("invalid x-codex-beta-features header")
        })
    }

    /// Serialize a remote-compaction-v2 request body: the full conversation
    /// as provider-visible input, the active instructions, native tool
    /// controls, and — unless `include_compaction_trigger` is `false`
    /// (COMPACT-BOUNDARM-1, apex-ayl.82) — the trailing
    /// `compaction_trigger` input item.
    ///
    /// Explicit instructions are authoritative: a redundant base system
    /// prompt input item is stripped so the model cannot see two conflicting
    /// system contexts. (Adaptation of open-grok's provider-adapter role
    /// patch, which is out of scope for the worktree.)
    fn codex_compaction_source(
        &self,
        request: &ConversationRequest,
        instructions: &str,
        include_compaction_trigger: bool,
        d_anchor: &mut DAnchorState,
    ) -> Result<serde_json::Value> {
        xai_grok_sampling_types::debug_assert_namespaced_tools_are_codex(request);
        let extra_tool_entries = request.responses_tool_entries();
        let raw_input_replacements = request.raw_responses_input_replacements(
            xai_grok_sampling_types::ResponsesReplayDialect::Codex,
        );

        let max_output_tokens = request
            .max_output_tokens
            .or(self.defaults.max_completion_tokens)
            .unwrap_or(20_000);
        if include_compaction_trigger && max_output_tokens < 20_000 {
            return Err(SamplingError::InvalidConfiguration(
                "Codex compaction_trigger requires max_output_tokens of at least 20000",
            ));
        }
        let mut inner: rs::CreateResponse = request.into();
        inner.max_output_tokens = Some(max_output_tokens);
        inner.instructions = (!instructions.is_empty()).then(|| instructions.to_owned());
        inner.parallel_tool_calls = Some(true);
        if inner.prompt_cache_key.is_none() {
            inner.prompt_cache_key = request
                .x_grok_conv_id
                .clone()
                .or_else(|| request.x_grok_session_id.clone());
        }
        inner.store = Some(false);
        inner.stream = Some(true);
        let include = inner.include.get_or_insert_with(Vec::new);
        if !include.contains(&rs::IncludeEnum::ReasoningEncryptedContent) {
            include.push(rs::IncludeEnum::ReasoningEncryptedContent);
        }
        let mut request_body = serde_json::to_value(inner).map_err(|error| {
            tracing::error!(%error, "failed to serialize Codex compaction v2 request");
            SamplingError::Serialization(error)
        })?;
        // Splice before any input mutation: replacement indexes are computed
        // against the full typed input.
        patch_raw_input_replacements(&mut request_body, &raw_input_replacements)?;
        if !instructions.is_empty() {
            if let Some(input) = request_body
                .get_mut("input")
                .and_then(serde_json::Value::as_array_mut)
            {
                input.retain(|item| {
                    item.get("role").and_then(serde_json::Value::as_str) != Some("system")
                });
            }
        }
        splice_extra_tool_entries(&mut request_body, extra_tool_entries);
        xai_grok_sampling_types::patch_reasoning_text_types(&mut request_body);
        // apex-ayl.69 (XW-EMPTYID-1): the compact request rides the full
        // conversation as provider-visible input — empty ids would ride it
        // too; cell = the compaction target row's model id.
        xai_grok_sampling_types::patch_reasoning_empty_ids(
            &mut request_body,
            request.model.as_deref().unwrap_or_default(),
        );
        // Provider-specific patches (Codex Max/Ultra wire mapping; never inject
        // `<multi_agent_mode>` on compaction request bodies).
        let _ = crate::provider::patch_responses_request_with_policy(
            &mut request_body,
            self.defaults.model_family,
            request.reasoning_effort,
            self.defaults.normalize_content_types,
            self.defaults.ultra_wire_effort,
            d_anchor,
            false,
        );
        // apex-ayl.77 (donor parity, open-grok@049664b5 client.rs:3038): strip
        // the ingress sentinel web-search action pre-egress — the wire keeps
        // the provider's original action-less shape.
        xai_grok_sampling_types::strip_sentinel_web_search_actions(&mut request_body);
        // Transport seam: strict targets forbid non-empty reasoning.content
        // on replay (REPLAY-1); project per the per-model gate.
        crate::provider::project_strict_responses_input(
            &mut request_body,
            self.defaults.strict_responses_input,
        );
        if let Some(obj) = request_body.as_object_mut()
            && obj
                .get("tool_choice")
                .is_none_or(serde_json::Value::is_null)
        {
            obj.insert(
                "tool_choice".to_owned(),
                serde_json::Value::String("auto".to_owned()),
            );
        }
        retain_codex_remote_compaction_v2_request_fields(&mut request_body)?;
        let input = request_body
            .get_mut("input")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or(SamplingError::InvalidConfiguration(
                "Codex remote compaction v2 request requires an input array",
            ))?;
        // COMPACT-BOUNDARM-1 (apex-ayl.82): the trailing trigger item is the
        // Codex-native remote_compaction_v2 protocol marker. A proxy that
        // does not model it 400s the request with `Unsupported Responses
        // API input item type: "compaction_trigger"` (Family 9); the v2
        // retry path re-issues with `include_compaction_trigger = false`
        // after the one model-bound strip (the incident compact-400 storm:
        // the same failing shape retried 15x before giving up).
        if include_compaction_trigger {
            input.push(serde_json::json!({"type": "compaction_trigger"}));
        }
        Ok(request_body)
    }

    #[cfg(test)]
    fn codex_compaction_request_body(
        &self,
        request: &ConversationRequest,
        instructions: &str,
        include_compaction_trigger: bool,
        d_anchor: &mut DAnchorState,
    ) -> Result<serde_json::Value> {
        let mut request_body = self.codex_compaction_source(
            request,
            instructions,
            include_compaction_trigger,
            d_anchor,
        )?;
        self.frame_responses(
            &mut request_body,
            request
                .x_grok_conv_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .or(request.x_grok_session_id.as_deref())
                .unwrap_or_default(),
            &request.deferred_seed_entries(),
            self.patch_mode(),
        )?;
        Ok(request_body)
    }

    /// Replace a Codex conversation history through remote compaction v2: a
    /// normal streaming `POST /responses` advertising
    /// `x-codex-beta-features: remote_compaction_v2`, ending with exactly one
    /// durable `compaction` output item plus a terminal `response.completed`.
    ///
    /// Authentication and account routing flow through the same live bearer
    /// resolver as inference. The dedicated collector never turns unrelated
    /// stream items into assistant history.
    pub async fn compact_codex_conversation_v2(
        &self,
        request: ConversationRequest,
        instructions: &str,
        include_compaction_trigger: bool,
    ) -> Result<CodexRemoteCompactionV2Result> {
        self.compact_codex_conversation_v2_with_mode(
            request,
            instructions,
            include_compaction_trigger,
            self.patch_mode(),
        )
        .await
    }

    async fn compact_codex_conversation_v2_with_mode(
        &self,
        mut request: ConversationRequest,
        instructions: &str,
        include_compaction_trigger: bool,
        mode: xai_grok_sampling_types::PatchMode,
    ) -> Result<CodexRemoteCompactionV2Result> {
        if responses_wire_dialect_for_model_family(self.defaults.model_family)
            != ResponsesWireDialect::Codex
            || self.defaults.api_backend != ApiBackend::Responses
        {
            return Err(SamplingError::InvalidConfiguration(
                "remote compaction v2 is available only for the Codex Responses provider",
            ));
        }
        if request.items.is_empty() {
            return Err(SamplingError::InvalidConfiguration(
                "remote compaction v2 requires non-empty conversation input",
            ));
        }

        self.apply_conversation_defaults(&mut request)?;
        // XW-ORPHAN-1 (apex-ayl.74): send-boundary orphan cleanup — drop
        // dangling `ToolResult`s before the body builder computes splice
        // indexes against the typed item positions (before any
        // `raw_responses_input_replacements` computation / `into()`).
        request.drop_orphaned_tool_results();
        // XW-ENC-AFFINITY-1 (apex-mf6): the typed send-boundary
        // deployment-affinity gate (D-ENC retired — this is the only
        // pre-serialization strip authority): per reasoning item, keep the
        // ciphertext on the gate's retain arms (mint tag == row pin, or
        // both untagged), strip on a known mismatch; carriers retain-only.
        let (gate_stripped, gate_retained, gate_carriers) =
            xai_grok_sampling_types::apply_enc_affinity_gate(
                &mut request.items,
                self.defaults.enc_affinity_pin.as_deref(),
            );
        if gate_stripped > 0 {
            tracing::debug!(
                stripped = gate_stripped,
                retained = gate_retained,
                carriers = gate_carriers,
                "affinity gate: stripped mismatched reasoning ciphertext at the send seam"
            );
        }
        let request_body = self.codex_compaction_source(
            &request,
            instructions,
            include_compaction_trigger,
            &mut DAnchorState::default(),
        )?;
        let endpoint = self.endpoint("responses");
        tracing::debug!(%endpoint, "sending Codex remote compaction v2 request");

        let grok_headers = GrokRequestHeaders {
            conv_id: request.x_grok_conv_id.as_deref().unwrap_or_default(),
            req_id: request.x_grok_req_id.as_deref().unwrap_or_default(),
            model_id: request.model.as_deref().unwrap_or_default(),
            session_id: request.x_grok_session_id.as_deref().unwrap_or_default(),
            turn_idx: request.x_grok_turn_idx.as_deref(),
            transient_retry: request.x_grok_transient_retry.as_deref(),
            agent_id: request.x_grok_agent_id.as_deref().unwrap_or_default(),
            deployment_id: request.x_grok_deployment_id.as_deref(),
            user_id: request.x_grok_user_id.as_deref(),
        };
        let (response, sent_bearer, _, request_body) = self
            .post_responses(
                request_body,
                &grok_headers,
                &mut None,
                &request.deferred_seed_entries(),
                responses_wire::ResponsesTransport::Compaction,
                mode,
            )
            .await?;

        let status = response.status();
        let model_metadata = extract_model_metadata(response.headers());
        let retry_after_secs = extract_retry_after(response.headers());
        let should_retry = extract_should_retry(response.headers());
        if !status.is_success() {
            let bytes = response.bytes().await.map_err(SamplingError::Http)?;
            if let Some(error) = classify_rejection(ApiBackend::Responses, status, should_retry, &bytes) {
                return Err(crate::replay::with_responses_coordinate(error, &request_body));
            }
            let server_message = user_facing_api_error_message(status, bytes.as_ref());
            if status == reqwest::StatusCode::UNAUTHORIZED {
                self.record_401_attribution(
                    crate::attribution::SamplingConsumer::ResponsesStream,
                    sent_bearer.as_deref(),
                );
                return Err(auth_rejected(
                    format!("Unauthorized (401) from {endpoint}: {server_message}"),
                    sent_bearer.as_deref(),
                ));
            }
            return Err(SamplingError::Api {
                status,
                message: server_message,
                model_metadata,
                retry_after_secs,
                should_retry,
                error_code: parse_error_code(bytes.as_ref()),
            });
        }

        // Strip UTF-8 BOM if present
        const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
        let mut is_first = true;
        let byte_stream = response.bytes_stream().map(move |result| {
            result.map(|bytes| {
                if is_first {
                    is_first = false;
                    if bytes.starts_with(UTF8_BOM) {
                        return bytes.slice(UTF8_BOM.len()..);
                    }
                }
                bytes
            })
        });
        let mut event_stream = byte_stream.eventsource();
        let mut collector = CodexRemoteCompactionV2Collector::default();
        while let Some(event) = event_stream.next().await {
            let event = event.map_err(|error| match sse_error(error) {
                SamplingError::Http(error) if error.is_timeout() => SamplingError::IdleTimeout {
                    elapsed_secs: CODEX_REMOTE_COMPACTION_V2_TIMEOUT_SECS,
                },
                other => other,
            })?;
            if event.data == "[DONE]" {
                break;
            }
            collector.absorb(&event.event, &event.data)?;
            if collector.saw_completed {
                break;
            }
        }
        collector.finish()
    }

    // =========================================================================
    // Anthropic Messages API
    // =========================================================================

    fn native_history_for_conversation(
        &self,
        request: &ConversationRequest,
    ) -> NativeHistoryRequest {
        request
            .native_history
            .clone()
            .unwrap_or_else(|| self.inactive_native_history())
    }

    fn inactive_native_history(&self) -> NativeHistoryRequest {
        NativeHistoryRequest::new(
            NativeHistoryRequestContext::captured(
                NativeHistoryRequirement::Inactive,
                NativeHistoryCapture {
                    history: NativeHistoryBoundary {
                        items: 0,
                        digest: String::new(),
                    },
                    history_revision: 0,
                    lineage: NativeLineage {
                        id: String::new(),
                        source_revision: 0,
                        source_digest: String::new(),
                    },
                    native_generation: 0,
                    high_water: 0,
                    projection_revision: 0,
                    strict_append_sequence: 0,
                    binding_generation: 0,
                    install_generation: 0,
                    issued_request: String::new(),
                    target: NativeReplayDomain {
                        backend: ApiBackend::Messages,
                        dialect: NativeReplayDialect::Messages,
                        model: String::new(),
                        row: String::new(),
                        provider: String::new(),
                        deployment: String::new(),
                        deployment_revision: String::new(),
                        endpoint: String::new(),
                        principal: String::new(),
                    },
                    execution: NativeHistoryExecution::Server,
                    original_admission: xai_grok_sampling_types::SearchAdmission {
                        supports_search_tool: false,
                        has_searchable_tools: false,
                    },
                    versions: NativeHistoryVersions {
                        schema: 0,
                        policy: 0,
                        projection: 0,
                        reader: 0,
                        limits: 0,
                    },
                },
                NativeHistoryWriteAuthority::SendOnly,
            ),
            None,
        )
    }

    fn check_native_conversation(
        &self,
        request: &mut ConversationRequest,
        native: &mut NativeHistoryRequest,
    ) -> Result<()> {
        if let Err(reason) = check_native_history_request(request, native.context(), native.plan())
        {
            request.invalidate_encoded();
            native.invalidate_plan();
            return Err(RequestValidationError::NativeHistory { reason }.into());
        }
        Ok(())
    }

    fn validate_native_messages_transport(
        &self,
        context: &NativeHistoryRequestContext,
        request: &reqwest::Request,
    ) -> Result<()> {
        if context.requirement() == NativeHistoryRequirement::Inactive {
            return Ok(());
        }
        let target = &context.capture().target;
        let stale = || {
            SamplingError::from(RequestValidationError::NativeHistory {
                reason: NativePlanRefusal::StaleContext,
            })
        };
        if self.api_backend() != ApiBackend::Messages
            || target.backend != ApiBackend::Messages
            || target.dialect != NativeReplayDialect::Messages
            || request.url().as_str() != target.endpoint
        {
            return Err(stale());
        }
        let bytes = request
            .body()
            .and_then(reqwest::Body::as_bytes)
            .ok_or_else(stale)?;
        let body: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| stale())?;
        if body.get("model").and_then(serde_json::Value::as_str) != Some(target.model.as_str()) {
            return Err(stale());
        }
        Ok(())
    }

    fn guard_native_responses(
        &self,
        native: &mut Option<xai_grok_sampling_types::request_validation::NativeHistoryRequest>,
        body: &serde_json::Value,
    ) -> Result<()> {
        use xai_grok_sampling_types::conversation::native_search_history::{
            validate_native_history_plan, NativeFinalCarrier, NativeHistoryRequirement,
            NativePlanRefusal,
        };
        use xai_grok_sampling_types::request_validation::RequestValidationError;
        let Some(native) = native else {
            return Ok(());
        };
        if native.context().requirement() == NativeHistoryRequirement::Inactive
            && native.plan().is_none()
        {
            return Ok(());
        }
        let error = |reason| {
            SamplingError::from(RequestValidationError::NativeHistory { reason })
        };
        if native.plan().is_none() {
            native.invalidate_plan();
            return Err(error(NativePlanRefusal::MissingPlan));
        }
        let bytes = match serde_json::to_vec(body) {
            Ok(bytes) => bytes,
            Err(_) => {
                native.invalidate_plan();
                return Err(error(NativePlanRefusal::FinalCarrierChanged));
            }
        };
        let actual = match NativeFinalCarrier::capture(bytes.into()) {
            Ok(carrier) => carrier,
            Err(_) => {
                native.invalidate_plan();
                return Err(error(NativePlanRefusal::FinalCarrierChanged));
            }
        };
        let carrier_matches = native.plan().unwrap().carrier() == &actual;
        if !carrier_matches {
            native.invalidate_plan();
            return Err(error(NativePlanRefusal::FinalCarrierChanged));
        }
        let validated = validate_native_history_plan(native.context(), native.plan(), &actual);
        if let Err(reason) = validated {
            native.invalidate_plan();
            return Err(error(reason));
        }
        Ok(())
    }

    fn validate_native_messages_http(
        &self,
        native: &mut NativeHistoryRequest,
        built: &reqwest::Request,
        expected: &EncodedMessagesRequest,
    ) -> Result<()> {
        let result = (|| {
            if native.context().requirement() == NativeHistoryRequirement::Inactive
                && native.plan().is_none()
            {
                if expected.needs_live_search_proof() {
                    return Err(RequestValidationError::NativeHistory {
                        reason: NativePlanRefusal::MissingPlan,
                    }.into());
                }
                return Ok(());
            }
            self.validate_native_messages_transport(native.context(), built)?;
            let changed = || {
                SamplingError::from(RequestValidationError::NativeHistory {
                    reason: NativePlanRefusal::FinalCarrierChanged,
                })
            };
            let bytes = built
                .body()
                .and_then(reqwest::Body::as_bytes)
                .ok_or_else(changed)?;
            let capture = |bytes: &[u8]| -> Result<NativeFinalCarrier> {
                if bytes.len() as u64 > xai_grok_sampling_types::request_validation::MAX_ENCODED_MESSAGES_REQUEST_BYTES {
                    return Err(changed());
                }
                let mut owned = Vec::new();
                owned
                    .try_reserve_exact(bytes.len())
                    .map_err(|_| changed())?;
                owned.extend_from_slice(bytes);
                NativeFinalCarrier::capture(owned.into()).map_err(|_| changed())
            };
            let actual = capture(bytes)?;
            let expected = capture(expected.as_bytes())?;
            validate_native_messages_send(native.context(), native.plan(), &actual, Some(&expected))
                .map(|_| ())
                .map_err(|reason| RequestValidationError::NativeHistory { reason }.into())
        })();
        if result.is_err() {
            native.invalidate_plan();
        }
        result
    }

    fn messages_output_ceiling(&self, model: &str) -> u32 {
        let route = self.wire.max_output_tokens.map(std::num::NonZeroU32::get);
        let catalog = xai_grok_sampling_types::messages_max_output_tokens_opt(model);
        route
            .into_iter()
            .chain(catalog)
            .min()
            .unwrap_or(ANTHROPIC_DEFAULT_MAX_TOKENS)
    }

    fn apply_message_defaults(&self, request: &mut messages::MessagesRequest) {
        request.fill_model(self.defaults.model.clone());
        request.fill_max_tokens(self.defaults.max_completion_tokens.unwrap_or_else(|| {
            ANTHROPIC_DEFAULT_MAX_TOKENS.min(self.messages_output_ceiling(request.model()))
        }));
        if !xai_grok_sampling_types::request_validation::thinking_active(request.thinking()) {
            request.fill_temperature(self.defaults.temperature);
            request.fill_top_p(self.defaults.top_p);
        }
    }

    fn project_messages(&self, request: &ConversationRequest) -> messages::MessagesRequest {
        let model = request.model.as_deref().unwrap_or(&self.defaults.model);
        let attempt = self.betas.snapshot(model, &self.wire.anthropic_betas);
        let mut sent = attempt.sent;
        if self.wire.tool_search != xai_grok_sampling_types::ToolSearchMode::Client
            || self.provider.auth_method == xai_grok_shell_base::provider::AuthMethod::Anonymous
        {
            sent.retain(|beta| *beta != xai_grok_sampling_types::AnthropicBeta::MidConversationToolChanges);
        }
        xai_grok_sampling_types::build_messages_request_for_route(
            request,
            &attempt.demoted,
            &sent,
            self.wire.context_management,
        )
    }

    fn validate_messages(
        &self,
        model: &str,
        streaming: bool,
        encoded: &EncodedMessagesRequest,
        candidate: Option<&EncodedMessagesRequest>,
    ) -> Result<crate::beta::BetaAttempt> {
        use xai_grok_sampling_types::request_validation::{
            MessagesWirePolicy, validate_wire_request,
        };

        let attempt = self.betas.snapshot(model, &self.wire.anthropic_betas);
        let policy = MessagesWirePolicy {
            model,
            max_output_tokens: self.messages_output_ceiling(model),
            streaming,
            demoted_betas: &attempt.demoted,
            context_management: attempt.sent
                .contains(&xai_grok_sampling_types::AnthropicBeta::ContextManagement)
                .then_some(self.wire.context_management),
        };
        validate_wire_request(encoded, policy)?;
        if let Some(candidate) = candidate {
            validate_wire_request(candidate, policy)?;
        }
        Ok(attempt)
    }

    /// REQVALID-1 47b (D-5): encode the conversation request for the
    /// messages wire ONCE, up front, exactly as the stream funnel would
    /// (conversation defaults → `build_messages_request` → the four
    /// message-default fills → `stream = Some(true)` → validate + caps
    /// encode). The retry loop (the encode owner across the attempt
    /// boundary, SP-2) caches the returned carrier on the shared request
    /// and reuses its exact bytes on backoff retries; any request
    /// mutation after encode invalidates the carrier.
    pub fn encode_conversation_messages(
        &self,
        request: &ConversationRequest,
    ) -> std::result::Result<EncodedMessagesRequest, SamplingError> {
        self.finalize_conversation_messages(request)
            .map(|(_, encoded)| encoded)
    }

    /// Finalize one already-bound request for checked native-plan construction.
    pub fn finalize_conversation_messages(
        &self,
        request: &ConversationRequest,
    ) -> Result<(ConversationRequest, EncodedMessagesRequest)> {
        let mut request = request.clone();
        self.apply_defaults_for(&mut request, &ApiBackend::Messages);
        let mut messages_request = self.project_messages(&request);
        self.apply_message_defaults(&mut messages_request);
        messages_request.set_stream(Some(true));
        let encoded =
            xai_grok_sampling_types::request_validation::validate_and_encode_messages_request(
                &messages_request,
            )
            .map_err(SamplingError::from)?;
        self.validate_messages(messages_request.model(), true, &encoded, None)?;
        Ok((request, encoded))
    }

    /// Create a message using the Anthropic Messages API (non-streaming).
    pub async fn create_message(
        &self,
        request: MessagesRequestWrapper,
    ) -> Result<messages::MessagesResponse> {
        self.create_message_with_history(request, self.inactive_native_history())
            .await
    }

    async fn create_message_with_history(
        &self,
        request: MessagesRequestWrapper,
        native: NativeHistoryRequest,
    ) -> Result<messages::MessagesResponse> {
        self.create_message_attempt(request, native, None).await
    }

    async fn create_message_attempt(
        &self,
        mut request: MessagesRequestWrapper,
        mut native: NativeHistoryRequest,
        source: Option<&ConversationRequest>,
    ) -> Result<messages::MessagesResponse> {
        self.apply_message_defaults(&mut request.inner);

        let x_grok_conv_id = request.x_grok_conv_id.as_deref().unwrap_or_default();
        let x_grok_req_id = request.x_grok_req_id.as_deref().unwrap_or_default();
        let model_id = request.inner.model().to_string();

        let request_region = crate::span_timing::Region::from_span(tracing::info_span!(
            "sampling.nonstream_request",
            model = %model_id,
            status_code = tracing::field::Empty,
            success = tracing::field::Empty,
        ));

        // Drop process-local trace data.
        request.trace.take();

        // REQVALID-1 47a: hard local caps (N1 count / N3 per-item / N2
        // two-pass body) after defaults and before body build — the encoded
        // carrier is the exact wire body, and an over-cap request never
        // reaches transport. Header parity note: `SamplingClient::new`
        // already puts Content-Type: application/json in the default
        // headers that `post()` applies, so no explicit header is added —
        // reqwest's `.json()` (contains_key guard, request.rs:452-455 of
        // 0.12.24) likewise skips inserting it here.
        let encoded =
            xai_grok_sampling_types::request_validation::validate_and_encode_messages_request(
                &request.inner,
            )
            .map_err(SamplingError::from)?;

        let attempt = self.validate_messages(&model_id, false, &encoded, None)?;
        tracing::debug!("create_message: {:?}", &request.inner);
        tracing::debug!("endpoint: {:?}", self.endpoint("messages"));

        let grok_headers = GrokRequestHeaders {
            conv_id: x_grok_conv_id,
            req_id: x_grok_req_id,
            model_id: &model_id,
            session_id: request.x_grok_session_id.as_deref().unwrap_or_default(),
            turn_idx: request.x_grok_turn_idx.as_deref(),
            transient_retry: request.x_grok_transient_retry.as_deref(),
            agent_id: request.x_grok_agent_id.as_deref().unwrap_or_default(),
            deployment_id: request.x_grok_deployment_id.as_deref(),
            user_id: request.x_grok_user_id.as_deref(),
        };
        self.prepare_bearer().await;
        let SentRequest {
            builder,
            sent_bearer,
        } = self.post(self.endpoint("messages"));
        let mut built_request = grok_headers.apply(self, builder).build().map_err(|e| {
            tracing::error!("Failed to build HTTP request: {}", e);
            SamplingError::Http(e)
        })?;
        if !built_request.headers().contains_key(CONTENT_TYPE) {
            built_request
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        self.check_input_bytes(encoded.len())?;
        let json = encoded.as_bytes().to_vec();
        // Native plans validate the final HTTP carrier byte-for-byte.
        let compression_allowed = native.context().requirement()
            == NativeHistoryRequirement::Inactive
            && native.plan().is_none();
        let body = if compression_allowed
            && should_compress(self.defaults.request_compression, json.len())
        {
            match compress_body(&json).await {
                Some(compressed) => {
                    built_request
                        .headers_mut()
                        .insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
                    compressed
                }
                None => json,
            }
        } else {
            json
        };
        *built_request.body_mut() = Some(reqwest::Body::from(body));
        self.finalize_messages_headers(&mut built_request, &attempt)?;
        self.validate_native_messages_http(&mut native, &built_request, &encoded)?;
        let response = self.send_finalized(built_request).await?;

        let status = response.status();
        request_region
            .span()
            .record("status_code", status.as_u16() as i64);
        request_region.span().record("success", status.is_success());
        let model_metadata = extract_model_metadata(response.headers());
        let retry_after_secs = extract_retry_after(response.headers());
        let should_retry = extract_should_retry(response.headers());
        let bytes = response.bytes().await?;
        if !status.is_success() {
            if let Some(error) = classify_rejection(ApiBackend::Messages, status, should_retry, &bytes) {
                return Err(crate::replay::with_messages_coordinate(error, encoded.as_bytes()));
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                self.record_401_attribution(
                    crate::attribution::SamplingConsumer::Messages,
                    sent_bearer.as_deref(),
                );
                let endpoint = self.endpoint("messages");
                let server_message = user_facing_api_error_message(status, bytes.as_ref());
                return Err(auth_rejected(
                    format!("Unauthorized (401) from {endpoint}: {server_message}"),
                    sent_bearer.as_deref(),
                ));
            }

            if self.betas.observe(&attempt, status, &bytes)
                == Some(xai_grok_sampling_types::AnthropicBeta::MidConversationToolChanges)
                && let Some(source) = source
                && source.tool_search == xai_grok_sampling_types::ToolSearchMode::Client
                && self.wire.tool_search == xai_grok_sampling_types::ToolSearchMode::Client
                && native.context().requirement() == NativeHistoryRequirement::Inactive
            {
                request.inner = self.project_messages(source);
                return Box::pin(self.create_message_attempt(request, native, None)).await;
            }
            let message = user_facing_api_error_message(status, bytes.as_ref());
            tracing::warn!(
                status = %status,
                error_message = %message,
                body_preview = %Self::body_preview(bytes.as_ref()),
                model_id = %model_id,
                "messages API error"
            );
            return Err(SamplingError::Api {
                status,
                message,
                model_metadata,
                retry_after_secs,
                should_retry,
                error_code: parse_error_code(bytes.as_ref()),
            });
        }

        let mut response_obj =
            serde_json::from_slice::<messages::MessagesResponse>(&bytes).map_err(|e| {
                if tracing::enabled!(tracing::Level::ERROR) {
                    let diagnostic = message_diagnostic(&bytes);
                    let error = diagnostic.error_view::<messages::MessagesResponse>(&e);
                    tracing::error!(
                        error = %error,
                        raw_body = %diagnostic,
                        stop_metadata_projection = diagnostic.unavailable_reason(),
                        "Failed to deserialize MessagesResponse"
                    );
                }
                SamplingError::Serialization(e)
            })?;
        match response_obj.stop_reason.as_ref() {
            Some(messages::StopReason::Refusal) => response_obj.content.clear(),
            None | Some(messages::StopReason::Unknown(_)) => {
                return Err(SamplingError::serialization_message("Missing or unknown Messages stop_reason"));
            }
            _ => {}
        }
        Ok(response_obj)
    }

    /// Create a streaming message using the Anthropic Messages API.
    /// REQVALID-1 47b (D-5, SP-2): the messages send site with the
    /// retry-loop carrier. `Some` reuses the exact encoded bytes (backoff
    /// retries never re-encode); `None` keeps the pre-HTTP validation call
    /// at the send site (T26).
    async fn create_message_stream_with_carrier(
        &self,
        request: MessagesRequestWrapper,
        carrier: Option<EncodedMessagesRequest>,
        dispatch: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        native: NativeHistoryRequest,
    ) -> Result<(
        BoxStream<'static, Result<crate::messages_continuation::MessagesStreamFrame>>,
        Option<ResponseModelMetadata>,
    )> {
        self.create_message_stream_attempt(request, carrier, dispatch, native, None).await
    }

    async fn create_message_stream_attempt(
        &self,
        request: MessagesRequestWrapper,
        carrier: Option<EncodedMessagesRequest>,
        dispatch: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        native: NativeHistoryRequest,
        source: Option<&ConversationRequest>,
    ) -> Result<(
        BoxStream<'static, Result<crate::messages_continuation::MessagesStreamFrame>>,
        Option<ResponseModelMetadata>,
    )> {
        let region = crate::span_timing::stream_span!(
            "http.create_message_stream",
            endpoint = %self.endpoint("messages"),
            model_id = request.inner.model(),
        );
        // merge: origin/main parents the messages stream span on request.traceparent
        self.adopt_traceparent(region.span(), request.traceparent.as_deref());
        if region.span().is_disabled() {
            self.create_message_stream_inner(request, carrier, dispatch, native, region, source)
                .await
        } else {
            let span = region.span().clone();
            self.create_message_stream_inner(request, carrier, dispatch, native, region, source)
                .instrument(span)
                .await
        }
    }

    pub async fn create_message_stream(
        &self,
        request: MessagesRequestWrapper,
    ) -> Result<(
        BoxStream<'static, Result<messages::MessageStreamEvent>>,
        Option<ResponseModelMetadata>,
    )> {
        let (frames, metadata) = self
            .create_message_stream_with_carrier(request, None, None, self.inactive_native_history())
            .await?;
        Ok((
            frames.map(|result| result.map(|frame| frame.event)).boxed(),
            metadata,
        ))
    }

    async fn create_message_stream_inner(
        &self,
        mut request: MessagesRequestWrapper,
        carrier: Option<EncodedMessagesRequest>,
        dispatch: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        mut native: NativeHistoryRequest,
        region: crate::span_timing::Region,
        source: Option<&ConversationRequest>,
    ) -> Result<(
        BoxStream<'static, Result<crate::messages_continuation::MessagesStreamFrame>>,
        Option<ResponseModelMetadata>,
    )> {
        let mut span_timing = StreamSpanTiming::start(region);

        // Drop process-local trace data.
        request.trace.take();

        // REQVALID-1 47b (D-5, SP-2): the retry loop is the encode owner
        // across the attempt boundary — a cached carrier reuses its exact
        // bytes (NIT-2). Without one, the send site keeps the pre-HTTP
        // validation call (T26): hard local caps (N1 count / N3 per-item /
        // N2 two-pass body) after defaults and before body build — the
        // encoded carrier is the exact wire body, and an over-cap request
        // never reaches transport. Header parity note: `SamplingClient::new`
        // already puts Content-Type: application/json in the default
        // headers that `post()` applies, so no explicit header is added —
        // reqwest's `.json()` (contains_key guard, request.rs:452-455 of
        // 0.12.24) likewise skips inserting it here.
        let banked = carrier.is_some();
        let encoded = match carrier {
            Some(carrier) => carrier,
            None => {
                self.apply_message_defaults(&mut request.inner);
                request.inner.set_stream(Some(true));
                xai_grok_sampling_types::request_validation::validate_and_encode_messages_request(
                    &request.inner,
                )
                .map_err(SamplingError::from)?
            }
        };
        let candidate =
            if banked && native.context().requirement() == NativeHistoryRequirement::Selected {
                self.apply_message_defaults(&mut request.inner);
                request.inner.set_stream(Some(true));
                Some(
                xai_grok_sampling_types::request_validation::validate_and_encode_messages_request(
                    &request.inner,
                )
                .map_err(SamplingError::from)?,
            )
            } else {
                None
            };
        let attempt =
            self.validate_messages(request.inner.model(), true, &encoded, candidate.as_ref())?;
        let expected = candidate.as_ref().unwrap_or(&encoded);

        let x_grok_conv_id = request.x_grok_conv_id.as_deref().unwrap_or_default();
        let x_grok_req_id = request.x_grok_req_id.as_deref().unwrap_or_default();
        let model_id = request.inner.model().to_string();

        tracing::debug!(
            base_url = %self.base_url,
            model_id = model_id.as_str(),
            "Sending Messages API stream request"
        );

        let grok_headers = GrokRequestHeaders {
            conv_id: x_grok_conv_id,
            req_id: x_grok_req_id,
            model_id: &model_id,
            session_id: request.x_grok_session_id.as_deref().unwrap_or_default(),
            turn_idx: request.x_grok_turn_idx.as_deref(),
            transient_retry: request.x_grok_transient_retry.as_deref(),
            agent_id: request.x_grok_agent_id.as_deref().unwrap_or_default(),
            deployment_id: request.x_grok_deployment_id.as_deref(),
            user_id: request.x_grok_user_id.as_deref(),
        };
        self.prepare_bearer().await;
        let SentRequest {
            builder,
            sent_bearer,
        } = self.post(self.endpoint("messages"));
        let http_request = grok_headers
            .apply(self, builder)
            .header(ACCEPT, HeaderValue::from_static("text/event-stream"));
        // merge: validated encoded bytes stay the wire JSON; zstd matches build_json_request
        let mut built_request = http_request.build().map_err(|e| {
            tracing::error!("Failed to build HTTP request: {}", e);
            SamplingError::Http(e)
        })?;
        if !built_request.headers().contains_key(CONTENT_TYPE) {
            built_request
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        self.check_input_bytes(encoded.len())?;
        let json = encoded.as_bytes().to_vec();
        // Native plans validate the final HTTP carrier byte-for-byte.
        let compression_allowed = native.context().requirement()
            == NativeHistoryRequirement::Inactive
            && native.plan().is_none();
        let body = if compression_allowed
            && should_compress(self.defaults.request_compression, json.len())
        {
            match compress_body(&json).await {
                Some(compressed) => {
                    built_request
                        .headers_mut()
                        .insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
                    compressed
                }
                None => json,
            }
        } else {
            json
        };
        *built_request.body_mut() = Some(reqwest::Body::from(body));

        tracing::debug!(
            url = %built_request.url(),
            method = %built_request.method(),
            "Sending messages API stream request"
        );
        self.finalize_messages_headers(&mut built_request, &attempt)?;
        Self::log_request_headers(&built_request, "messages");
        self.validate_native_messages_http(&mut native, &built_request, expected)?;
        if let Some(dispatch) = dispatch {
            dispatch.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let response = self
            .execute_finalized_stream(built_request, &mut span_timing)
            .await?;

        let status = response.status();
        if let Some(received) = &self.attempt_status {
            received.store(status.as_u16(), std::sync::atomic::Ordering::Relaxed);
        }
        span_timing
            .span()
            .record(STATUS_CODE, status.as_u16() as i64);
        span_timing.span().record(SUCCESS, status.is_success());
        if !status.is_success() {
            let model_metadata = extract_model_metadata(response.headers());
            let retry_after_secs = extract_retry_after(response.headers());
            let should_retry = extract_should_retry(response.headers());
            let bytes = response.bytes().await?;
            if let Some(error) = classify_rejection(ApiBackend::Messages, status, should_retry, &bytes) {
                return Err(crate::replay::with_messages_coordinate(error, encoded.as_bytes()));
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                span_timing.span().record(ERROR, "unauthorized (401)");
                self.record_401_attribution(
                    crate::attribution::SamplingConsumer::MessagesStream,
                    sent_bearer.as_deref(),
                );
                let endpoint = self.endpoint("messages");
                let server_message = user_facing_api_error_message(status, bytes.as_ref());
                return Err(auth_rejected(
                    format!("Unauthorized (401) from {endpoint}: {server_message}"),
                    sent_bearer.as_deref(),
                ));
            }
            if self.betas.observe(&attempt, status, &bytes)
                == Some(xai_grok_sampling_types::AnthropicBeta::MidConversationToolChanges)
                && let Some(source) = source
                && source.tool_search == xai_grok_sampling_types::ToolSearchMode::Client
                && self.wire.tool_search == xai_grok_sampling_types::ToolSearchMode::Client
                && native.context().requirement() == NativeHistoryRequirement::Inactive
            {
                // Only a pre-output, explicitly named beta rejection can rebuild.
                // The second request has no source and cannot retry again.
                request.inner = self.project_messages(source);
                return Box::pin(self.create_message_stream_attempt(request, None, None, native, None)).await;
            }
            let message = user_facing_api_error_message(status, bytes.as_ref());
            span_timing.span().record(ERROR, message.as_str());
            tracing::error!(
                status = %status,
                error_message = %message,
                body_preview = %Self::body_preview(bytes.as_ref()),
                model_id = %model_id,
                "messages API error"
            );
            return Err(SamplingError::Api {
                status,
                message,
                model_metadata,
                retry_after_secs,
                should_retry,
                error_code: parse_error_code(bytes.as_ref()),
            });
        }

        let model_metadata = extract_model_metadata(response.headers());

        // Strip UTF-8 BOM if present
        const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
        let mut is_first = true;
        let byte_stream = response.bytes_stream().map(move |result| {
            result.map(|bytes| {
                if is_first {
                    is_first = false;
                    if bytes.starts_with(UTF8_BOM) {
                        return bytes.slice(UTF8_BOM.len()..);
                    }
                }
                bytes
            })
        });

        let event_stream = byte_stream.eventsource();
        let message_event_class = |frame: &crate::messages_continuation::MessagesStreamFrame| {
            message_event_class(&frame.event)
        };

        // Map SSE events into MessageStreamEvent.
        // Uses `scan` so transport errors terminate the stream after the first error (same pattern as `chat_completion_stream`)
        let events = event_stream
            .scan(false, |had_transport_error, event_res| {
                if *had_transport_error {
                    return std::future::ready(None);
                }
                let item = match event_res {
                    Ok(event) => {
                        let data = &event.data;
                        if data == "[DONE]" {
                            return std::future::ready(None);
                        }

                        if tracing::enabled!(
                            target: crate::sampling_log::TARGET,
                            tracing::Level::INFO
                        ) {
                            let diagnostic = message_diagnostic(data.as_bytes());
                            tracing::info!(
                                target: crate::sampling_log::TARGET,
                                event = "sse_chunk",
                                backend = "messages",
                                data = %diagnostic,
                                stop_metadata_projection = diagnostic.unavailable_reason(),
                            );
                        }

                        Some(parse_messages_stream_event(data))
                    }
                    Err(e) => {
                        *had_transport_error = true;
                        Some(Err(sse_error(e)))
                    }
                };
                std::future::ready(item)
            })
            .boxed();

        Ok((
            span_timing.hold_until_first_content(events, message_event_class),
            model_metadata,
        ))
    }

    // =========================================================================
    // Unified Conversation API
    // =========================================================================

    pub(crate) fn track_attempt_status(&mut self) -> Arc<std::sync::atomic::AtomicU16> {
        let status = Arc::new(std::sync::atomic::AtomicU16::new(0));
        self.attempt_status = Some(status.clone());
        status
    }

    pub fn replay_affinity(&self, request: &ConversationRequest) -> xai_grok_sampling_types::ReplayAffinity {
        crate::replay::affinity(
            &self.betas,
            &self.provider,
            &self.wire,
            &self.defaults.api_backend,
            request.model.as_deref().filter(|s| !s.is_empty()).unwrap_or(&self.defaults.model),
            self.defaults.enc_affinity_pin.as_deref(),
            request.reasoning_effort.or(self.defaults.reasoning_effort),
        )
    }

    pub fn retry_replay(&self, request: &mut ConversationRequest, error: &SamplingError) -> bool {
        let binding = self.replay_affinity(request);
        let head = request.items.len() as u64;
        crate::replay::begin(request, error, &binding, 1, head).is_some()
    }

    fn apply_conversation_defaults(&self, request: &mut ConversationRequest) -> Result<()> {
        self.apply_defaults_for(request, &self.defaults.api_backend);
        Ok(())
    }

    fn apply_defaults_for(&self, request: &mut ConversationRequest, backend: &ApiBackend) {
        let mut target = self.replay_affinity(request);
        target.wire = backend.into();
        request.developer_reminders = *backend == ApiBackend::Responses && self.openai_responses();
        // Messages projects a fresh copy with the exact beta snapshot at encode.
        // Keep the source intact for one rejected-beta rebuild.
        if *backend != ApiBackend::Messages {
            let tier1 = *backend == ApiBackend::Responses
                && self.openai_responses()
                && self.wire.tool_search == xai_grok_sampling_types::ToolSearchMode::Client
                && xai_grok_sampling_types::gpt_at_least(&target.wire_model_id, 5, 4);
            request.project_deferred_tools(backend, tier1, false, tier1 && self.responses_lite());
        }
        xai_grok_sampling_types::HistoryProjector::project(request, &target, &self.wire);
        if request.model.is_none() {
            request.model = Some(self.defaults.model.clone());
        }

        let model = request.model.as_deref().unwrap_or_default();
        let messages = *backend == ApiBackend::Messages;
        let thinking = messages
            && xai_grok_sampling_types::request_validation::thinking_active(
                xai_grok_sampling_types::messages_thinking_config(model, request.reasoning_effort)
                    .as_ref(),
            );
        if !thinking {
            request.temperature = request.temperature.or(self.defaults.temperature);
            request.top_p = request.top_p.or(self.defaults.top_p);
        }

        if request.max_output_tokens.is_none() {
            request.max_output_tokens = self.defaults.max_completion_tokens;
        }

        // ANTHROPIC-WIRE-1 (cut 1, probe A/B2 2026-09-15): the Responses wire
        // must never serialize an omitted max_output_tokens — an omitted
        // field takes the per-model upstream (proxy/LiteLLM) default, which
        // for claude-opus-5 is exactly 4,096 and is consumed 100% by
        // default-on reasoning (text_tokens 0). No budget after the model
        // default: the alias-aware R5 table row, else the 64K floor.
        //
        // Gemini is exempt: an omitted `maxOutputTokens` means the model's
        // own ceiling, and the service rejects a value above it, so the
        // Responses-shaped floor would turn into a 400 on smaller models.
        if request.max_output_tokens.is_none() && !backend.is_gemini_native() {
            let fallback = xai_grok_sampling_types::responses_budget_fallback(model);
            request.max_output_tokens = Some(if messages {
                fallback.min(self.messages_output_ceiling(model))
            } else {
                fallback.min(self.output_ceiling())
            });
        }
    }

    /// Send a conversation request using the Chat Completions API (streaming).
    pub async fn conversation_stream(
        &self,
        mut request: ConversationRequest,
    ) -> Result<(
        BoxStream<'static, Result<ChatCompletionChunk>>,
        Option<ResponseModelMetadata>,
    )> {
        self.apply_conversation_defaults(&mut request)?;

        let trace = request.trace.take();
        let mut chat_request: ChatCompletionRequest = request.into();
        if let Some(trace) = trace {
            chat_request.trace = Some(trace);
        }

        self.chat_completion_stream(chat_request).await
    }

    /// Send a conversation request using the Chat Completions API (non-streaming).
    pub async fn conversation(
        &self,
        mut request: ConversationRequest,
    ) -> Result<ChatCompletionResponse> {
        self.apply_conversation_defaults(&mut request)?;

        let trace = request.trace.take();
        let mut chat_request: ChatCompletionRequest = request.into();
        if let Some(trace) = trace {
            chat_request.trace = Some(trace);
        }

        self.chat_completion(chat_request).await
    }

    /// Send a conversation request using the Responses API (streaming).
    /// The third tuple element is the per-request doom-loop signal collector (see [`Self::create_response_stream`]).
    /// Callers that don't consume the signals can ignore it.
    #[allow(clippy::type_complexity)]
    pub async fn conversation_stream_responses(
        &self,
        mut request: ConversationRequest,
        d_anchor: &mut Option<MultiAgentModeAnchor>,
    ) -> Result<(
        BoxStream<'static, Result<ResponsesStreamItem>>,
        Option<ResponseModelMetadata>,
        Option<crate::doom_loop::DoomLoopSignalCollector>,
    )> {
        self.apply_conversation_defaults(&mut request)?;

        let trace = request.trace.take();
        let x_grok_conv_id = request.x_grok_conv_id.clone();
        let x_grok_req_id = request.x_grok_req_id.clone();
        let x_grok_session_id = request.x_grok_session_id.clone();
        let x_grok_turn_idx = request.x_grok_turn_idx.clone();
        let x_grok_transient_retry = request.x_grok_transient_retry.clone();
        let x_grok_agent_id = request.x_grok_agent_id.clone();

        // XW-ORPHAN-1 (apex-ayl.74): send-boundary orphan cleanup — drop
        // dangling `ToolResult`s before the splice-index computation below
        // (carrier splice indexes derive from the typed item positions).
        request.drop_orphaned_tool_results();
        // XW-ENC-AFFINITY-1 (apex-mf6): the typed send-boundary
        // deployment-affinity gate (D-ENC retired — this is the only
        // pre-serialization strip authority): per reasoning item, keep the
        // ciphertext on the gate's retain arms (mint tag == row pin, or
        // both untagged), strip on a known mismatch; carriers retain-only.
        let (gate_stripped, gate_retained, gate_carriers) =
            xai_grok_sampling_types::apply_enc_affinity_gate(
                &mut request.items,
                self.defaults.enc_affinity_pin.as_deref(),
            );
        if gate_stripped > 0 {
            tracing::debug!(
                stripped = gate_stripped,
                retained = gate_retained,
                carriers = gate_carriers,
                "affinity gate: stripped mismatched reasoning ciphertext at the send seam"
            );
        }

        // The hosted tools travel as raw JSON, spliced in after serialization by `splice_extra_tool_entries`, whose doc explains why each one does
        xai_grok_sampling_types::debug_assert_namespaced_tools_are_codex(&request);
        let extra_tools = request.responses_tool_entries();

        // Codex compaction carriers splice their opaque provider items back in
        // back in per wire dialect (apex-ayl.76): Codex restores the opaque
        // compaction items, xAI restores the native `x_search_call`, every
        // other route keeps the typed placeholder (fail-closed
        // cross-provider behavior).
        let raw_input_replacements = request.raw_responses_input_replacements(replay_dialect_for(
            responses_wire_dialect_for_model_family(self.defaults.model_family),
            self.provider.quirks.rejects_x_search_custom_call,
        ));

        let responses_request: rs::CreateResponse = (&request).into();

        // STABLE-REMINDER-1 (apex-ayl.110): the conv-id gate decision is
        // computed before the wrapper below takes ownership of
        // `x_grok_conv_id` (Anchor for non-empty conv-id — including
        // conv-id-carrying side calls; Legacy only for empty conv-id).
        let anchor_binding = x_grok_conv_id.as_ref().filter(|id| !id.is_empty())
            .map(|id| (id.clone(), self.replay_affinity(&request)));

        let mut wrapper = CreateResponseWrapper::new(responses_request);
        wrapper.x_grok_conv_id = x_grok_conv_id;
        wrapper.x_grok_req_id = x_grok_req_id;
        wrapper.x_grok_session_id = x_grok_session_id;
        wrapper.x_grok_turn_idx = x_grok_turn_idx;
        wrapper.x_grok_transient_retry = x_grok_transient_retry;
        wrapper.x_grok_agent_id = x_grok_agent_id;
        wrapper.extra_tool_entries = extra_tools;
        wrapper.deferred_seeds = request.deferred_seed_entries();
        wrapper.raw_input_replacements = raw_input_replacements;
        wrapper.traceparent = request.traceparent.take();
        wrapper.native_history = request.native_history.clone();

        if let Some(trace) = trace {
            wrapper.trace = Some(trace);
        }

        // STABLE-REMINDER-1 (apex-ayl.110): conv-id keyed gating —
        // non-empty `x_grok_conv_id` takes the M-append Anchor path
        // (main-loop requests hold the per-session anchor; conv-id-
        // carrying side calls pass a discarded per-call anchor, so their
        // D lands at TAIL and nothing is written back); EMPTY conv-id
        // keeps the pre-cut Legacy placement byte-identical (SDD §4(a)
        // acceptance subset). The post-egress anchor is written back only
        // into the caller's own slot (gate2-110-qwen-r2 M1).
        let mut d_anchor_state = if anchor_binding.is_some() {
            DAnchorState::Anchor(d_anchor.take().filter(|a| a.binding == anchor_binding))
        } else {
            DAnchorState::Legacy
        };
        let result = self
            .create_response_stream(wrapper, &mut d_anchor_state)
            .await;
        if let DAnchorState::Anchor(mut anchor) = d_anchor_state {
            if let Some(a) = &mut anchor {
                a.binding = anchor_binding;
            }
            *d_anchor = anchor;
        }
        result
    }

    /// Send a conversation request using the Responses API (non-streaming).
    pub async fn conversation_responses(
        &self,
        mut request: ConversationRequest,
        d_anchor: &mut Option<MultiAgentModeAnchor>,
    ) -> Result<rs::Response> {
        self.apply_conversation_defaults(&mut request)?;

        let trace = request.trace.take();
        let x_grok_conv_id = request.x_grok_conv_id.clone();
        let x_grok_req_id = request.x_grok_req_id.clone();
        let x_grok_session_id = request.x_grok_session_id.clone();
        let x_grok_turn_idx = request.x_grok_turn_idx.clone();
        let x_grok_transient_retry = request.x_grok_transient_retry.clone();
        let x_grok_agent_id = request.x_grok_agent_id.clone();

        // XW-ORPHAN-1 (apex-ayl.74): send-boundary orphan cleanup — drop
        // dangling `ToolResult`s before the splice-index computation below
        // (carrier splice indexes derive from the typed item positions).
        request.drop_orphaned_tool_results();
        // XW-ENC-AFFINITY-1 (apex-mf6): the typed send-boundary
        // deployment-affinity gate (D-ENC retired — this is the only
        // pre-serialization strip authority): per reasoning item, keep the
        // ciphertext on the gate's retain arms (mint tag == row pin, or
        // both untagged), strip on a known mismatch; carriers retain-only.
        let (gate_stripped, gate_retained, gate_carriers) =
            xai_grok_sampling_types::apply_enc_affinity_gate(
                &mut request.items,
                self.defaults.enc_affinity_pin.as_deref(),
            );
        if gate_stripped > 0 {
            tracing::debug!(
                stripped = gate_stripped,
                retained = gate_retained,
                carriers = gate_carriers,
                "affinity gate: stripped mismatched reasoning ciphertext at the send seam"
            );
        }

        // The hosted tools travel as raw JSON, spliced in by `create_response` via `splice_extra_tool_entries`, whose doc explains why
        xai_grok_sampling_types::debug_assert_namespaced_tools_are_codex(&request);
        let extra_tools = request.responses_tool_entries();

        // Codex compaction carriers splice their opaque provider items back in
        // back in per wire dialect (apex-ayl.76): Codex restores the opaque
        // compaction items, xAI restores the native `x_search_call`, every
        // other route keeps the typed placeholder (fail-closed
        // cross-provider behavior).
        let raw_input_replacements = request.raw_responses_input_replacements(replay_dialect_for(
            responses_wire_dialect_for_model_family(self.defaults.model_family),
            self.provider.quirks.rejects_x_search_custom_call,
        ));

        let responses_request: rs::CreateResponse = (&request).into();

        // STABLE-REMINDER-1 (apex-ayl.110): conv-id gate decision (see
        // `conversation_stream_responses` above) — computed before the
        // wrapper takes ownership of `x_grok_conv_id`.
        let anchor_binding = x_grok_conv_id.as_ref().filter(|id| !id.is_empty())
            .map(|id| (id.clone(), self.replay_affinity(&request)));

        let mut wrapper = CreateResponseWrapper::new(responses_request);
        wrapper.x_grok_conv_id = x_grok_conv_id;
        wrapper.x_grok_req_id = x_grok_req_id;
        wrapper.x_grok_session_id = x_grok_session_id;
        wrapper.x_grok_turn_idx = x_grok_turn_idx;
        wrapper.x_grok_transient_retry = x_grok_transient_retry;
        wrapper.x_grok_agent_id = x_grok_agent_id;
        wrapper.extra_tool_entries = extra_tools;
        wrapper.deferred_seeds = request.deferred_seed_entries();
        wrapper.raw_input_replacements = raw_input_replacements;
        wrapper.native_history = request.native_history.clone();

        if let Some(trace) = trace {
            wrapper.trace = Some(trace);
        }

        // STABLE-REMINDER-1 (apex-ayl.110): conv-id gating — see
        // `conversation_stream_responses` above (Anchor for non-empty
        // conv-id, incl. conv-id-carrying side calls; Legacy for empty).
        let mut d_anchor_state = if anchor_binding.is_some() {
            DAnchorState::Anchor(d_anchor.take().filter(|a| a.binding == anchor_binding))
        } else {
            DAnchorState::Legacy
        };
        let result = self.create_response(wrapper, &mut d_anchor_state).await;
        if let DAnchorState::Anchor(mut anchor) = d_anchor_state {
            if let Some(a) = &mut anchor {
                a.binding = anchor_binding;
            }
            *d_anchor = anchor;
        }
        result
    }

    /// Send a conversation request using the Anthropic Messages API (streaming).
    pub async fn conversation_stream_messages(
        &self,
        request: ConversationRequest,
    ) -> Result<(
        BoxStream<'static, Result<messages::MessageStreamEvent>>,
        Option<ResponseModelMetadata>,
    )> {
        let (frames, metadata) = self
            .conversation_stream_messages_frames(request, None)
            .await?;
        Ok((
            frames.map(|result| result.map(|frame| frame.event)).boxed(),
            metadata,
        ))
    }

    pub(crate) async fn conversation_stream_messages_frames(
        &self,
        request: ConversationRequest,
        dispatch: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<(
        BoxStream<'static, Result<crate::messages_continuation::MessagesStreamFrame>>,
        Option<ResponseModelMetadata>,
    )> {
        let native = self.native_history_for_conversation(&request);
        self.conversation_stream_messages_frames_with_history(request, dispatch, native)
            .await
    }

    async fn conversation_stream_messages_frames_with_history(
        &self,
        mut request: ConversationRequest,
        dispatch: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        mut native: NativeHistoryRequest,
    ) -> Result<(
        BoxStream<'static, Result<crate::messages_continuation::MessagesStreamFrame>>,
        Option<ResponseModelMetadata>,
    )> {
        self.apply_defaults_for(&mut request, &ApiBackend::Messages);
        self.check_native_conversation(&mut request, &mut native)?;

        // A cached inactive body already carries its wire facts. Selected
        // history still requires a fresh candidate for the byte comparison.
        let model = request.model.as_deref().unwrap_or(&self.defaults.model);
        let demoted = self.betas.snapshot(model, &self.wire.anthropic_betas).demoted;
        if request.tool_search == xai_grok_sampling_types::ToolSearchMode::Client
            && demoted.contains(&xai_grok_sampling_types::AnthropicBeta::MidConversationToolChanges)
        {
            request.invalidate_encoded();
        }
        let carrier = request.encoded.take();

        let trace = request.trace.take();
        let x_grok_conv_id = request.x_grok_conv_id.clone();
        let x_grok_req_id = request.x_grok_req_id.clone();
        let x_grok_session_id = request.x_grok_session_id.clone();
        let x_grok_turn_idx = request.x_grok_turn_idx.clone();
        let x_grok_transient_retry = request.x_grok_transient_retry.clone();
        let x_grok_agent_id = request.x_grok_agent_id.clone();

        let messages_request = if carrier.is_some()
            && native.context().requirement() == NativeHistoryRequirement::Inactive
        {
            let mut headers = messages::MessagesRequest::default();
            headers.fill_model(request.model.clone().unwrap_or_else(|| self.defaults.model.clone()));
            headers
        } else {
            self.project_messages(&request)
        };

        let mut wrapper = MessagesRequestWrapper::new(messages_request);
        wrapper.x_grok_conv_id = x_grok_conv_id;
        wrapper.x_grok_req_id = x_grok_req_id;
        wrapper.x_grok_session_id = x_grok_session_id;
        wrapper.x_grok_turn_idx = x_grok_turn_idx;
        wrapper.x_grok_transient_retry = x_grok_transient_retry;
        wrapper.x_grok_agent_id = x_grok_agent_id;
        wrapper.traceparent = request.traceparent.take();

        if let Some(trace) = trace {
            wrapper.trace = Some(trace);
        }

        let result = self
            .create_message_stream_attempt(wrapper, carrier, dispatch, native, Some(&request))
            .await;
        if result.is_err() {
            request.invalidate_encoded();
        }
        result
    }

    /// Send a conversation request using the Anthropic Messages API (non-streaming).
    pub async fn conversation_messages(
        &self,
        mut request: ConversationRequest,
    ) -> Result<messages::MessagesResponse> {
        let mut native = self.native_history_for_conversation(&request);
        self.apply_defaults_for(&mut request, &ApiBackend::Messages);
        self.check_native_conversation(&mut request, &mut native)?;

        let trace = request.trace.take();
        let x_grok_conv_id = request.x_grok_conv_id.clone();
        let x_grok_req_id = request.x_grok_req_id.clone();
        let x_grok_session_id = request.x_grok_session_id.clone();
        let x_grok_turn_idx = request.x_grok_turn_idx.clone();
        let x_grok_transient_retry = request.x_grok_transient_retry.clone();
        let x_grok_agent_id = request.x_grok_agent_id.clone();

        let messages_request = self.project_messages(&request);

        let mut wrapper = MessagesRequestWrapper::new(messages_request);
        wrapper.x_grok_conv_id = x_grok_conv_id;
        wrapper.x_grok_req_id = x_grok_req_id;
        wrapper.x_grok_session_id = x_grok_session_id;
        wrapper.x_grok_turn_idx = x_grok_turn_idx;
        wrapper.x_grok_transient_retry = x_grok_transient_retry;
        wrapper.x_grok_agent_id = x_grok_agent_id;

        if let Some(trace) = trace {
            wrapper.trace = Some(trace);
        }

        let result = self.create_message_attempt(wrapper, native, Some(&request)).await;
        if result.is_err() {
            request.invalidate_encoded();
        }
        result
    }

    // =========================================================================
    // Google Gemini generateContent API
    // =========================================================================

    pub(crate) fn generate_content_model(&self, model: Option<&str>) -> String {
        model
            .filter(|model| !model.is_empty())
            .unwrap_or(&self.defaults.model)
            .to_owned()
    }

    /// `{base}/models/{model}:streamGenerateContent?alt=sse` — the Gemini API
    /// shape when `base_url` ends at the API version (e.g.
    /// `https://generativelanguage.googleapis.com/v1beta`), and the Vertex AI
    /// shape when it ends at `.../publishers/google`. A model containing `/`
    /// is already a resource path (`projects/P/locations/L/publishers/google/
    /// models/M`, `publishers/google/models/M`, `endpoints/E`, …) and is
    /// appended verbatim. `alt=sse` selects the SSE framing; without it the
    /// service streams a JSON array.
    fn generate_content_stream_url(&self, model: &str) -> String {
        let model = model.trim_matches('/');
        let resource = if model.contains('/') {
            model.to_owned()
        } else {
            format!("models/{model}")
        };
        with_alt_sse(self.endpoint(&format!("{resource}:streamGenerateContent")))
    }

    /// Send a conversation request using the Google Gemini `streamGenerateContent` API.
    pub async fn conversation_stream_generate_content(
        &self,
        mut request: ConversationRequest,
    ) -> Result<(
        BoxStream<'static, Result<GenerateContentResponse>>,
        Option<ResponseModelMetadata>,
    )> {
        self.apply_conversation_defaults(&mut request)?;

        let trace = request.trace.take();
        let mut wrapper =
            GenerateContentRequestWrapper::new(build_generate_content_request(&request));
        wrapper.x_grok_conv_id = request.x_grok_conv_id.clone();
        wrapper.x_grok_req_id = request.x_grok_req_id.clone();
        wrapper.x_grok_session_id = request.x_grok_session_id.clone();
        wrapper.x_grok_turn_idx = request.x_grok_turn_idx.clone();
        wrapper.x_grok_transient_retry = request.x_grok_transient_retry.clone();
        wrapper.x_grok_agent_id = request.x_grok_agent_id.clone();
        wrapper.x_grok_deployment_id = request.x_grok_deployment_id.clone();
        wrapper.x_grok_user_id = request.x_grok_user_id.clone();
        wrapper.trace = trace;

        self.create_generate_content_stream(wrapper).await
    }

    /// Create a complete logical generation, following native `CONTINUATION`
    /// tokens. Validate the terminal here, including for raw-stream consumers
    /// such as compaction that do not use the Layer-2 decoder.
    pub async fn create_generate_content_stream(
        &self,
        mut request: GenerateContentRequestWrapper,
    ) -> Result<(
        BoxStream<'static, Result<GenerateContentResponse>>,
        Option<ResponseModelMetadata>,
    )> {
        request.trace.take();
        if let Some(limit) = self.defaults.max_completion_tokens
            .or_else(|| self.wire.max_output_tokens.map(std::num::NonZeroU32::get))
        {
            request.inner.generation_config.get_or_insert_with(Default::default)
                .max_output_tokens.get_or_insert(limit);
        }
        let (first_stream, metadata) = self.create_generate_content_stream_hop(&request).await?;
        let client = self.clone();
        let events = async_stream::try_stream! {
            let mut stream = first_stream;
            let mut completed_usage = UsageMetadata::default();
            let mut seen_tokens = std::collections::HashSet::new();
            if let Some(token) = request.inner.continuation_token.as_ref() {
                seen_tokens.insert(token.clone());
            }
            loop {
                let mut finish = None;
                let mut finish_message = None;
                let mut terminal_token = None;
                let mut blocked = false;
                let mut hop_usage = UsageMetadata::default();
                while let Some(chunk) = stream.next().await {
                    let mut chunk = chunk?;
                    blocked |= chunk.prompt_feedback.as_ref().is_some_and(|feedback| {
                        feedback.block_reason.as_ref().is_some_and(|reason| !reason.is_empty())
                    });
                    blocked |= chunk.candidates.iter().any(|candidate| {
                        candidate.finish_reason.as_ref().is_some_and(FinishReason::is_content_filter)
                    });
                    if let Some(candidate) = chunk.candidates.first_mut() {
                        match candidate.finish_reason.as_ref() {
                            Some(FinishReason::FinishReasonUnspecified) => {
                                candidate.finish_reason = None;
                                candidate.finish_message = None;
                            }
                            Some(FinishReason::Continuation) => {
                                finish = Some(FinishReason::Continuation);
                                terminal_token = candidate.continuation_token.clone()
                                    .filter(|token| !token.is_empty());
                                candidate.finish_reason = None;
                                candidate.finish_message = None;
                            }
                            Some(reason) => {
                                finish = Some(reason.clone());
                                finish_message = candidate.finish_message.clone();
                            }
                            None => {}
                        }
                    }
                    if let Some(usage) = chunk.usage_metadata.as_mut() {
                        // Within a hop usage is cumulative, not a per-chunk delta.
                        hop_usage = usage.clone();
                        *usage = accumulate_generate_content_usage(&completed_usage, usage);
                    }
                    yield chunk;
                }
                if blocked {
                    break;
                }
                let finish = finish.ok_or_else(|| SamplingError::StreamError {
                    error_type: "stream_truncated".into(),
                    message: "generateContent stream ended without a finishReason".into(),
                    code: None,
                })?;
                if finish.is_malformed_output() {
                    let reason = finish.wire_str();
                    Err::<(), _>(SamplingError::StreamError {
                        error_type: "malformed_model_output".into(),
                        message: finish_message
                            .map(|message| format!("{reason}: {message}"))
                            .unwrap_or_else(|| format!("model output was rejected by the service ({reason})")),
                        code: None,
                    })?;
                }
                if finish != FinishReason::Continuation {
                    break;
                }
                let token = terminal_token.ok_or_else(|| SamplingError::StreamError {
                    error_type: "stream_truncated".into(),
                    message: "generateContent CONTINUATION did not include a continuationToken".into(),
                    code: None,
                })?;
                if !seen_tokens.insert(token.clone()) {
                    Err::<(), _>(SamplingError::StreamError {
                        error_type: "stream_truncated".into(),
                        message: "generateContent repeated a continuationToken without advancing".into(),
                        code: None,
                    })?;
                }
                completed_usage = accumulate_generate_content_usage(&completed_usage, &hop_usage);
                request.inner.continuation_token = Some(token);
                // Resume only from a terminal checkpoint. Reconnecting to an
                // earlier mid-stream checkpoint could duplicate visible output.
                stream = client.create_generate_content_stream_hop(&request).await?.0;
            }
        }.boxed();
        Ok((events, metadata))
    }

    async fn create_generate_content_stream_hop(
        &self,
        request: &GenerateContentRequestWrapper,
    ) -> Result<(
        BoxStream<'static, Result<GenerateContentResponse>>,
        Option<ResponseModelMetadata>,
    )> {
        let model = self.generate_content_model(Some(&request.inner.model));
        let url = self.generate_content_stream_url(&model);
        let region = crate::span_timing::stream_span!(
            "http.create_generate_content_stream",
            endpoint = %url,
            model_id = %model,
        );
        if region.span().is_disabled() {
            self.create_generate_content_stream_inner(request, model, url, region)
                .await
        } else {
            let span = region.span().clone();
            self.create_generate_content_stream_inner(request, model, url, region)
                .instrument(span)
                .await
        }
    }

    async fn create_generate_content_stream_inner(
        &self,
        request: &GenerateContentRequestWrapper,
        model_id: String,
        url: String,
        region: crate::span_timing::Region,
    ) -> Result<(
        BoxStream<'static, Result<GenerateContentResponse>>,
        Option<ResponseModelMetadata>,
    )> {
        let mut span_timing = StreamSpanTiming::start(region);

        // The model rides the URL path; `GenerateContentRequest::model` is
        // `serde(skip)` so the body never carries it.
        if let Some(limit) = request.inner.generation_config.as_ref().and_then(|c| c.max_output_tokens) {
            self.validate_output_budget(limit)?;
        }
        let body = serde_json::to_vec(&request.inner)?;

        tracing::debug!(
            base_url = %self.base_url,
            model_id = model_id.as_str(),
            "Sending Gemini generateContent stream request"
        );

        let grok_headers = GrokRequestHeaders {
            conv_id: request.x_grok_conv_id.as_deref().unwrap_or_default(),
            req_id: request.x_grok_req_id.as_deref().unwrap_or_default(),
            model_id: &model_id,
            session_id: request.x_grok_session_id.as_deref().unwrap_or_default(),
            turn_idx: request.x_grok_turn_idx.as_deref(),
            transient_retry: request.x_grok_transient_retry.as_deref(),
            agent_id: request.x_grok_agent_id.as_deref().unwrap_or_default(),
            deployment_id: request.x_grok_deployment_id.as_deref(),
            user_id: request.x_grok_user_id.as_deref(),
        };
        self.prepare_bearer().await;
        let SentRequest {
            builder,
            sent_bearer,
        } = self.post(url.as_str());
        let http_request = grok_headers
            .apply(self, builder)
            .header(ACCEPT, HeaderValue::from_static("text/event-stream"))
            .body(body);

        let built_request = http_request.build().map_err(|e| {
            tracing::error!("Failed to build HTTP request: {}", e);
            SamplingError::Http(e)
        })?;

        tracing::debug!(
            url = %built_request.url(),
            method = %built_request.method(),
            "Sending generateContent stream request"
        );
        Self::log_request_headers(&built_request, "generate_content");
        let response = self
            .execute_stream_request(built_request, &mut span_timing)
            .await?;

        let status = response.status();
        if let Some(received) = &self.attempt_status {
            received.store(status.as_u16(), std::sync::atomic::Ordering::Relaxed);
        }
        span_timing
            .span()
            .record(STATUS_CODE, status.as_u16() as i64);
        span_timing.span().record(SUCCESS, status.is_success());
        if !status.is_success() {
            let model_metadata = extract_model_metadata(response.headers());
            let should_retry = extract_should_retry(response.headers());
            let header_retry_after = extract_retry_after(response.headers());
            let bytes = response.bytes().await?;
            if let Some(error) = classify_rejection(ApiBackend::GenerateContent, status, should_retry, &bytes) {
                return Err(error);
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                span_timing.span().record(ERROR, "unauthorized (401)");
                self.record_401_attribution(
                    crate::attribution::SamplingConsumer::GenerateContentStream,
                    sent_bearer.as_deref(),
                );
                let server_message = user_facing_api_error_message(status, bytes.as_ref());
                return Err(auth_rejected(
                    format!("Unauthorized (401) from {url}: {server_message}"),
                    sent_bearer.as_deref(),
                ));
            }
            // The Gemini 429 advises its delay inside the envelope
            // (`google.rpc.RetryInfo`), not always in `Retry-After`.
            let retry_after_secs =
                header_retry_after.or_else(|| parse_error_retry_delay(bytes.as_ref()));
            let message = user_facing_api_error_message(status, bytes.as_ref());
            span_timing.span().record(ERROR, message.as_str());
            tracing::error!(
                status = %status,
                error_message = %message,
                body_preview = %Self::body_preview(bytes.as_ref()),
                model_id = %model_id,
                "generateContent API error"
            );
            return Err(SamplingError::Api {
                status,
                message,
                model_metadata,
                retry_after_secs,
                should_retry,
                error_code: parse_error_code(bytes.as_ref()),
            });
        }

        let model_metadata = extract_model_metadata(response.headers());

        if !is_event_stream_response(response.headers()) {
            // A 2xx whose body is JSON rather than SSE (proxy guardrail block
            // relayed as 200, or `alt=sse` dropped on the way): buffer it and
            // feed the decoder the chunks it would have streamed.
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let events = async_stream::try_stream! {
                // Keep body IO inside the stream's idle and cancellation boundaries.
                let bytes = response.bytes().await?;
                tracing::warn!(
                    content_type = %content_type,
                    body_preview = %Self::body_preview(bytes.as_ref()),
                    model_id = %model_id,
                    "generateContent 2xx response is not an event stream; decoding the buffered body"
                );
                for event in decode_generate_content_json_body(bytes.as_ref()) {
                    yield event?;
                }
            }.boxed();
            return Ok((
                span_timing.hold_until_first_content(events, generate_content_chunk_class),
                model_metadata,
            ));
        }

        // Strip UTF-8 BOM if present
        const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
        let mut is_first = true;
        let byte_stream = response.bytes_stream().map(move |result| {
            result.map(|bytes| {
                if is_first {
                    is_first = false;
                    if bytes.starts_with(UTF8_BOM) {
                        return bytes.slice(UTF8_BOM.len()..);
                    }
                }
                bytes
            })
        });

        // Each `data:` line is one complete `GenerateContentResponse` chunk;
        // the wire has no event names and no `[DONE]` sentinel. Transport
        // errors terminate the stream after the first error (the
        // `chat_completion_stream` pattern); blank frames are skipped.
        let events = byte_stream
            .eventsource()
            .scan(false, |had_transport_error, event_res| {
                if *had_transport_error {
                    return std::future::ready(None);
                }
                let item = match event_res {
                    Ok(event) => {
                        let data = event.data.trim();
                        if data.is_empty() {
                            None
                        } else {
                            if tracing::enabled!(
                                target: crate::sampling_log::TARGET,
                                tracing::Level::INFO
                            ) {
                                tracing::info!(
                                    target: crate::sampling_log::TARGET,
                                    event = "sse_chunk",
                                    backend = "generate_content",
                                    data = %Self::body_preview(data.as_bytes()),
                                );
                            }
                            Some(parse_generate_content_chunk(data))
                        }
                    }
                    Err(e) => {
                        *had_transport_error = true;
                        Some(Err(sse_error(e)))
                    }
                };
                std::future::ready(Some(item))
            })
            .filter_map(std::future::ready)
            .boxed();

        Ok((
            span_timing.hold_until_first_content(events, generate_content_chunk_class),
            model_metadata,
        ))
    }

    /// `{base}/interactions` — Gemini Interactions API endpoint under `base_url`
    /// (e.g. `https://generativelanguage.googleapis.com/v1beta/interactions`).
    /// Omits `Api-Revision` header so requests default to the post-2026-06-08 `Step[]` schema.
    fn interactions_url(&self) -> String {
        self.endpoint("interactions")
    }

    /// Send a conversation request using the Google Gemini Interactions API (`/v1beta/interactions`, SSE).
    pub async fn conversation_stream_interactions(
        &self,
        mut request: ConversationRequest,
    ) -> Result<(
        BoxStream<'static, Result<InteractionsSseEvent>>,
        Option<ResponseModelMetadata>,
    )> {
        self.apply_conversation_defaults(&mut request)?;

        let trace = request.trace.take();
        let mut wrapper =
            InteractionsRequestWrapper::new(build_interactions_stream_request(&request));
        wrapper.x_grok_conv_id = request.x_grok_conv_id.clone();
        wrapper.x_grok_req_id = request.x_grok_req_id.clone();
        wrapper.x_grok_session_id = request.x_grok_session_id.clone();
        wrapper.x_grok_turn_idx = request.x_grok_turn_idx.clone();
        wrapper.x_grok_transient_retry = request.x_grok_transient_retry.clone();
        wrapper.x_grok_agent_id = request.x_grok_agent_id.clone();
        wrapper.x_grok_deployment_id = request.x_grok_deployment_id.clone();
        wrapper.x_grok_user_id = request.x_grok_user_id.clone();
        wrapper.trace = trace;

        self.create_interactions_stream(wrapper).await
    }

    /// Open a streaming `/v1beta/interactions` request (plain JSON, no `Api-Revision` header).
    pub async fn create_interactions_stream(
        &self,
        mut request: InteractionsRequestWrapper,
    ) -> Result<(
        BoxStream<'static, Result<InteractionsSseEvent>>,
        Option<ResponseModelMetadata>,
    )> {
        request.trace.take();
        let raw_model = self.generate_content_model(
            (!request.inner.model.is_empty()).then_some(request.inner.model.as_str()),
        );
        let model =
            xai_grok_sampling_types::conversation::canonical_interactions_model_slug(&raw_model)
                .into_owned();
        request.inner.model = model.clone();
        request.inner.store = false;
        request.inner.stream = true;
        if let Some(limit) = self.defaults.max_completion_tokens
            .or_else(|| self.wire.max_output_tokens.map(std::num::NonZeroU32::get))
        {
            request.inner.generation_config.get_or_insert_with(Default::default)
                .max_output_tokens.get_or_insert(limit);
        }
        let url = self.interactions_url();
        let region = crate::span_timing::Region::from_span(tracing::info_span!(
            "sampling.interactions_stream",
            status_code = tracing::field::Empty,
            success = tracing::field::Empty,
            error = tracing::field::Empty,
            model_id = %model,
        ));
        if region.span().is_disabled() {
            self.create_interactions_stream_inner(&request, model, url, region)
                .await
        } else {
            let span = region.span().clone();
            self.create_interactions_stream_inner(&request, model, url, region)
                .instrument(span)
                .await
        }
    }

    async fn create_interactions_stream_inner(
        &self,
        request: &InteractionsRequestWrapper,
        model_id: String,
        url: String,
        region: crate::span_timing::Region,
    ) -> Result<(
        BoxStream<'static, Result<InteractionsSseEvent>>,
        Option<ResponseModelMetadata>,
    )> {
        let mut span_timing = StreamSpanTiming::start(region);
        if let Some(limit) = request.inner.generation_config.as_ref().and_then(|c| c.max_output_tokens) {
            self.validate_output_budget(limit)?;
        }
        let body = serde_json::to_vec(&request.inner)?;

        tracing::debug!(
            base_url = %self.base_url,
            model_id = model_id.as_str(),
            "Sending Gemini Interactions stream request"
        );

        let grok_headers = GrokRequestHeaders {
            conv_id: request.x_grok_conv_id.as_deref().unwrap_or_default(),
            req_id: request.x_grok_req_id.as_deref().unwrap_or_default(),
            model_id: &model_id,
            session_id: request.x_grok_session_id.as_deref().unwrap_or_default(),
            turn_idx: request.x_grok_turn_idx.as_deref(),
            transient_retry: request.x_grok_transient_retry.as_deref(),
            agent_id: request.x_grok_agent_id.as_deref().unwrap_or_default(),
            deployment_id: request.x_grok_deployment_id.as_deref(),
            user_id: request.x_grok_user_id.as_deref(),
        };
        self.prepare_bearer().await;
        let SentRequest {
            builder,
            sent_bearer,
        } = self.post(url.as_str());
        // Never send `Api-Revision` header (`I2 NoLegacyRevision`).
        let http_request = grok_headers
            .apply(self, builder)
            .header(ACCEPT, HeaderValue::from_static("text/event-stream"))
            .body(body);

        let built_request = http_request.build().map_err(|e| {
            tracing::error!("Failed to build HTTP request: {}", e);
            SamplingError::Http(e)
        })?;

        Self::log_request_headers(&built_request, "interactions");
        let response = self
            .execute_stream_request(built_request, &mut span_timing)
            .await?;

        let status = response.status();
        if let Some(received) = &self.attempt_status {
            received.store(status.as_u16(), std::sync::atomic::Ordering::Relaxed);
        }
        span_timing
            .span()
            .record(STATUS_CODE, status.as_u16() as i64);
        span_timing.span().record(SUCCESS, status.is_success());
        if !status.is_success() {
            let model_metadata = extract_model_metadata(response.headers());
            let should_retry = extract_should_retry(response.headers());
            let header_retry_after = extract_retry_after(response.headers());
            let bytes = response.bytes().await?;
            if let Some(error) = classify_rejection(ApiBackend::Interactions, status, should_retry, &bytes) {
                return Err(error);
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                span_timing.span().record(ERROR, "unauthorized (401)");
                self.record_401_attribution(
                    crate::attribution::SamplingConsumer::InteractionsStream,
                    sent_bearer.as_deref(),
                );
                let server_message = user_facing_api_error_message(status, bytes.as_ref());
                return Err(auth_rejected(
                    format!("Unauthorized (401) from {url}: {server_message}"),
                    sent_bearer.as_deref(),
                ));
            }
            let retry_after_secs =
                header_retry_after.or_else(|| parse_error_retry_delay(bytes.as_ref()));
            let message = user_facing_api_error_message(status, bytes.as_ref());
            span_timing.span().record(ERROR, message.as_str());
            tracing::error!(
                status = %status,
                error_message = %message,
                body_preview = %Self::body_preview(bytes.as_ref()),
                model_id = %model_id,
                "Interactions API error"
            );
            return Err(SamplingError::Api {
                status,
                message,
                model_metadata,
                retry_after_secs,
                should_retry,
                error_code: parse_error_code(bytes.as_ref()),
            });
        }

        let model_metadata = extract_model_metadata(response.headers());

        if !is_event_stream_response(response.headers()) {
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let events = async_stream::try_stream! {
                let bytes = response.bytes().await?;
                tracing::warn!(
                    content_type = %content_type,
                    body_preview = %Self::body_preview(bytes.as_ref()),
                    model_id = %model_id,
                    "interactions 2xx response is not an event stream; decoding the buffered body"
                );
                for event in decode_interactions_json_body(bytes.as_ref()) {
                    yield event?;
                }
            }
            .boxed();
            return Ok((
                span_timing.hold_until_first_content(events, interactions_event_class),
                model_metadata,
            ));
        }

        const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
        let mut is_first = true;
        let byte_stream = response.bytes_stream().map(move |result| {
            result.map(|bytes| {
                if is_first {
                    is_first = false;
                    if bytes.starts_with(UTF8_BOM) {
                        return bytes.slice(UTF8_BOM.len()..);
                    }
                }
                bytes
            })
        });

        let events = byte_stream
            .eventsource()
            .scan(false, |had_transport_error, event_res| {
                if *had_transport_error {
                    return std::future::ready(None);
                }
                let item = match event_res {
                    Ok(event) => {
                        let data = event.data.trim();
                        if data.is_empty() || crate::stream::interactions::is_interactions_sse_done(data) {
                            None
                        } else {
                            if tracing::enabled!(
                                target: crate::sampling_log::TARGET,
                                tracing::Level::INFO
                            ) {
                                tracing::info!(
                                    target: crate::sampling_log::TARGET,
                                    event = "sse_chunk",
                                    backend = "interactions",
                                    data = %Self::body_preview(data.as_bytes()),
                                );
                            }
                            Some(parse_interactions_event(&event.event, data))
                        }
                    }
                    Err(e) => {
                        *had_transport_error = true;
                        Some(Err(sse_error(e)))
                    }
                };
                std::future::ready(Some(item))
            })
            .filter_map(std::future::ready)
            .boxed();

        Ok((
            span_timing.hold_until_first_content(events, interactions_event_class),
            model_metadata,
        ))
    }

    /// Backend-aware streaming call that collects the full response.
    /// Honors the request's [`LengthPolicy`](xai_grok_sampling_types::LengthPolicy) like the actor path.
    /// The default still fails a text-only or empty `Length` stop, so side callers never persist a silently truncated result.
    pub async fn conversation_collect(
        &self,
        request: ConversationRequest,
    ) -> Result<ConversationResponse> {
        self.conversation_collect_with_idle_timeout(request, std::time::Duration::from_secs(300))
            .await
    }

    /// [`Self::conversation_collect`] with a caller-chosen idle timeout, for short side calls (autocomplete, memory notes) that must give up fast.
    pub async fn conversation_collect_with_idle_timeout(
        &self,
        request: ConversationRequest,
        idle_timeout: std::time::Duration,
    ) -> Result<ConversationResponse> {
        self.conversation_collect_with_metrics(request, idle_timeout)
            .await
            .map(|(response, _)| response)
    }

    /// Collect through the same terminal checks as the actor, retaining timing for compact calls.
    pub async fn conversation_collect_with_metrics(
        &self,
        request: ConversationRequest,
        idle_timeout: std::time::Duration,
    ) -> Result<(ConversationResponse, crate::InferenceLatencyStats)> {
        use crate::cache_monitor::{FANOUT, PromptCacheBreakMonitor, PromptCacheFanout};
        use xai_grok_sampling_types::StopReason;
        let route = self.replay_affinity(&request);
        let sample = PromptCacheBreakMonitor::capture(&request, &route);
        let permit = PromptCacheFanout::join(&request, &route).await;
        let result = FANOUT.scope(permit, self.collect_attempt(request, idle_timeout)).await;
        if let Ok((response, _)) = &result
            && matches!(response.stop_reason, Some(StopReason::Stop | StopReason::ToolCalls))
        {
            PromptCacheBreakMonitor::completed(sample);
        }
        result
    }

    async fn collect_attempt(
        &self,
        mut request: ConversationRequest,
        idle_timeout: std::time::Duration,
    ) -> Result<(ConversationResponse, crate::InferenceLatencyStats)> {
        let native = self.native_history_for_conversation(&request);
        if native.context().requirement() == NativeHistoryRequirement::Selected
            && self.api_backend() != ApiBackend::Messages
        {
            request.invalidate_encoded();
            return Err(RequestValidationError::NativeHistory {
                reason: NativePlanRefusal::StaleContext,
            }
            .into());
        }
        let request_id = crate::types::RequestId::random();
        let length_policy = request.length_policy;
        let result = match self.api_backend() {
            ApiBackend::ChatCompletions => {
                let (raw, meta) = self.conversation_stream(request).await?;
                let events =
                    crate::stream::stream_chat_completions(raw, meta, request_id, idle_timeout);
                crate::stream::collect_response(events).await
            }
            ApiBackend::Responses => {
                // STABLE-REMINDER-1 (apex-ayl.110): collect is a side-call API —
                // per-call anchor (never persisted across collect calls); conv-id
                // gating inside the entry decides Anchor vs Legacy.
                let (raw, meta, doom_loop) = self
                    .conversation_stream_responses(request, &mut None)
                    .await?;
                let events =
                    crate::stream::stream_responses(raw, meta, request_id, idle_timeout, doom_loop);
                crate::stream::collect_response(events).await
            }
            ApiBackend::Messages => {
                let (frames, meta) = self
                    .conversation_stream_messages_frames_with_history(request, None, native)
                    .await?;
                let raw = frames.map(|result| result.map(|frame| frame.event)).boxed();
                let events = crate::stream::stream_messages(raw, meta, request_id, idle_timeout);
                crate::stream::collect_response(events).await
            }
            ApiBackend::GenerateContent => {
                let model = self.generate_content_model(request.model.as_deref());
                let (raw, meta) = self.conversation_stream_generate_content(request).await?;
                let events = crate::stream::stream_generate_content(
                    raw,
                    meta,
                    model,
                    request_id,
                    idle_timeout,
                );
                crate::stream::collect_response(events).await
            }
            ApiBackend::Interactions => {
                let raw_model = self.generate_content_model(request.model.as_deref());
                let model =
                    xai_grok_sampling_types::conversation::canonical_interactions_model_slug(
                        &raw_model,
                    )
                    .into_owned();
                let (raw, meta) = self.conversation_stream_interactions(request).await?;
                let events = crate::stream::stream_interactions(
                    raw,
                    meta,
                    model,
                    request_id,
                    idle_timeout,
                );
                crate::stream::collect_response(events).await
            }
        };
        let (response, metrics) = result.map_err(stream_collect_error)?;
        Ok((apply_length_policy(length_policy, response)?, metrics))
    }
}

/// Applies the request's [`xai_grok_sampling_types::LengthPolicy`] to a collected response.
/// Fails a `Length` stop the policy rejects, logs the salvage breadcrumb otherwise.
/// The single gate shared by `drive_l2` and the direct-collect path so the two cannot drift.
pub(crate) fn apply_length_policy(
    policy: xai_grok_sampling_types::LengthPolicy,
    response: xai_grok_sampling_types::ConversationResponse,
) -> Result<xai_grok_sampling_types::ConversationResponse> {
    use xai_grok_sampling_types::LengthVerdict;
    match policy.verdict(&response) {
        LengthVerdict::Pass => Ok(response),
        LengthVerdict::Fail => Err(SamplingError::MaxTokensTruncation),
        LengthVerdict::Salvage => {
            // Breadcrumb for "why did the user get half an answer".
            tracing::info!(
                content_len = response.assistant().map_or(0, |a| a.content.len()),
                completion_tokens = response.usage.as_ref().map(|u| u.completion_tokens),
                "salvaging Length-truncated response per LengthPolicy::CompletePartial"
            );
            Ok(response)
        }
        LengthVerdict::SalvageToolCalls => {
            // Breadcrumb for counting turns rescued from max_tokens_truncation.
            tracing::info!(
                tool_calls = response.tool_calls().len(),
                content_len = response.assistant().map_or(0, |a| a.content.len()),
                completion_tokens = response.usage.as_ref().map(|u| u.completion_tokens),
                "completing Length-truncated response with completed tool calls"
            );
            Ok(response)
        }
    }
}

fn stream_collect_error(info: SamplingErrorInfo) -> SamplingError {
    crate::actor::request_task::synthesize_from_info(&info)
}

#[cfg(test)]
#[path = "client_route_tests.rs"]
mod route_tests;

#[cfg(test)]
#[path = "client_wire_tests.rs"]
mod wire_tests;

#[cfg(test)]
mod tests {
    use xai_grok_sampling_types::conversation::native_search_history::*;
    use xai_grok_sampling_types::conversation::projection::{
        Boundary, DiscoveryOrigin, NativeHistoryAction, NativeQualification, NativeReplayDialect,
        NativeReplayDomain, NativeReplayShape, TargetRoute,
    };
    use xai_grok_sampling_types::request_validation::NativeHistoryRequest;

    fn native_content_digest(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(bytes))
    }

    fn k1_prepare(
        client: &SamplingClient,
        mut request: ConversationRequest,
        endpoint: &str,
        streaming: bool,
    ) -> ConversationRequest {
        use serde_json::{Value, json};
        use std::collections::BTreeMap;
        use std::sync::Arc;
        use xai_grok_sampling_types::ConversationItem as Item;
        use xai_grok_sampling_types::conversation::tool_search::ToolSearchItem;

        let mut blobs = BTreeMap::<String, Arc<[u8]>>::new();
        let mut put = |kind: &str, value: Value| {
            let bytes = serde_json::to_vec(&value).unwrap();
            let reference = NativeBlobRef {
                kind: kind.into(),
                byte_len: bytes.len() as u64,
                digest: native_content_digest(&bytes),
            };
            blobs.insert(reference.digest.clone(), bytes.into());
            reference
        };
        let source_coordinate = |block| NativeSourceCoordinate {
            lineage: "k1-lineage".into(),
            producing_binding: "k1-issued-A".into(),
            turn: 1,
            item: 0,
            response: 0,
            block,
            submember: None,
            occurrence: block,
        };
        let raw = [
            json!({"type":"server_tool_use","id":"srvtoolu_k1","name":"tool_search_tool_regex","input":{"query":"private fixture query"}}),
            json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_k1","content":{"type":"tool_search_tool_search_result","tool_references":[]}}),
        ];
        let offset = request.items.len();
        let mut original = request.items.clone();
        original.extend(raw.iter().map(|value| Item::Discovery {
            item: ToolSearchItem::from_wire(value.clone()).unwrap(),
        }));
        original.push(Item::user("Continue after search."));
        let input_history_bytes: Arc<[u8]> = serde_json::to_vec(&original).unwrap().into();
        let history = NativeHistoryBoundary {
            items: original.len() as u64,
            digest: native_content_digest(&input_history_bytes),
        };
        let origin = put(
            "producing_binding",
            json!({"request":"k1-issued-A","generation":17,"origin":{"status":"Unknown"}}),
        );
        let source = NativeSource {
            schema_version: 2,
            lineage: "k1-lineage".into(),
            source_revision: 3,
            producing_bindings: vec![NativeProducingBinding {
                request: "k1-issued-A".into(),
                generation: Some(17),
                origin: json!({"status":"Unknown"}),
                receipt: None,
                origin_ref: origin.clone(),
            }],
            responses: vec![NativeResponseBoundary {
                occurrence: 0,
                request: "k1-issued-A".into(),
                lease: 1,
                attempt: 1,
                continuation: 0,
                provider_response_id: Some(json!("msg_k1")),
                source_stop_reason: Some("end_turn".into()),
                block_start: 0,
                block_end: 2,
                stream_complete: true,
                status: NativeResponseStatus::Accepted,
            }],
            ordered_blocks: raw
                .iter()
                .enumerate()
                .map(|(index, value)| NativeRawBlock {
                    coordinates: source_coordinate(index as u64),
                    wire_index: index as u32,
                    arrival_ordinal: index as u64,
                    block: put("raw_block", value.clone()),
                    partial: None,
                    state: NativeBlockState::ClosedFaithful,
                    eligible_ref: None,
                    eligible_unavailable: None,
                })
                .collect(),
            eligible_snapshots: vec![],
            older_sources: vec![],
        };
        let source_ref = put(
            "source",
            serde_json::to_value(NativeSourceV2::from_parts(source.clone(), vec![])).unwrap(),
        );
        let active_ref = put(
            "active",
            serde_json::to_value(NativeActive::default()).unwrap(),
        );
        let mut ledger = NativeLedger {
            source_digest: source_ref.digest.clone(),
            active_digest: active_ref.digest.clone(),
            groups: vec![NativeGroupRecord {
                key: "k1-completed".into(),
                family: "Messages".into(),
                execution: "server".into(),
                origin_ref: origin.clone(),
                validated_join: Some("srvtoolu_k1".into()),
                keyless_server_fifo: false,
                members: (0..2).map(source_coordinate).collect(),
                duplicate_observations: vec![],
                state: "Completed".into(),
            }],
            accounting: (0..2)
                .map(|index| NativeViewLink {
                    source: source_coordinate(index),
                    source_digest: source_ref.digest.clone(),
                    view_item: Some(offset as u64 + index),
                    view_digest: Some(native_content_digest(
                        &serde_json::to_vec(&original[offset + index as usize]).unwrap(),
                    )),
                    role: "Discovery".into(),
                    source_subrange: None,
                })
                .collect(),
            ..Default::default()
        };
        ledger
            .lifecycle
            .groups
            .insert("k1-completed".into(), "Completed".into());
        let ledger_ref = put(
            "ledger",
            serde_json::to_value(NativeLedgerV2::from_parts(ledger.clone(), vec![])).unwrap(),
        );
        let record = NativeSearchHistoryV1 {
            schema_version: 2,
            policy_revision: 1,
            reader_floor: 2,
            limits_revision: 1,
            lineage: NativeLineage {
                id: "k1-lineage".into(),
                source_revision: 3,
                source_digest: source_ref.digest.clone(),
            },
            generation: 5,
            high_water: 7,
            source: source_ref,
            active: active_ref,
            ledger: ledger_ref,
            history_boundary: history.clone(),
            exchange_snapshot: None,
            previous_checkpoint: None,
            capacity: BTreeMap::new(),
        };
        let (normalized, _) = client.finalize_conversation_messages(&request).unwrap();
        request = normalized;
        let model = request.model.clone().unwrap();
        let admission =
            request
                .search_admission
                .unwrap_or(xai_grok_sampling_types::SearchAdmission {
                    supports_search_tool: false,
                    has_searchable_tools: false,
                });
        request.search_admission = Some(admission);
        let domain = NativeReplayDomain {
            backend: ApiBackend::Messages,
            dialect: NativeReplayDialect::Messages,
            model: model.clone(),
            row: model.clone(),
            provider: "offline".into(),
            deployment: "offline".into(),
            deployment_revision: "1".into(),
            endpoint: endpoint.into(),
            principal: "fixture".into(),
        };
        let route = TargetRoute::new(ApiBackend::Messages, Boundary::Vertex, admission);
        let selected: Vec<_> = (0..2).map(source_coordinate).collect();
        let identity = NativeIdentityExtension::Revision2 {
            eligible_member_links: vec![],
            eligible_member_accounting: vec![],
        };
        let authorship = (0..2)
            .map(|index| (index, NativeIdAuthorship::Provider))
            .collect();
        let core = prepare_native_history_core(
            &NativePureHistory {
                record: &record,
                source: &source,
                ledger: &ledger,
                identity: &identity,
                blobs: &blobs,
                authorship: &authorship,
            },
            &NativeProjectionInputs {
                messages_replay_declarations: &xai_grok_sampling_types::conversation::native_search_history::NativeMessagesReplayDeclarations::default(),
                target_model_id: &model,
                target: &route,
                tools: &request.tools,
                current: None,
                selected: &selected,
                origin_domains: &Default::default(),
                pending: &Default::default(),
                prior_f: None,
            },
            |_| {
                (
                    DiscoveryOrigin {
                        boundary: Boundary::Vertex,
                        owner_model_id: None,
                    },
                    NativeQualification {
                        source: None,
                        target: Some(domain.clone()),
                        request: Some(domain.clone()),
                        original_admission: admission,
                        shape: NativeReplayShape {
                            family: NativeReplayFamily::MessagesServer,
                            keyless_server: false,
                            output_id_present: false,
                            completed: true,
                            result_error: false,
                            referenced_members: 0,
                        },
                        receipt: None,
                        intact_membership: true,
                        current_backing: false,
                        faithful_identity: true,
                    },
                )
            },
        )
        .unwrap();
        assert_eq!(core.decision.groups.len(), 1);
        assert_eq!(core.decision.groups[0].action, NativeHistoryAction::F);
        assert_eq!(core.accounting.qualification, core.decision.qualification);
        assert_eq!(core.accounting.raw_members.len(), 2);
        assert!(core.accounting.references.is_empty());
        assert_eq!(core.decision.members.len(), 2);
        assert_eq!(core.accounting.groups.demoted, 1);
        assert_eq!(core.accounting.members.demoted, 2);
        assert_eq!(
            core.decision.members[0].neutral.as_ref().unwrap().kind,
            NativeNeutralKind::Call
        );
        assert_eq!(
            core.decision.members[1].neutral.as_ref().unwrap().kind,
            NativeNeutralKind::Result
        );
        assert!(core.decision.members.iter().all(|member| {
            member
                .neutral
                .as_ref()
                .is_some_and(|text| text.text.len() <= 128)
        }));
        assert!(
            core.decision
                .members
                .iter()
                .map(|member| member.neutral.as_ref().unwrap().text.len())
                .sum::<usize>()
                <= 256
        );
        let mut replacements = BTreeMap::new();
        for member in &core.decision.members {
            let link = ledger
                .accounting
                .iter()
                .find(|link| link.source == member.source)
                .unwrap();
            assert!(member.raw.is_none());
            let output = member
                .neutral
                .as_ref()
                .map(|neutral| Item::assistant(neutral.text.clone()));
            assert!(
                replacements
                    .insert(link.view_item.unwrap() as usize, output)
                    .is_none()
            );
        }
        request.items = original
            .into_iter()
            .enumerate()
            .flat_map(|(index, item)| replacements.remove(&index).unwrap_or(Some(item)))
            .collect();
        assert!(replacements.is_empty());
        let (normalized, streaming_carrier) =
            client.finalize_conversation_messages(&request).unwrap();
        request = normalized;
        let encoded = if streaming {
            streaming_carrier
        } else {
            xai_grok_sampling_types::request_validation::validate_and_encode_messages_request(
                &xai_grok_sampling_types::build_messages_request(&request),
            )
            .unwrap()
        };
        let carrier = NativeFinalCarrier::capture(encoded.as_bytes().to_vec().into()).unwrap();
        let declarations: Vec<Value> = carrier
            .declarations()
            .map(|bytes| serde_json::from_slice(bytes).unwrap())
            .unwrap_or_default();
        let identities = declarations
            .into_iter()
            .enumerate()
            .filter_map(|(index, declaration)| {
                let schema_value = declaration.get("input_schema")?;
                let schema_bytes: Arc<[u8]> = serde_json::to_vec(schema_value).unwrap().into();
                let schema = NativeBlobRef {
                    kind: "eligible_schema".into(),
                    byte_len: schema_bytes.len() as u64,
                    digest: native_content_digest(&schema_bytes),
                };
                let snapshot = NativeEligibleSnapshot {
                    version: 1,
                    namespace_kind: NativeNamespaceKind::GrokBuild,
                    qualified_namespace: "grok_build".into(),
                    child_name: declaration["name"].as_str().unwrap().into(),
                    schema: schema.clone(),
                    binding: origin.clone(),
                };
                let provenance_bytes: Arc<[u8]> = serde_json::to_vec(&snapshot).unwrap().into();
                Some(NativeDeclarationIdentity {
                    declaration_index: index as u64,
                    child_index: None,
                    namespace_kind: snapshot.namespace_kind,
                    qualified_namespace: snapshot.qualified_namespace,
                    child_name: snapshot.child_name,
                    declaration,
                    schema,
                    schema_bytes,
                    provenance: NativeBlobRef {
                        kind: "eligible_snapshot".into(),
                        byte_len: provenance_bytes.len() as u64,
                        digest: native_content_digest(&provenance_bytes),
                    },
                    provenance_bytes,
                    binding_bytes: Some(blobs[&origin.digest].clone()),
                })
            })
            .collect();
        let context = NativeHistoryRequestContext::captured(
            NativeHistoryRequirement::Selected,
            NativeHistoryCapture {
                history,
                history_revision: 11,
                lineage: record.lineage.clone(),
                native_generation: 5,
                high_water: 7,
                projection_revision: 0,
                strict_append_sequence: 13,
                binding_generation: 17,
                install_generation: 19,
                issued_request: "k1-issued-A".into(),
                target: domain,
                execution: NativeHistoryExecution::Server,
                original_admission: admission,
                versions: NativeHistoryVersions {
                    schema: 2,
                    policy: 1,
                    projection: 1,
                    reader: 2,
                    limits: 1,
                },
            },
            NativeHistoryWriteAuthority::SendOnly,
        );
        let plan = NativeHistoryPlan::checked(
            context.clone(),
            NativeHistoryPlanInput {
                ledger_bytes: blobs[&record.ledger.digest].clone(),
                record,
                input_history_bytes,
                lowering_request: &request,
                post_history_bytes: serde_json::to_vec(&request.items).unwrap().into(),
                carrier,
                identities,
                qualification: core.accounting.qualification.clone(),
                core,
            },
        )
        .unwrap();
        assert_eq!(plan.readiness(), &NativePlanReadiness::Tentative);
        assert_eq!(
            validate_native_history_plan(&context, Some(&plan), plan.carrier()),
            Err(NativePlanRefusal::NotReady)
        );
        let plan = plan.send_only().unwrap();
        assert_eq!(
            validate_native_history_plan(&context, Some(&plan), plan.carrier()),
            Ok(NativeHistoryReady::SendOnly)
        );
        let body: Value = serde_json::from_slice(encoded.as_bytes()).unwrap();
        assert_eq!(body["max_tokens"], request.max_output_tokens.unwrap());
        assert_eq!(body.get("stream"), streaming.then_some(&Value::Bool(true)));
        request.encoded = streaming.then_some(encoded);
        request.native_history = Some(NativeHistoryRequest::new(context, Some(plan)));
        request
    }
    #[derive(Clone, Copy, Debug)]
    enum K1Route {
        Banked,
        Direct,
        Collect,
        NonStreaming,
        Actor,
        CaptureActor,
    }

    struct K1Http {
        config: SamplerConfig,
        bodies: std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl K1Http {
        async fn start() -> Self {
            let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let observed = bodies.clone();
            let app = Router::new().fallback(post(move |uri: axum::http::Uri, body: Bytes| {
                let observed = observed.clone();
                async move {
                    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    observed.lock().unwrap().push(body.to_vec());
                    let path = match uri.path() {
                        "/v1/chat/completions" => V3n5Path::ChatStream,
                        "/v1/responses" => V3n5Path::ResponsesStream,
                        _ if value.get("stream") == Some(&serde_json::Value::Bool(true)) => {
                            V3n5Path::MessagesStream
                        }
                        _ => V3n5Path::Messages,
                    };
                    let (content_type, response) = v3n5_success_reply(path);
                    axum::response::Response::builder()
                        .header("content-type", content_type)
                        .body(axum::body::Body::from(response))
                        .unwrap()
                }
            }));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                config: SamplerConfig {
                    base_url: format!("http://{address}/v1"),
                    api_backend: ApiBackend::Messages,
                    model: "k1-model".into(),
                    max_completion_tokens: Some(4096),
                    max_retries: Some(0),
                    ..minimal_config()
                },
                bodies,
                server,
            }
        }
    }

    #[derive(Default)]
    struct K1Lifecycle {
        completed: usize,
        failed: usize,
        retries: usize,
        attempts: usize,
        ends: usize,
        dispatches: u64,
    }

    async fn k1_send(
        route: K1Route,
        client: &SamplingClient,
        config: SamplerConfig,
        request: ConversationRequest,
    ) -> (Result<()>, K1Lifecycle) {
        use crate::{RequestId, RetryPolicy, SamplerActor, SamplingEvent};
        let mut lifecycle = K1Lifecycle::default();
        let result = match route {
            K1Route::Actor | K1Route::CaptureActor => {
                let (events, mut receiver) = tokio::sync::mpsc::unbounded_channel();
                let handle = SamplerActor::spawn(
                    config.clone(),
                    RetryPolicy {
                        max_retries: 0,
                        ..Default::default()
                    },
                    events,
                );
                let id = RequestId::random();
                let lease = NativeCaptureLease::issue(
                    "k1-capture".into(),
                    id.as_str().into(),
                    1,
                    1,
                    NATIVE_CONTROL_BYTES,
                );
                let result = if matches!(route, K1Route::CaptureActor) {
                    handle
                        .submit_and_collect_with_native_capture(
                            id.clone(),
                            request,
                            config,
                            lease.clone(),
                        )
                        .await
                } else {
                    handle
                        .submit_and_collect_with_config(id.clone(), request, config)
                        .await
                };
                assert!(
                    result.terminal_event_queued,
                    "K1 actor completion queues its terminal event"
                );
                assert!(
                    !handle.is_active(id).await,
                    "K1 request task completes normally"
                );
                drop(handle);
                while let Some(event) = receiver.recv().await {
                    match event {
                        SamplingEvent::Completed { .. } => lifecycle.completed += 1,
                        SamplingEvent::Failed { error, .. } => {
                            lifecycle.failed += 1;
                            assert!(!error.is_retryable, "K1 terminal refusal is nonretryable");
                        }
                        SamplingEvent::Retrying { .. } => lifecycle.retries += 1,
                        SamplingEvent::NativeAttemptEvidence {
                            evidence,
                            lease: observed,
                            ..
                        } => {
                            assert!(observed.same_lease(&lease));
                            match evidence {
                                NativeEvidenceEvent::Attempt(attempt) => {
                                    lifecycle.attempts += 1;
                                    lifecycle.dispatches += attempt.http_dispatches;
                                    if result.result.is_err() {
                                        assert!(!attempt.response_started);
                                        assert!(!attempt.stream_complete);
                                        assert_eq!(attempt.http_dispatches, 0);
                                        assert!(matches!(
                                            attempt.status,
                                            NativeResponseStatus::PartialTerminal(
                                                NativeUnavailable::Failed
                                            )
                                        ));
                                    }
                                }
                                NativeEvidenceEvent::End => {
                                    lifecycle.ends += 1;
                                    observed.finish();
                                }
                            }
                        }
                        _ => {}
                    }
                }
                assert_eq!(
                    lifecycle.completed + lifecycle.failed,
                    1,
                    "one terminal event"
                );
                assert_eq!(lifecycle.retries, 0);
                if matches!(route, K1Route::CaptureActor) {
                    assert_eq!(lifecycle.ends, 1);
                    if result.result.is_err() {
                        assert_eq!(lifecycle.attempts, 1);
                    }
                    assert!(lease.is_finished());
                } else {
                    assert_eq!((lifecycle.attempts, lifecycle.ends), (0, 0));
                }
                result.result.map(|_| ())
            }
            K1Route::Banked | K1Route::Direct => {
                match client.conversation_stream_messages(request).await {
                    Ok((mut stream, _)) => {
                        let mut result = Ok(());
                        while let Some(event) = stream.next().await {
                            if let Err(error) = event {
                                result = Err(error);
                                break;
                            }
                        }
                        result
                    }
                    Err(error) => Err(error),
                }
            }
            K1Route::Collect => client.conversation_collect(request).await.map(|_| ()),
            K1Route::NonStreaming => client.conversation_messages(request).await.map(|_| ()),
        };
        (result, lifecycle)
    }

    fn k1_recontext(
        request: &mut ConversationRequest,
        change: impl FnOnce(&mut NativeHistoryCapture),
    ) {
        let native = request.native_history.as_ref().unwrap();
        let mut capture = native.context().capture().clone();
        change(&mut capture);
        request.native_history = Some(NativeHistoryRequest::new(
            NativeHistoryRequestContext::captured(
                NativeHistoryRequirement::Selected,
                capture,
                native.context().authority().clone(),
            ),
            native.plan().cloned(),
        ));
    }
    async fn k1_case(
        http: &K1Http,
        route: K1Route,
        label: &str,
        config: SamplerConfig,
        request: ConversationRequest,
        expected: Option<Vec<u8>>,
    ) {
        let before = http.bodies.lock().unwrap().len();
        let client = SamplingClient::new(config.clone()).unwrap();
        let (result, lifecycle) = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            k1_send(route, &client, config, request),
        )
        .await
        .expect("K1 request and owned events terminate");
        let bodies = http.bodies.lock().unwrap();
        if let Some(expected) = expected {
            assert!(result.is_ok(), "K1 positive {route:?}/{label}: {result:?}");
            assert_eq!(
                bodies.len(),
                before + 1,
                "K1 positive sends once {route:?}/{label}"
            );
            assert_eq!(
                bodies[before], expected,
                "K1 actual HTTP bytes {route:?}/{label}"
            );
            if matches!(route, K1Route::CaptureActor) {
                assert_eq!(lifecycle.dispatches, 1);
            }
        } else {
            assert_eq!(bodies.len(), before, "K1 forbidden HTTP {route:?}/{label}");
            assert!(matches!(&result, Err(SamplingError::RequestValidation(
                xai_grok_sampling_types::request_validation::RequestValidationError::NativeHistory { .. }
            ))), "K1 typed refusal {route:?}/{label}: {result:?}");
            let error = result.unwrap_err();
            assert!(!error.is_retryable());
            assert!(matches!(
                crate::classify_error(&error, 0, 3, crate::RATE_LIMIT_RETRY_THRESHOLD),
                crate::RetryDecision::Fatal(_)
            ));
            if label.starts_with("effective-Responses")
                || label.starts_with("effective-ChatCompletions")
            {
                assert!(matches!(
                    error,
                    SamplingError::RequestValidation(RequestValidationError::NativeHistory {
                        reason: NativePlanRefusal::StaleContext,
                    })
                ));
            }
            assert_eq!(lifecycle.dispatches, 0);
        }
        println!(
            "K1_CASE {route:?} {label} completed_http_delta={} terminal={} attempts={} ends={} dispatches={}",
            bodies.len() - before,
            lifecycle.completed + lifecycle.failed,
            lifecycle.attempts,
            lifecycle.ends,
            lifecycle.dispatches
        );
    }

    const I7YX_ALLOWED_ENV_NAMES: [&str; 22] = [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "LANG",
        "LC_ALL",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "DEVELOPER_DIR",
        "SDKROOT",
        "DYLD_LIBRARY_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
        "__CF_USER_TEXT_ENCODING",
        "CARGO_TARGET_DIR",
        "TMPDIR",
        "CARGO_BUILD_JOBS",
        "CARGO_INCREMENTAL",
        "RUST_MIN_STACK",
        "GROK_SHELL_BUNDLE_RG_PATH",
        "GROK_TOOLS_BUNDLE_RG_PATH",
        "CARGO_NET_OFFLINE",
    ];

    fn i7yx_present_parent_names() -> Vec<String> {
        let mut names = Vec::new();
        for name in I7YX_ALLOWED_ENV_NAMES {
            if std::env::var_os(name).is_some() {
                names.push(name.to_owned());
            }
        }
        names.sort_unstable();
        names
    }

    fn i7yx_expected_child_names(route: I7yxChildRoute, parent_names: &[String]) -> Vec<String> {
        let mut names = parent_names.to_vec();
        names.extend([
            "GROK_HOME".to_owned(),
            "GROK_TEST_I7YX_ENV_NAMES_CHILD".to_owned(),
        ]);
        match route {
            I7yxChildRoute::SamplerProbe => names.push("K2LG_SOURCE_PROBE".to_owned()),
            I7yxChildRoute::SamplerRun => {}
            I7yxChildRoute::K0
            | I7yxChildRoute::K1
            | I7yxChildRoute::PendingV
            | I7yxChildRoute::NativeN => panic!("I7YX sampler expected route rejected"),
        }
        names.sort_unstable();
        names
    }

    fn i7yx_assert_child_hygiene(route: I7yxChildRoute, stdout: &[u8], parent_names: &[String]) {
        let record = i7yx_read_child_names(stdout, route)
            .unwrap_or_else(|error| panic!("{}", i7yx_record_diagnostic(error, stdout)));
        println!(
            "\nI7YX_PARENT_NAMES {}",
            serde_json::json!({"route": route, "names": parent_names})
        );
        let payload = serde_json::to_string(&record).expect("I7YX validated names encoding");
        println!("I7YX_CHILD_NAMES {payload}");
        let expected = i7yx_expected_child_names(route, parent_names);
        assert_eq!(
            record.names, expected,
            "I7YX names equality route={route:?}"
        );
        assert!(record.detached, "I7YX detached predicate route={route:?}");
        println!(
            "I7YX_CHILD_CHECK {}",
            serde_json::json!({"route": route, "names_pass": true, "detached_pass": true})
        );
    }

    fn i7yx_sampler_child_command(
        route: I7yxChildRoute,
        binary: &std::path::Path,
        home: &std::path::Path,
    ) -> (std::process::Command, Vec<String>) {
        let mut command = std::process::Command::new(binary);
        command.env_clear();
        let parent_names = i7yx_present_parent_names();
        for name in I7YX_ALLOWED_ENV_NAMES {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let marker = match route {
            I7yxChildRoute::SamplerProbe => "SAMPLER_PROBE",
            I7yxChildRoute::SamplerRun => "SAMPLER_RUN",
            I7yxChildRoute::K0
            | I7yxChildRoute::K1
            | I7yxChildRoute::PendingV
            | I7yxChildRoute::NativeN => panic!("I7YX sampler constructor route rejected"),
        };
        command
            .env("GROK_HOME", home)
            .env("GROK_TEST_I7YX_ENV_NAMES_CHILD", marker);
        if route == I7yxChildRoute::SamplerProbe {
            command.env("K2LG_SOURCE_PROBE", "1");
        }
        (command, parent_names)
    }

    const I7YX_CHILD_NAMES_PREFIX: &[u8] = b"I7YX_CHILD_NAMES ";
    const I7YX_MAX_NAMES: usize = 256;
    const I7YX_MAX_NAME_BYTES: usize = 128;
    const I7YX_MAX_RECORD_BYTES: usize = 200_000;

    #[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
    #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
    enum I7yxChildRoute {
        K0,
        K1,
        PendingV,
        NativeN,
        SamplerProbe,
        SamplerRun,
    }

    #[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
    #[serde(deny_unknown_fields)]
    struct I7yxChildNames {
        route: I7yxChildRoute,
        names: Vec<String>,
        pid: u32,
        pgid: u32,
        detached: bool,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum I7yxRecordError {
        Bounds,
        Malformed,
        NamesOrder,
        ProcessFacts,
        Missing,
        Duplicate,
        Io(std::io::ErrorKind),
    }

    fn i7yx_validate_child_names(
        record: &I7yxChildNames,
    ) -> std::result::Result<(), I7yxRecordError> {
        if record.names.len() > I7YX_MAX_NAMES
            || record
                .names
                .iter()
                .any(|name| name.is_empty() || name.len() > I7YX_MAX_NAME_BYTES)
        {
            return Err(I7yxRecordError::Bounds);
        }
        if record.names.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(I7yxRecordError::NamesOrder);
        }
        if record.pid == 0 || record.detached != (record.pid == record.pgid) {
            return Err(I7yxRecordError::ProcessFacts);
        }
        Ok(())
    }

    fn i7yx_decode_child_names(
        payload: &[u8],
    ) -> std::result::Result<I7yxChildNames, I7yxRecordError> {
        if payload.len() > I7YX_MAX_RECORD_BYTES {
            return Err(I7yxRecordError::Bounds);
        }
        let record: I7yxChildNames =
            serde_json::from_slice(payload).map_err(|_| I7yxRecordError::Malformed)?;
        i7yx_validate_child_names(&record)?;
        Ok(record)
    }

    fn i7yx_read_child_names(
        stdout: &[u8],
        route: I7yxChildRoute,
    ) -> std::result::Result<I7yxChildNames, I7yxRecordError> {
        let mut matching = None;
        for line in stdout.split(|byte| *byte == b'\n') {
            if let Some(payload) = line.strip_prefix(I7YX_CHILD_NAMES_PREFIX) {
                let record = i7yx_decode_child_names(payload)?;
                if record.route == route {
                    if matching.is_some() {
                        return Err(I7yxRecordError::Duplicate);
                    }
                    matching = Some(record);
                }
            }
        }
        matching.ok_or(I7yxRecordError::Missing)
    }

    fn i7yx_record_diagnostic(error: I7yxRecordError, bytes: &[u8]) -> String {
        let count = bytes.len();
        let digest = native_content_digest(bytes);
        format!("I7YX record rejected: kind={error:?}; bytes={count}; sha256={digest}")
    }

    fn i7yx_output_diagnostic(route: I7yxChildRoute, output: &std::process::Output) -> String {
        let child_exit = output.status.code();
        #[cfg(unix)]
        let child_signal = {
            use std::os::unix::process::ExitStatusExt as _;
            output.status.signal()
        };
        #[cfg(not(unix))]
        let child_signal: Option<i32> = None;
        let stdout_bytes = output.stdout.len();
        let stderr_bytes = output.stderr.len();
        let stdout_sha256 = native_content_digest(&output.stdout);
        let stderr_sha256 = native_content_digest(&output.stderr);
        format!(
            "I7YX route={route:?}; child_exit={child_exit:?}; child_signal={child_signal:?}; stdout_bytes={stdout_bytes}; stdout_sha256={stdout_sha256}; stderr_bytes={stderr_bytes}; stderr_sha256={stderr_sha256}"
        )
    }

    struct I7yxUniqueProofValue(serde_json::Value);

    impl<'de> serde::Deserialize<'de> for I7yxUniqueProofValue {
        fn deserialize<D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> std::result::Result<Self, D::Error> {
            struct ProofVisitor;
            impl<'de> serde::de::Visitor<'de> for ProofVisitor {
                type Value = I7yxUniqueProofValue;
                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("proof JSON with unique object keys")
                }
                fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                    Ok(I7yxUniqueProofValue(serde_json::Value::Null))
                }
                fn visit_bool<E: serde::de::Error>(
                    self,
                    value: bool,
                ) -> std::result::Result<Self::Value, E> {
                    Ok(I7yxUniqueProofValue(serde_json::Value::Bool(value)))
                }
                fn visit_i64<E: serde::de::Error>(
                    self,
                    value: i64,
                ) -> std::result::Result<Self::Value, E> {
                    Ok(I7yxUniqueProofValue(serde_json::Value::Number(
                        value.into(),
                    )))
                }
                fn visit_u64<E: serde::de::Error>(
                    self,
                    value: u64,
                ) -> std::result::Result<Self::Value, E> {
                    Ok(I7yxUniqueProofValue(serde_json::Value::Number(
                        value.into(),
                    )))
                }
                fn visit_f64<E: serde::de::Error>(
                    self,
                    _: f64,
                ) -> std::result::Result<Self::Value, E> {
                    Err(E::custom("floating proof scalar rejected"))
                }
                fn visit_str<E: serde::de::Error>(
                    self,
                    value: &str,
                ) -> std::result::Result<Self::Value, E> {
                    Ok(I7yxUniqueProofValue(serde_json::Value::String(
                        value.to_owned(),
                    )))
                }
                fn visit_string<E: serde::de::Error>(
                    self,
                    value: String,
                ) -> std::result::Result<Self::Value, E> {
                    Ok(I7yxUniqueProofValue(serde_json::Value::String(value)))
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut sequence: A,
                ) -> std::result::Result<Self::Value, A::Error> {
                    let mut values = Vec::new();
                    while let Some(I7yxUniqueProofValue(value)) = sequence.next_element()? {
                        values.push(value);
                    }
                    Ok(I7yxUniqueProofValue(serde_json::Value::Array(values)))
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut object: A,
                ) -> std::result::Result<Self::Value, A::Error> {
                    let mut values = serde_json::Map::new();
                    while let Some((key, I7yxUniqueProofValue(value))) =
                        object.next_entry::<String, I7yxUniqueProofValue>()?
                    {
                        if values.insert(key, value).is_some() {
                            return Err(serde::de::Error::custom("duplicate proof key rejected"));
                        }
                    }
                    Ok(I7yxUniqueProofValue(serde_json::Value::Object(values)))
                }
            }
            deserializer.deserialize_any(ProofVisitor)
        }
    }

    fn i7yx_proof_digest(value: &serde_json::Value) -> bool {
        value.as_str().is_some_and(|digest| {
            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    }

    fn i7yx_proof_scalar(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::String(_) => {
                true
            }
            serde_json::Value::Number(number) => number.as_u64().is_some(),
            serde_json::Value::Array(values) => values.iter().all(i7yx_proof_scalar),
            serde_json::Value::Object(_) => false,
        }
    }

    fn i7yx_proof_object(value: &serde_json::Value, allowed: &[&str], required: &[&str]) -> bool {
        value.as_object().is_some_and(|object| {
            object.keys().all(|key| allowed.contains(&key.as_str()))
                && required.iter().all(|key| object.contains_key(*key))
        })
    }

    fn i7yx_proof_field_type(key: &str, value: &serde_json::Value) -> bool {
        match key {
            "route"
            | "case"
            | "producer"
            | "credit"
            | "window"
            | "status"
            | "time_bound"
            | "reason"
            | "row"
            | "api_backend"
            | "arm"
            | "closure"
            | "W_TE"
            | "observer"
            | "site"
            | "order"
            | "first_met"
            | "enqueue"
            | "later_failure"
            | "resident_after"
            | "repair"
            | "path"
            | "selected_shell_test" => value.as_str().is_some(),
            "input_in_history"
            | "input_in_custody"
            | "input_resident"
            | "input_transmitted"
            | "source_unchanged"
            | "controlled_test_stop"
            | "post_closure_credit"
            | "K2LG_kill"
            | "L16_credit"
            | "input_queued"
            | "turn_completion_credit"
            | "NativeAgentsEnabled"
            | "send_message_tool"
            | "plain_append_equivalent"
            | "repair_before"
            | "prune_after"
            | "session_turn_active"
            | "exchange_live_at_release"
            | "delivery_reported"
            | "constructed_defensive"
            | "identical_bytes"
            | "matched_control_equal_after_first_ordinary_push"
            | "bound_client_preparation"
            | "captured_headers_equal"
            | "credential_values_printed"
            | "bridge_source_matched"
            | "child_success" => value.as_bool().is_some(),
            "executions" | "ops_after_closure" | "ops" | "native_ops" | "control_ops" => value
                .as_array()
                .is_some_and(|values| values.iter().all(|value| value.as_str().is_some())),
            _ => value.as_u64().is_some(),
        }
    }

    fn i7yx_validate_proof_value(kind: &str, value: &serde_json::Value) -> bool {
        let (allowed, required): (&[&str], &[&str]) = match kind {
            "K2LG_BUILD" => (
                &["sampler", "validation", "fixture"],
                &["sampler", "validation", "fixture"],
            ),
            "K2LG_N_BUILD" => (
                &["session_setup", "interjection", "fixture"],
                &["session_setup", "interjection", "fixture"],
            ),
            "K2LG_ARM" | "K2LG_N_ARM" => (&["label", "passed", "assertion"], &["label", "passed"]),
            "K2LG_V" => (
                &[
                    "route",
                    "case",
                    "producer",
                    "builds",
                    "continuation_http",
                    "executions",
                    "body_digest",
                    "credit",
                    "http_delta",
                    "expected_digest",
                    "client_executions",
                    "window",
                    "status",
                    "time_bound",
                    "input_in_history",
                    "input_in_custody",
                    "input_resident",
                    "input_transmitted",
                    "source_unchanged",
                    "controlled_test_stop",
                    "post_closure_credit",
                    "K2LG_kill",
                    "L16_credit",
                    "input_queued",
                    "turn_completion_credit",
                    "reason",
                ],
                &["route"],
            ),
            "K2LG_V_SOURCE" => (
                &[
                    "case",
                    "source_unchanged",
                    "HTTP_B",
                    "native_usage",
                    "defensive_http_delta",
                ],
                &[
                    "case",
                    "source_unchanged",
                    "HTTP_B",
                    "native_usage",
                    "defensive_http_delta",
                ],
            ),
            "K2LG_V_TRANSPORT" => (
                &[
                    "route",
                    "case",
                    "bound_client_preparation",
                    "captured_headers_equal",
                    "credential_values_printed",
                ],
                &[
                    "route",
                    "case",
                    "bound_client_preparation",
                    "captured_headers_equal",
                    "credential_values_printed",
                ],
            ),
            "K2LG_P" => (
                &[
                    "producer",
                    "source_stamp",
                    "selected_shell_test",
                    "bridge_source_matched",
                    "child_success",
                ],
                &[
                    "producer",
                    "source_stamp",
                    "selected_shell_test",
                    "bridge_source_matched",
                    "child_success",
                ],
            ),
            "K2LG_N" => (
                &[
                    "producer",
                    "native_agents_enabled_for",
                    "NativeAgentsEnabled",
                    "send_message_tool",
                    "row",
                    "api_backend",
                    "call",
                    "status",
                    "resident",
                    "arm",
                    "closure",
                    "continuation_http",
                    "post_release_rounds",
                    "native_occurrences",
                    "per_session",
                    "W_TE",
                    "release_op_index",
                    "closure_appends",
                    "ops_after_closure",
                    "plain_append_equivalent",
                    "native_persists",
                    "repair_before",
                    "prune_after",
                    "submit_revisions",
                    "observer",
                    "captured_items",
                    "turn_appends",
                    "site",
                    "session_turn_active",
                    "exchange_live_at_release",
                    "released",
                    "order",
                    "persist_appends",
                    "first_met",
                    "enqueue",
                    "resident_after_failures",
                    "delivery_reported",
                    "accepted_prefix",
                    "later_failure",
                    "resident_after",
                    "constructed_defensive",
                    "http_attempts_for_round",
                    "identical_bytes",
                    "native_appends",
                    "matched_control_equal_after_first_ordinary_push",
                    "ops",
                    "repair",
                    "native_ops",
                    "control_ops",
                    "seeded_turns",
                    "cleared_before",
                    "cleared_after_native",
                    "cleared_after_next_prompt",
                    "path",
                ],
                &["producer"],
            ),
            _ => return false,
        };
        if !i7yx_proof_object(value, allowed, required) {
            return false;
        }
        let Some(object) = value.as_object() else {
            return false;
        };
        if kind == "K2LG_V" && !object.contains_key("case") {
            let gap_fields = [
                "route",
                "window",
                "status",
                "reason",
                "K2LG_kill",
                "L16_credit",
            ];
            if !i7yx_proof_object(value, &gap_fields, &gap_fields) {
                return false;
            }
        }
        if matches!(kind, "K2LG_BUILD" | "K2LG_N_BUILD") {
            return object.values().all(i7yx_proof_digest);
        }
        if matches!(kind, "K2LG_ARM" | "K2LG_N_ARM") {
            return object["label"].as_str().is_some()
                && match object["passed"].as_bool() {
                    Some(true) => !object.contains_key("assertion"),
                    Some(false) => object
                        .get("assertion")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|assertion| assertion.contains("K2LG boundary")),
                    None => false,
                };
        }
        object.iter().all(|(key, field)| match key.as_str() {
            "source_stamp" => {
                i7yx_proof_object(
                    field,
                    &["sampler", "validation", "fixture"],
                    &["sampler", "validation", "fixture"],
                ) && field
                    .as_object()
                    .is_some_and(|stamp| stamp.values().all(i7yx_proof_digest))
            }
            "body_digest" => field.is_null() || i7yx_proof_digest(field),
            "expected_digest" => i7yx_proof_digest(field),
            "native_usage" => field.as_array().is_some_and(|usage| {
                usage.iter().all(|entry| {
                    i7yx_proof_object(
                        entry,
                        &[
                            "request",
                            "response_occurrence",
                            "http_dispatches",
                            "outcome",
                        ],
                        &[
                            "request",
                            "response_occurrence",
                            "http_dispatches",
                            "outcome",
                        ],
                    ) && entry["request"].as_str().is_some()
                        && i7yx_proof_scalar(&entry["response_occurrence"])
                        && entry["http_dispatches"].as_u64().is_some()
                        && entry["outcome"].as_str().is_some()
                })
            }),
            "native_agents_enabled_for" => {
                i7yx_proof_object(
                    field,
                    &[
                        "subagents_enabled",
                        "subagent_depth",
                        "multi_agent_v2_feature",
                        "model_row",
                    ],
                    &[
                        "subagents_enabled",
                        "subagent_depth",
                        "multi_agent_v2_feature",
                        "model_row",
                    ],
                ) && field.as_object().is_some_and(|flags| {
                    flags.iter().all(|(name, flag)| {
                        if name == "subagent_depth" {
                            flag.as_u64().is_some()
                        } else {
                            flag.as_bool().is_some()
                        }
                    })
                })
            }
            "per_session" => {
                i7yx_proof_object(
                    field,
                    &[
                        "agent_wide_flag_after_sender_turn",
                        "receiver_prefix_resident",
                    ],
                    &[
                        "agent_wide_flag_after_sender_turn",
                        "receiver_prefix_resident",
                    ],
                ) && field
                    .as_object()
                    .is_some_and(|flags| flags.values().all(|flag| flag.as_bool().is_some()))
            }
            "submit_revisions" => field.as_array().is_some_and(|revisions| {
                revisions.iter().all(|revision| {
                    i7yx_proof_object(
                        revision,
                        &["history_revision", "persistence_ops"],
                        &["history_revision", "persistence_ops"],
                    ) && revision.as_object().is_some_and(|fields| {
                        fields.values().all(|number| number.as_u64().is_some())
                    })
                })
            }),
            _ => i7yx_proof_field_type(key, field),
        })
    }

    fn i7yx_forward_proof_records<W: std::io::Write>(
        stdout: &[u8],
        writer: &mut W,
    ) -> std::result::Result<(), I7yxRecordError> {
        for line in stdout.split_inclusive(|byte| *byte == b'\n') {
            if !line.starts_with(b"K2LG_") {
                continue;
            }
            if line.len() > 1_048_576 {
                return Err(I7yxRecordError::Bounds);
            }
            let split = line
                .iter()
                .position(|byte| *byte == b' ')
                .ok_or(I7yxRecordError::Malformed)?;
            let kind =
                std::str::from_utf8(&line[..split]).map_err(|_| I7yxRecordError::Malformed)?;
            let I7yxUniqueProofValue(value) = serde_json::from_slice(&line[split + 1..])
                .map_err(|_| I7yxRecordError::Malformed)?;
            if !i7yx_validate_proof_value(kind, &value) {
                return Err(I7yxRecordError::Malformed);
            }
            writer
                .write_all(line)
                .map_err(|error| I7yxRecordError::Io(error.kind()))?;
        }
        Ok(())
    }

    #[test]
    fn i7yx_names_parser_contract() {
        let record = I7yxChildNames {
            route: I7yxChildRoute::K0,
            names: vec!["HOME".into(), "PATH".into()],
            pid: 17,
            pgid: 17,
            detached: true,
        };
        let payload = serde_json::to_vec(&record).unwrap();
        let framed = [I7YX_CHILD_NAMES_PREFIX, payload.as_slice(), b"\n"].concat();
        assert_eq!(
            i7yx_read_child_names(&framed, I7yxChildRoute::K0),
            Ok(record.clone())
        );
        let bounded = I7yxChildNames {
            names: (0..256).map(|index| format!("N{index:03}")).collect(),
            ..record.clone()
        };
        assert_eq!(
            i7yx_decode_child_names(&serde_json::to_vec(&bounded).unwrap()),
            Ok(bounded)
        );
        let longest = I7yxChildNames {
            names: vec!["N".repeat(128)],
            ..record.clone()
        };
        assert_eq!(
            i7yx_decode_child_names(&serde_json::to_vec(&longest).unwrap()),
            Ok(longest)
        );
        let mut invalid = vec![b"{".to_vec()];
        for names in [
            vec!["PATH".into(), "HOME".into()],
            vec!["HOME".into(), "HOME".into()],
            vec!["N".repeat(129)],
            (0..257).map(|index| format!("N{index:03}")).collect(),
        ] {
            invalid.push(
                serde_json::to_vec(&I7yxChildNames {
                    names,
                    ..record.clone()
                })
                .unwrap(),
            );
        }
        let mut unknown_route = serde_json::to_value(&record).unwrap();
        unknown_route["route"] = serde_json::json!("UNKNOWN_ROUTE");
        invalid.push(serde_json::to_vec(&unknown_route).unwrap());
        let mut value_field = serde_json::to_value(&record).unwrap();
        value_field["value"] = serde_json::json!("i7yx-canned-token-v1");
        invalid.push(serde_json::to_vec(&value_field).unwrap());
        for input in invalid {
            let error = i7yx_decode_child_names(&input).expect_err("I7YX invalid record accepted");
            let diagnostic = i7yx_record_diagnostic(error, &input);
            assert!(
                !diagnostic.contains("i7yx-canned-token-v1"),
                "I7YX parser diagnostic exposed payload"
            );
            assert!(
                diagnostic.contains(&native_content_digest(&input)),
                "I7YX parser diagnostic missing digest"
            );
        }
        let duplicate = [framed.as_slice(), framed.as_slice()].concat();
        assert_eq!(
            i7yx_read_child_names(&duplicate, I7yxChildRoute::K0),
            Err(I7yxRecordError::Duplicate)
        );
        assert_eq!(
            i7yx_read_child_names(&framed, I7yxChildRoute::K1),
            Err(I7yxRecordError::Missing)
        );
    }

    #[cfg(unix)]
    #[test]
    fn i7yx_output_diagnostic_contract() {
        use std::os::unix::process::ExitStatusExt as _;
        let output = std::process::Output {
            status: std::process::ExitStatus::from_raw(101 << 8),
            stdout: b"i7yx-canned-fault-payload-v1".to_vec(),
            stderr: b"i7yx-canned-token-v1".to_vec(),
        };
        let diagnostic = i7yx_output_diagnostic(I7yxChildRoute::K0, &output);
        assert!(
            !diagnostic.contains("i7yx-canned-fault-payload-v1"),
            "I7YX status diagnostic exposed stdout"
        );
        assert!(
            !diagnostic.contains("i7yx-canned-token-v1"),
            "I7YX status diagnostic exposed stderr"
        );
        assert!(
            diagnostic.contains("child_exit=Some(101)"),
            "I7YX status diagnostic missing child exit"
        );
        assert!(
            diagnostic.contains(&native_content_digest(&output.stdout)),
            "I7YX status diagnostic missing stdout digest"
        );
        assert!(
            diagnostic.contains(&native_content_digest(&output.stderr)),
            "I7YX status diagnostic missing stderr digest"
        );
    }

    #[test]
    fn i7yx_proof_forwarding_preserves_original_bytes() {
        let digest = native_content_digest(b"I7YX unit proof");
        let stamp = format!(
            "K2LG_BUILD {{ \"sampler\": \"{digest}\", \"validation\": \"{digest}\", \"fixture\": \"{digest}\" }}\r\n"
        );
        let arm = b"K2LG_ARM {\"label\":\"unit\",\"passed\":true}\n";
        let final_arm = b"K2LG_ARM {\"label\":\"last\",\"passed\":true}";
        let input = [
            b"running 1 test\n".as_slice(),
            stamp.as_bytes(),
            arm,
            stamp.as_bytes(),
            final_arm,
        ]
        .concat();
        let expected = [stamp.as_bytes(), arm, stamp.as_bytes(), final_arm].concat();
        let mut forwarded = Vec::new();
        i7yx_forward_proof_records(&input, &mut forwarded).unwrap();
        assert_eq!(forwarded.len(), expected.len());
        assert_eq!(
            native_content_digest(&forwarded),
            native_content_digest(&expected)
        );
    }

    #[test]
    fn i7yx_proof_forwarding_rejects_unsafe_records() {
        for input in [
            b"K2LG_UNKNOWN {\"value\":\"i7yx-canned-token-v1\"}\n".as_slice(),
            b"K2LG_BUILD {broken}\n".as_slice(),
            b"K2LG_ARM {\"label\":\"unit\",\"passed\":true,\"value\":\"i7yx-canned-token-v1\"}\n"
                .as_slice(),
            b"K2LG_BUILD {\"sampler\":\"bad\",\"validation\":\"bad\",\"fixture\":\"bad\"}\n"
                .as_slice(),
        ] {
            let mut forwarded = Vec::new();
            let error = i7yx_forward_proof_records(input, &mut forwarded)
                .expect_err("I7YX invalid proof accepted");
            let diagnostic = i7yx_record_diagnostic(error, input);
            assert!(forwarded.is_empty(), "I7YX invalid proof was forwarded");
            assert!(
                !diagnostic.contains("i7yx-canned-token-v1"),
                "I7YX proof diagnostic exposed payload"
            );
            assert!(
                diagnostic.contains(&native_content_digest(input)),
                "I7YX proof diagnostic missing digest"
            );
        }
    }

    async fn k2lg_pending_shell_bridge() {
        const NAME: &str = "session::acp_session::native_messages_replay_tests::messages_replay_plan_checked_on_all_sends";
        let digest = native_content_digest;
        let expected = serde_json::json!({
            "sampler": digest(include_bytes!("client.rs")),
            "validation": digest(include_bytes!("../../xai-grok-sampling-types/src/request_validation.rs")),
            "fixture": digest(include_bytes!("../../xai-grok-shell/src/session/acp_session_tests/native_messages_replay_tests.rs")),
        });
        let directory = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let mut candidates: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.is_file()
                    && path
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("xai_grok_shell-")
                    && matches!(
                        path.extension().and_then(|extension| extension.to_str()),
                        None | Some("exe")
                    )
            })
            .collect();
        candidates.sort();
        let mut matching = None;
        for binary in candidates {
            let path = binary.clone();
            let home = tempfile::TempDir::new().unwrap();
            let (mut command, parent_names) =
                i7yx_sampler_child_command(I7yxChildRoute::SamplerProbe, &path, home.path());
            command
                .args(["--exact", NAME, "--nocapture"])
                .stdin(std::process::Stdio::null());
            xai_tty_utils::detach_std_command(&mut command);
            let output = tokio::task::spawn_blocking(move || {
                let _home = home;
                command.output()
            })
            .await
            .unwrap()
            .unwrap();
            if !output.status.success() {
                continue;
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            if stdout
                .lines()
                .filter_map(|line| line.strip_prefix("K2LG_BUILD "))
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .any(|stamp| stamp == expected)
            {
                i7yx_assert_child_hygiene(
                    I7yxChildRoute::SamplerProbe,
                    &output.stdout,
                    &parent_names,
                );
                matching = Some(binary);
                break;
            }
        }
        let binary = matching.expect("K2LG pending fixture requires the shell lib selector built on these exact sampler, validator, and fixture bytes");
        let (output, parent_names) = {
            let home = tempfile::TempDir::new().unwrap();
            let (mut command, parent_names) =
                i7yx_sampler_child_command(I7yxChildRoute::SamplerRun, &binary, home.path());
            command
                .args(["--exact", NAME, "--nocapture"])
                .stdin(std::process::Stdio::null());
            xai_tty_utils::detach_std_command(&mut command);
            let output = tokio::task::spawn_blocking(move || {
                let _home = home;
                command.output()
            })
            .await
            .unwrap()
            .unwrap();
            (output, parent_names)
        };
        i7yx_assert_child_hygiene(I7yxChildRoute::SamplerRun, &output.stdout, &parent_names);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut forwarded = Vec::new();
        i7yx_forward_proof_records(&output.stdout, &mut forwarded)
            .unwrap_or_else(|error| panic!("{}", i7yx_record_diagnostic(error, &output.stdout)));
        let text = std::str::from_utf8(&forwarded)
            .unwrap_or_else(|_| panic!("I7YX validated proof encoding rejected"));
        print!("{text}");
        println!(
            "K2LG_P {}",
            serde_json::json!({"producer":"real K2 shell handoff", "source_stamp":expected, "selected_shell_test":NAME, "bridge_source_matched":true, "child_success":output.status.success()})
        );
        assert!(
            output.status.success(),
            "K2LG boundary real pending producer failed in the source-matched shell fixture: {}",
            i7yx_output_diagnostic(I7yxChildRoute::SamplerRun, &output)
        );
        assert!(
            stdout.contains("running 1 test")
                && stdout.lines().any(|line| line.starts_with("K2LG_V ")),
            "K2LG boundary exact pending selection: {}",
            i7yx_output_diagnostic(I7yxChildRoute::SamplerRun, &output)
        );
    }
    #[tokio::test]
    async fn messages_k2lg_pending_checked_on_all_sends() {
        k2lg_pending_shell_bridge().await;
    }

    #[tokio::test]
    async fn messages_replay_plan_checked_on_all_sends() {
        use xai_grok_sampling_types::{ConversationItem as Item, ToolSpec};
        let http = K1Http::start().await;
        let client = SamplingClient::new(http.config.clone()).unwrap();
        let endpoint = format!("{}/messages", http.config.base_url);
        let mut missing = k1_prepare(
            &client,
            ConversationRequest::from_items(vec![Item::user("Missing proof control")]),
            &endpoint,
            true,
        );
        missing.native_history.as_mut().unwrap().invalidate_plan();
        k1_case(
            &http,
            K1Route::Banked,
            "deliberate-missing-plan-control",
            http.config.clone(),
            missing,
            None,
        )
        .await;
        for route in [
            K1Route::Banked,
            K1Route::Direct,
            K1Route::Collect,
            K1Route::NonStreaming,
            K1Route::Actor,
            K1Route::CaptureActor,
        ] {
            let streaming = !matches!(route, K1Route::NonStreaming);
            let ordinary = ConversationRequest::from_items(vec![Item::user("Find the account.")]).with_tools(vec![ToolSpec {
                name: "lookup".into(), description: Some("Offline lookup".into()),
                parameters: serde_json::json!({"type":"object","properties":{"query":{"type":"string"}}}),
                exposure: Default::default(),

                namespace: None,
            }]);
            let mut prepared = k1_prepare(&client, ordinary, &endpoint, streaming);
            if matches!(route, K1Route::Direct | K1Route::Collect) {
                prepared.encoded = None;
            }
            let expected = prepared
                .native_history
                .as_ref()
                .unwrap()
                .plan()
                .unwrap()
                .carrier()
                .bytes()
                .to_vec();
            k1_case(
                &http,
                route,
                "valid-completed-F",
                http.config.clone(),
                prepared.clone(),
                Some(expected),
            )
            .await;
            for label in [
                "stale-final-body",
                "missing-plan",
                "public-invalidation",
                "history",
                "tools",
                "schema",
                "model",
                "admission",
                "required-generation",
                "streaming-plan-for-nonstream",
            ] {
                let mut request = prepared.clone();
                match label {
                    "stale-final-body" => request.max_output_tokens = Some(4097),
                    "missing-plan" => request.native_history.as_mut().unwrap().invalidate_plan(),
                    "public-invalidation" => {
                        request.invalidate_encoded();
                        let native = request.native_history.as_ref().unwrap();
                        assert!(request.encoded.is_none());
                        assert!(native.plan().is_none());
                        assert_eq!(
                            native.context(),
                            prepared.native_history.as_ref().unwrap().context()
                        );
                    }
                    "history" => request.items.push(Item::user("Changed outgoing history")),
                    "tools" => request.tools.push(ToolSpec {
                        name: "new_tool".into(),
                        description: None,
                        parameters: serde_json::json!({"type":"object","properties":{}}),
                        exposure: Default::default(),

                        namespace: None,
                    }),
                    "schema" => {
                        request.tools[0].parameters = serde_json::json!({"type":"object","properties":{"changed":{"type":"number"}}})
                    }
                    "streaming-plan-for-nonstream" => {
                        if !matches!(route, K1Route::NonStreaming) {
                            continue;
                        }
                        request = k1_prepare(
                            &client,
                            ConversationRequest::from_items(vec![Item::user("Nonstream mode")]),
                            &endpoint,
                            true,
                        );
                    }
                    "model" => request.model = Some("changed-model".into()),
                    "admission" => request.search_admission = None,
                    "required-generation" => {
                        let native = request.native_history.as_ref().unwrap();
                        let plan = native
                            .plan()
                            .unwrap()
                            .clone()
                            .require_generation(5, 7, None);
                        request.native_history = Some(NativeHistoryRequest::new(
                            native.context().clone(),
                            Some(plan),
                        ));
                    }
                    _ => unreachable!(),
                }
                k1_case(&http, route, label, http.config.clone(), request, None).await;
            }
            for label in [
                "history-revision",
                "history-boundary",
                "lineage",
                "source-revision",
                "source-digest",
                "native-generation",
                "high-water",
                "projection-revision",
                "append-sequence",
                "binding-generation",
                "install-generation",
                "issued-request",
                "schema",
                "policy",
                "projection",
                "reader",
                "limits",
                "target-model",
                "target-row",
                "target-provider",
                "target-deployment",
                "target-revision",
                "target-principal",
                "target-endpoint",
                "target-backend",
                "target-dialect",
                "execution",
                "authority",
            ] {
                let mut request = prepared.clone();
                k1_recontext(&mut request, |capture| match label {
                    "history-revision" => capture.history_revision += 1,
                    "history-boundary" => capture.history.items += 1,
                    "lineage" => capture.lineage.id.push_str("-changed"),
                    "source-revision" => capture.lineage.source_revision += 1,
                    "source-digest" => capture.lineage.source_digest = "0".repeat(64),
                    "native-generation" => capture.native_generation += 1,
                    "high-water" => capture.high_water += 1,
                    "projection-revision" => capture.projection_revision += 1,
                    "append-sequence" => capture.strict_append_sequence += 1,
                    "binding-generation" => capture.binding_generation += 1,
                    "install-generation" => capture.install_generation += 1,
                    "issued-request" => capture.issued_request.push_str("-changed"),
                    "schema" => capture.versions.schema += 1,
                    "policy" => capture.versions.policy += 1,
                    "projection" => capture.versions.projection += 1,
                    "reader" => capture.versions.reader += 1,
                    "limits" => capture.versions.limits += 1,
                    "target-model" => capture.target.model.push_str("-changed"),
                    "target-row" => capture.target.row.push_str("-changed"),
                    "target-provider" => capture.target.provider.push_str("-changed"),
                    "target-deployment" => capture.target.deployment.push_str("-changed"),
                    "target-revision" => capture.target.deployment_revision.push_str("-changed"),
                    "target-principal" => capture.target.principal.push_str("-changed"),
                    "target-endpoint" => capture.target.endpoint.push_str("/changed"),
                    "target-backend" => capture.target.backend = ApiBackend::Responses,
                    "target-dialect" => {
                        capture.target.dialect = NativeReplayDialect::Responses(
                            xai_grok_sampling_types::ResponsesReplayDialect::Codex,
                        )
                    }
                    "execution" => capture.execution = NativeHistoryExecution::Client,
                    "authority" => {}
                    _ => unreachable!(),
                });
                if label == "authority" {
                    let native = request.native_history.as_ref().unwrap();
                    request.native_history = Some(NativeHistoryRequest::new(
                        NativeHistoryRequestContext::captured(
                            NativeHistoryRequirement::Selected,
                            native.context().capture().clone(),
                            NativeHistoryWriteAuthority::SwitchStore {
                                lineage: "k1-lineage".into(),
                                binding_generation: 17,
                            },
                        ),
                        native.plan().cloned(),
                    ));
                }
                k1_case(&http, route, label, http.config.clone(), request, None).await;
            }
            if matches!(
                route,
                K1Route::Banked | K1Route::Actor | K1Route::CaptureActor
            ) {
                // Keep both budgets legal so only the proof can reject the swap.
                let mut bounded = http.config.clone();
                super::wire_tests::bind_route(
                    &mut bounded,
                    xai_grok_sampling_types::WireCapabilities {
                        max_output_tokens: std::num::NonZeroU32::new(8192),
                        ..client.wire.clone()
                    },
                );
                let mut wrong = prepared.clone();
                wrong.max_output_tokens = Some(4098);
                let wrong_body = SamplingClient::new(bounded.clone())
                    .unwrap()
                    .encode_conversation_messages(&wrong)
                    .unwrap();
                let mut request = prepared.clone();
                request.encoded = Some(wrong_body);
                k1_case(
                    &http,
                    route,
                    "wrong-banked-body-intact-wrapper",
                    bounded,
                    request,
                    None,
                )
                .await;
            }
            let mut changed_endpoint = http.config.clone();
            changed_endpoint.base_url.push_str("/changed");
            k1_case(
                &http,
                route,
                "effective-endpoint",
                changed_endpoint,
                prepared.clone(),
                None,
            )
            .await;
            if matches!(
                route,
                K1Route::Actor | K1Route::CaptureActor | K1Route::Collect
            ) {
                for backend in [ApiBackend::Responses, ApiBackend::ChatCompletions] {
                    for proof_present in [true, false] {
                        let mut request = prepared.clone();
                        if !proof_present {
                            request.native_history.as_mut().unwrap().invalidate_plan();
                        }
                        let mut config = http.config.clone();
                        config.api_backend = backend.clone();
                        k1_case(
                            &http,
                            route,
                            &format!("effective-{backend:?}-plan-{proof_present}"),
                            config,
                            request,
                            None,
                        )
                        .await;
                    }
                }
            }
        }
        for route in [K1Route::Actor, K1Route::CaptureActor, K1Route::Collect] {
            for backend in [ApiBackend::Responses, ApiBackend::ChatCompletions] {
                for attachment in [false, true] {
                    let mut ordinary = ConversationRequest::from_items(vec![Item::user(
                        "Ordinary non-Messages control",
                    )]);
                    if attachment {
                        ordinary.native_history = Some(client.inactive_native_history());
                    }
                    let mut config = http.config.clone();
                    config.api_backend = backend.clone();
                    let ordinary_client = SamplingClient::new(config.clone()).unwrap();
                    let before = http.bodies.lock().unwrap().len();
                    let (result, lifecycle) = tokio::time::timeout(
                        std::time::Duration::from_secs(30),
                        k1_send(route, &ordinary_client, config, ordinary),
                    )
                    .await
                    .expect("ordinary actor/collect completes");
                    assert!(
                        result.is_ok(),
                        "ordinary {route:?}/{backend:?}/attachment={attachment}: {result:?}"
                    );
                    assert_eq!(http.bodies.lock().unwrap().len(), before + 1);
                    assert_eq!(lifecycle.retries, 0);
                    println!(
                        "K1_ORDINARY_CASE {route:?} {backend:?} attachment={attachment} http_delta=1"
                    );
                }
            }
        }
        http.server.abort();
        assert!(http.server.await.unwrap_err().is_cancelled());
    }

    use xai_grok_sampling_types as k0_types;

    fn k0_no_plan_requests() -> Vec<(&'static str, k0_types::ConversationRequest)> {
        use k0_types::{ConversationItem as Item, ConversationRequest, ToolSpec};
        use serde_json::json;

        let discovery = |raw| Item::Discovery {
            item: k0_types::conversation::tool_search::ToolSearchItem::from_wire(raw)
                .expect("valid discovery fixture"),
        };
        let server_call = || {
            discovery(json!({
                "type": "server_tool_use", "id": "srvtoolu_k0", "name": "tool_search_tool_regex",
                "input": {"query": "lookup account"}
            }))
        };
        let server_result = |references| {
            discovery(json!({
                "type": "tool_search_tool_result", "tool_use_id": "srvtoolu_k0",
                "content": {"type": "tool_search_tool_search_result", "tool_references": references}
            }))
        };
        let references = || {
            json!([
                {"type": "tool_reference", "tool_name": "lookup"},
                {"type": "tool_reference", "tool_name": "read_account"}
            ])
        };
        let responses_call = || {
            discovery(json!({
                "type": "tool_search_call", "id": "tsc_k0", "call_id": "call_k0",
                "status": "completed", "execution": "client",
                "arguments": {"query": "select:lookup,read_account", "limit": 2}
            }))
        };
        let responses_output = || {
            discovery(json!({
                "type": "tool_search_output", "id": "tso_k0", "call_id": "call_k0",
                "status": "completed", "execution": "client", "tools": [
                    {"type": "function", "name": "lookup", "description": "Lookup an account",
                     "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}},
                    {"type": "function", "name": "read_account", "description": "Read an account",
                     "parameters": {"type": "object", "properties": {"id": {"type": "string"}}}}
                ]
            }))
        };
        let mut ordinary_call = Item::assistant("checking the account");
        if let Item::Assistant(assistant) = &mut ordinary_call {
            assistant.tool_calls.push(k0_types::ToolCall {
                namespace: None,
                id: "client_k0".into(),
                name: "lookup".into(),
                arguments: "{\"query\":\"account\"}".into(),
            });
        }
        let shapes = vec![
            (
                "native-completed",
                vec![server_call(), server_result(references())],
            ),
            ("native-pending", vec![server_call()]),
            ("native-unpaired-result", vec![server_result(references())]),
            (
                "native-empty",
                vec![server_call(), server_result(json!([]))],
            ),
            (
                "native-error",
                vec![
                    server_call(),
                    discovery(json!({
                        "type": "tool_search_tool_result", "tool_use_id": "srvtoolu_k0",
                        "content": {"type": "tool_search_tool_result_error", "error_code": "too_many_requests"}
                    })),
                ],
            ),
            (
                "native-unbacked",
                vec![
                    server_call(),
                    server_result(json!([
                        {"type": "tool_reference", "tool_name": "departed_account"}
                    ])),
                ],
            ),
            (
                "native-split",
                vec![
                    server_call(),
                    ordinary_call.clone(),
                    Item::tool_result("client_k0", "account found"),
                    server_result(references()),
                ],
            ),
            (
                "native-pending-handoff",
                vec![
                    server_call(),
                    ordinary_call.clone(),
                    Item::tool_result("client_k0", "account found"),
                ],
            ),
            (
                "responses-only-completed",
                vec![responses_call(), responses_output()],
            ),
            ("responses-only-pending", vec![responses_call()]),
            ("responses-only-unpaired-output", vec![responses_output()]),
            (
                "responses-only-empty",
                vec![
                    responses_call(),
                    discovery(json!({
                        "type": "tool_search_output", "call_id": "call_k0", "status": "completed",
                        "execution": "client", "tools": []
                    })),
                ],
            ),
            (
                "responses-only-error",
                vec![
                    responses_call(),
                    discovery(json!({
                        "type": "tool_search_output", "call_id": "call_k0", "status": "error",
                        "execution": "client", "tools": [], "error": "search unavailable"
                    })),
                ],
            ),
            (
                "responses-only-split",
                vec![
                    responses_call(),
                    ordinary_call.clone(),
                    Item::tool_result("client_k0", "account found"),
                    responses_output(),
                ],
            ),
            (
                "mixed-families",
                vec![
                    server_call(),
                    server_result(references()),
                    Item::assistant("search again"),
                    responses_call(),
                    responses_output(),
                ],
            ),
            (
                "no-discovery",
                vec![
                    ordinary_call,
                    Item::tool_result("client_k0", "account found"),
                ],
            ),
        ];
        shapes.into_iter().map(|(name, middle)| {
            let mut items = vec![Item::system("Use the account tools."), Item::user("Find my account.")];
            items.extend(middle);
            items.push(Item::user("Continue with the account."));
            let tools = ["search_tool", "tool_search_tool_regex", "lookup", "read_account"]
                .into_iter().map(|name| ToolSpec {
                    name: name.into(), description: Some(format!("{name} description")),
                    parameters: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
                    exposure: k0_types::ToolExposure::default(),

                    namespace: None,
                }).collect();
            let mut request = ConversationRequest::from_items(items).with_tools(tools);
            // These frozen bytes are for the explicitly hosted legacy dialect.
            request.tool_search = k0_types::ToolSearchMode::Server;
            request.cache_ttl = Some("1h".into());
            request.tool_cache_breakpoint = Some(k0_types::ToolCacheBreakpoint::Last);
            (name, request)
        }).collect()
    }

    async fn k0_pin_carrier_observations() -> Vec<(&'static str, [String; 3])> {
        let (body_tx, mut body_rx) = tokio::sync::mpsc::channel::<Bytes>(1);
        let app = Router::new().route(
            "/v1/messages",
            post(move |body: Bytes| {
                let body_tx = body_tx.clone();
                async move {
                    body_tx
                        .send(body)
                        .await
                        .expect("capture receiver remains open");
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(
                            "data: {\"type\":\"message_stop\"}\n\n",
                        ))
                        .unwrap()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = SamplingClient::new(SamplerConfig {
            base_url: format!("http://{addr}/v1"),
            api_backend: ApiBackend::Messages,
            model: "k0-messages".into(),
            max_completion_tokens: Some(4096),
            temperature: Some(0.25),
            top_p: Some(0.75),
            max_retries: Some(0),
            ..minimal_config()
        })
        .unwrap();
        let mut observed = Vec::new();
        for (name, request) in k0_no_plan_requests() {
            let encoded = client
                .encode_conversation_messages(&request)
                .unwrap_or_else(|error| {
                    panic!("no-plan existing history must encode for {name}: {error}")
                });
            let mut banked_request = request.clone();
            banked_request.encoded = Some(encoded.clone());
            let mut submitted = Vec::new();
            for send_request in [banked_request, request] {
                let (mut stream, _) = client
                    .conversation_stream_messages(send_request)
                    .await
                    .unwrap_or_else(|error| {
                        panic!("no-plan existing history must send for {name}: {error}")
                    });
                while let Some(event) = stream.next().await {
                    event.expect("scripted Messages stream decodes");
                }
                let bytes =
                    tokio::time::timeout(std::time::Duration::from_secs(10), body_rx.recv())
                        .await
                        .expect("submission reaches controlled transport")
                        .expect("body captured");
                assert_eq!(
                    bytes.as_ref(),
                    encoded.as_bytes(),
                    "carrier/direct parity for {name}"
                );
                submitted.push(String::from_utf8(bytes.to_vec()).unwrap());
            }
            observed.push((
                name,
                [
                    String::from_utf8(encoded.as_bytes().to_vec()).unwrap(),
                    submitted.remove(0),
                    submitted.remove(0),
                ],
            ));
        }
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        observed
    }

    #[tokio::test]
    async fn messages_no_plan_preserves_pin_carrier() {
        let observed = k0_pin_carrier_observations().await;
        // Frozen from bb3a3f50 production before any counterfactual.
        let expected = [
            (
                "native-completed",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"tool_use","id":"srvtoolu_k0","name":"tool_search_tool_regex","input":{"query":"lookup account"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"srvtoolu_k0","content":[{"type":"tool_reference","tool_name":"lookup"},{"type":"tool_reference","tool_name":"read_account"}]},{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "native-pending",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account."}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "native-unpaired-result",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 2 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "native-empty",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "native-error",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "native-unbacked",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 1 tool"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "native-split",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account."}]},{"role":"assistant","content":[{"type":"text","text":"checking the account"},{"type":"tool_use","id":"client_k0","name":"lookup","input":{"query":"account"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"client_k0","content":"account found","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 2 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "native-pending-handoff",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"checking the account"},{"type":"tool_use","id":"client_k0","name":"lookup","input":{"query":"account"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"client_k0","content":"account found"},{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "responses-only-completed",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"tool_use","id":"call_k0","name":"search_tool","input":{"query":"select:lookup,read_account","limit":2}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_k0","content":[{"type":"tool_reference","tool_name":"lookup"},{"type":"tool_reference","tool_name":"read_account"}]},{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "responses-only-pending",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account."}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "responses-only-unpaired-output",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 2 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "responses-only-empty",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "responses-only-error",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 0 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "responses-only-split",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account."}]},{"role":"assistant","content":[{"type":"text","text":"checking the account"},{"type":"tool_use","id":"client_k0","name":"lookup","input":{"query":"account"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"client_k0","content":"account found","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"[tool_search results] 2 tools"}]},{"role":"user","content":[{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "mixed-families",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account."}]},{"role":"assistant","content":[{"type":"tool_use","id":"srvtoolu_k0","name":"tool_search_tool_regex","input":{"query":"lookup account"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"srvtoolu_k0","content":[{"type":"tool_reference","tool_name":"lookup"},{"type":"tool_reference","tool_name":"read_account"}],"cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"search again"},{"type":"tool_use","id":"call_k0","name":"search_tool","input":{"query":"select:lookup,read_account","limit":2}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_k0","content":[{"type":"tool_reference","tool_name":"lookup"},{"type":"tool_reference","tool_name":"read_account"}]},{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
            (
                "no-discovery",
                r###"{"model":"k0-messages","messages":[{"role":"user","content":[{"type":"text","text":"Find my account.","cache_control":{"type":"ephemeral"}}]},{"role":"assistant","content":[{"type":"text","text":"checking the account"},{"type":"tool_use","id":"client_k0","name":"lookup","input":{"query":"account"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"client_k0","content":"account found"},{"type":"text","text":"Continue with the account.","cache_control":{"type":"ephemeral"}}]}],"max_tokens":4096,"system":[{"type":"text","text":"Use the account tools.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"search_tool","description":"search_tool description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"tool_search_tool_regex","description":"tool_search_tool_regex description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"lookup","description":"lookup description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}}},{"name":"read_account","description":"read_account description","input_schema":{"type":"object","properties":{"query":{"type":"string"}}},"cache_control":{"type":"ephemeral"}}],"temperature":0.25,"top_p":0.75,"stream":true}"###,
            ),
        ];
        assert_eq!(observed.len(), expected.len());
        for ((name, routes), (expected_name, expected_body)) in observed.iter().zip(expected) {
            assert_eq!(*name, expected_name);
            for body in routes {
                assert_eq!(body, expected_body, "K0 P parent encoded parity: {name}");
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(body).unwrap(),
                    serde_json::from_str::<serde_json::Value>(expected_body).unwrap()
                );
            }
        }
    }

    fn nth<T>(xs: &[T], i: usize) -> &T {
        let Some(x) = xs.get(i) else {
            panic!("expected item {i}, got {} items", xs.len());
        };
        x
    }
    #[cfg(test)]
    mod raw_input_replay_tests {
        include!("client_raw_input_replay_tests.rs");
    }

    #[cfg(test)]
    mod generate_content_tests {
        include!("client_generate_content_tests.rs");
    }

    use serial_test::serial;

    use super::*;
    use axum::{Router, body::Bytes, routing::post};
    use indexmap::IndexMap;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use xai_grok_sampling_types::ApiErrorCode;
    use xai_grok_sampling_types::types::ChatRequestMessage;

    #[tokio::test]
    #[serial]
    async fn default_x_grok_headers_omit_empty_values_on_both_wires() {
        let _ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let observations = v3n5_capture_cases(Some(V3n5Group::Defaults)).await;
        assert_eq!(observations.len(), 24);
        v3n5_assert_candidate_headers(&observations);
    }

    #[tokio::test]
    #[serial]
    async fn injected_x_grok_headers_are_withheld_on_loopback() {
        let _ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let observations = v3n5_capture_cases(Some(V3n5Group::Injected)).await;
        assert_eq!(observations.len(), 3);
        for observed in &observations {
            let values: Vec<_> = observed.received[0]
                .headers
                .get_all("x-grok-sibling")
                .iter()
                .map(|value| value.to_str().expect("synthetic ASCII header"))
                .collect();
            assert!(
                values.is_empty(),
                "loopback received a private header: {}",
                observed.name
            );
        }
        v3n5_assert_candidate_headers(&observations);
    }

    #[tokio::test]
    #[serial]
    async fn default_identity_and_auth_headers_preserve_nonempty_values() {
        let _ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let observations = v3n5_capture_cases(Some(V3n5Group::Identity)).await;
        assert_eq!(observations.len(), 9);
        for observed in &observations {
            if observed.name.ends_with("/identifier-empty") {
                assert!(
                    !observed.received[0]
                        .headers
                        .contains_key("x-grok-client-identifier"),
                    "V3N5_OMISSION_IDENTIFIER: {}",
                    observed.name
                );
            }
        }
        v3n5_assert_candidate_headers(&observations);
    }

    fn v3n5_assert_candidate_headers(observations: &[V3n5Observed]) {
        use std::io::Write;
        v3n5_assert_parent_preservation(observations);
        let mut failures = Vec::new();
        for observed in observations {
            let mut mismatches = Vec::new();
            if observed.expected_completion == V3n5Completion::Success {
                let received = &observed.received[0];
                let (body, index) = v3n5_parent_indexes(&observed.name);
                let expected = v3n5_loopback_headers(body, index);
                let actual = v3n5_fixed_headers(&received.headers);
                for name in received.headers.keys() {
                    if name.as_str().starts_with("x-grok-") {
                        mismatches.push(serde_json::json!({"header":name.as_str(),"reason":"private metadata on loopback"}));
                    }
                }
                let names: std::collections::BTreeSet<_> =
                    expected.keys().chain(actual.keys()).collect();
                for name in names {
                    let wanted = expected.get(name).cloned().unwrap_or_default();
                    let values: Vec<_> = received
                        .headers
                        .get_all(name.as_str())
                        .iter()
                        .map(|value| {
                            String::from_utf8(value.as_bytes().to_vec())
                                .expect("synthetic ASCII header")
                        })
                        .collect();
                    let present = received.headers.contains_key(name.as_str());
                    if values != wanted || (wanted.is_empty() && present) {
                        mismatches.push(serde_json::json!({"header":name,"expected":wanted,"received":values,"present":present}));
                    }
                }
            }
            writeln!(
                std::io::stdout().lock(),
                "V3N5_ORACLE {}",
                serde_json::json!({
                    "case":observed.name,"violations":mismatches,"passed":mismatches.is_empty()
                })
            )
            .expect("write receiver verdict");
            if !mismatches.is_empty() {
                failures.push((observed.name.clone(), mismatches));
            }
        }
        assert!(failures.is_empty(), "V3N5_OMISSION: {failures:?}");
    }

    #[tokio::test]
    #[serial]
    async fn request_headers_omit_absent_ids_on_all_send_paths() {
        let _ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let observations = v3n5_capture_cases(Some(V3n5Group::Absent)).await;
        assert_eq!(observations.len(), 10);
        v3n5_assert_candidate_headers(&observations);
    }

    #[tokio::test]
    #[serial]
    async fn request_headers_omit_explicit_empty_values_on_all_send_paths() {
        let _ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let observations = v3n5_capture_cases(Some(V3n5Group::ExplicitEmpty)).await;
        assert_eq!(observations.len(), 9);
        v3n5_assert_candidate_headers(&observations);
    }

    #[tokio::test]
    #[serial]
    async fn empty_model_override_is_omitted_without_rewriting_the_body() {
        let _ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let observations = v3n5_capture_cases(Some(V3n5Group::EmptyModel)).await;
        assert_eq!(observations.len(), 12);
        v3n5_assert_candidate_headers(&observations);
    }

    #[tokio::test]
    #[serial]
    async fn request_headers_preserve_nonempty_values_and_wire_bodies() {
        let _ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let observations = v3n5_capture_cases(Some(V3n5Group::Preserve)).await;
        assert_eq!(observations.len(), 63);
        v3n5_assert_candidate_headers(&observations);
    }

    #[tokio::test]
    #[serial]
    async fn auxiliary_collect_omits_absent_ids_on_responses_and_messages() {
        let _ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let observations = v3n5_capture_cases(Some(V3n5Group::Auxiliary)).await;
        assert_eq!(observations.len(), 3);
        v3n5_assert_candidate_headers(&observations);
    }

    // Frozen from passive egress on 2fcd97294a23, updated in Wave 1 for dark-delegation
    // and compaction `<multi_agent_mode>` suppression (v3n5_lookup has no delegation tools).
    const V3N5_PARENT_BODIES: &[&str] = &[
        r####"{"model":"gpt-5.6-sol","messages":[{"role":"system","content":"v3n5 fixed system"},{"role":"user","content":"v3n5 fixed user history"}],"max_tokens":128,"tools":[{"type":"function","function":{"name":"v3n5_lookup","description":"Fixed local test tool","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false}}}]}"####,
        r####"{"model":"","messages":[{"role":"system","content":"v3n5 fixed system"},{"role":"user","content":"v3n5 fixed user history"}],"max_tokens":128,"tools":[{"type":"function","function":{"name":"v3n5_lookup","description":"Fixed local test tool","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false}}}]}"####,
        r####"{"model":"gpt-5.6-sol","messages":[{"role":"system","content":"v3n5 fixed system"},{"role":"user","content":"v3n5 fixed user history"}],"max_tokens":128,"tools":[{"type":"function","function":{"name":"v3n5_lookup","description":"Fixed local test tool","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false}}}],"stream":true,"stream_options":{"include_usage":true}}"####,
        r####"{"model":"","messages":[{"role":"system","content":"v3n5 fixed system"},{"role":"user","content":"v3n5 fixed user history"}],"max_tokens":128,"tools":[{"type":"function","function":{"name":"v3n5_lookup","description":"Fixed local test tool","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false}}}],"stream":true,"stream_options":{"include_usage":true}}"####,
        r####"{"include":["reasoning.encrypted_content","no_inline_citations"],"input":[{"type":"message","role":"system","content":"v3n5 fixed system"},{"type":"message","role":"user","content":"v3n5 fixed user history"}],"max_output_tokens":128,"model":"gpt-5.6-sol","reasoning":{"summary":"concise"},"store":false,"tools":[{"type":"function","name":"v3n5_lookup","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false},"description":"Fixed local test tool"}]}"####,
        r####"{"include":["reasoning.encrypted_content","no_inline_citations"],"input":[{"type":"message","role":"system","content":"v3n5 fixed system"},{"type":"message","role":"user","content":"v3n5 fixed user history"}],"max_output_tokens":128,"model":"gpt-5.6-sol","prompt_cache_key":"","reasoning":{"summary":"concise"},"store":false,"tools":[{"type":"function","name":"v3n5_lookup","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false},"description":"Fixed local test tool"}]}"####,
        r####"{"include":["reasoning.encrypted_content","no_inline_citations"],"input":[{"type":"message","role":"system","content":"v3n5 fixed system"},{"type":"message","role":"user","content":"v3n5 fixed user history"}],"max_output_tokens":128,"model":"gpt-5.6-sol","prompt_cache_key":"v3n5-conv","reasoning":{"summary":"concise"},"store":false,"tools":[{"type":"function","name":"v3n5_lookup","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false},"description":"Fixed local test tool"}]}"####,
        r####"{"include":["reasoning.encrypted_content","no_inline_citations"],"input":[{"type":"message","role":"system","content":"v3n5 fixed system"},{"type":"message","role":"user","content":"v3n5 fixed user history"}],"max_output_tokens":128,"model":"","reasoning":{"summary":"concise"},"store":false,"tools":[{"type":"function","name":"v3n5_lookup","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false},"description":"Fixed local test tool"}]}"####,
        r####"{"include":["reasoning.encrypted_content","no_inline_citations"],"input":[{"type":"message","role":"system","content":"v3n5 fixed system"},{"type":"message","role":"user","content":"v3n5 fixed user history"}],"max_output_tokens":128,"model":"gpt-5.6-sol","reasoning":{"summary":"concise"},"store":false,"stream":true,"tools":[{"type":"function","name":"v3n5_lookup","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false},"description":"Fixed local test tool"}]}"####,
        r####"{"include":["reasoning.encrypted_content","no_inline_citations"],"input":[{"type":"message","role":"system","content":"v3n5 fixed system"},{"type":"message","role":"user","content":"v3n5 fixed user history"}],"max_output_tokens":128,"model":"gpt-5.6-sol","prompt_cache_key":"","reasoning":{"summary":"concise"},"store":false,"stream":true,"tools":[{"type":"function","name":"v3n5_lookup","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false},"description":"Fixed local test tool"}]}"####,
        r####"{"include":["reasoning.encrypted_content","no_inline_citations"],"input":[{"type":"message","role":"system","content":"v3n5 fixed system"},{"type":"message","role":"user","content":"v3n5 fixed user history"}],"max_output_tokens":128,"model":"gpt-5.6-sol","prompt_cache_key":"v3n5-conv","reasoning":{"summary":"concise"},"store":false,"stream":true,"tools":[{"type":"function","name":"v3n5_lookup","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false},"description":"Fixed local test tool"}]}"####,
        r####"{"include":["reasoning.encrypted_content","no_inline_citations"],"input":[{"type":"message","role":"system","content":"v3n5 fixed system"},{"type":"message","role":"user","content":"v3n5 fixed user history"}],"max_output_tokens":128,"model":"","reasoning":{"summary":"concise"},"store":false,"stream":true,"tools":[{"type":"function","name":"v3n5_lookup","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false},"description":"Fixed local test tool"}]}"####,
        r####"{"include":["reasoning.encrypted_content"],"input":[{"type":"message","role":"user","content":"v3n5 fixed user history"},{"type":"compaction_trigger"}],"instructions":"v3n5 fixed compaction instructions","max_output_tokens":20000,"model":"gpt-5.6-sol","parallel_tool_calls":true,"prompt_cache_key":"v3n5-cache-affinity","reasoning":{"summary":"concise"},"store":false,"stream":true,"tools":[{"type":"function","name":"v3n5_lookup","parameters":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false},"description":"Fixed local test tool"}],"tool_choice":"auto"}"####,
        r####"{"model":"claude-opus-5","messages":[{"role":"user","content":[{"type":"text","text":"v3n5 fixed user history","cache_control":{"type":"ephemeral"}}]}],"max_tokens":128,"system":[{"type":"text","text":"v3n5 fixed system","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"v3n5_lookup","description":"Fixed local test tool","input_schema":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false}}],"metadata":{"user_id":"v3n5-metadata-user"}}"####,
        r####"{"model":"claude-opus-5","messages":[{"role":"user","content":[{"type":"text","text":"v3n5 fixed user history","cache_control":{"type":"ephemeral"}}]}],"max_tokens":128,"system":[{"type":"text","text":"v3n5 fixed system","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"v3n5_lookup","description":"Fixed local test tool","input_schema":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false}}],"stream":true,"metadata":{"user_id":"v3n5-metadata-user"}}"####,
    ];

    const V3N5_PARENT_HEADERS: &[&str] = &[
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":[""],"x-grok-transient-retry":[""],"x-grok-turn-idx":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":[""],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv",""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv","v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["362"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":[""],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["427"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["427"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":[""],"x-grok-transient-retry":[""],"x-grok-turn-idx":[""]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["427"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["427"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["427"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["427"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":[""],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["427"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["427"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv",""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["427"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv","v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["416"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":[""],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["510"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["532"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":[""],"x-grok-transient-retry":[""],"x-grok-turn-idx":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["532"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":[""],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["510"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv",""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv","v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["499"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":[""],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["524"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["546"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":[""],"x-grok-transient-retry":[""],"x-grok-turn-idx":[""]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["555"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["546"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["555"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["555"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":[""],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["555"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["524"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv",""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["555"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv","v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["513"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":[""],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["610"],"content-type":["application/json"],"x-codex-beta-features":["remote_compaction_v2"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["610"],"content-type":["application/json"],"x-codex-beta-features":["remote_compaction_v2"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":[""],"x-grok-transient-retry":[""],"x-grok-turn-idx":[""]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["610"],"content-type":["application/json"],"x-codex-beta-features":["remote_compaction_v2"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["610"],"content-type":["application/json"],"x-codex-beta-features":["remote_compaction_v2"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["610"],"content-type":["application/json"],"x-codex-beta-features":["remote_compaction_v2"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["610"],"content-type":["application/json"],"x-codex-beta-features":["remote_compaction_v2"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":[""],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["610"],"content-type":["application/json"],"x-codex-beta-features":["remote_compaction_v2"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["610"],"content-type":["application/json"],"x-codex-beta-features":["remote_compaction_v2"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv",""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["610"],"content-type":["application/json"],"x-codex-beta-features":["remote_compaction_v2"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv","v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":[""],"x-grok-session-id":[""],"x-grok-transient-retry":[""],"x-grok-turn-idx":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":[""],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":[""],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv",""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv","v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":[""],"x-grok-session-id":[""],"x-grok-transient-retry":[""],"x-grok-turn-idx":[""]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":[""],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":[""],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv",""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv","v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["520"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["520"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":[""],"x-grok-session-id":[""],"x-grok-transient-retry":[""],"x-grok-turn-idx":[""]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["520"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["520"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["520"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":[""],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["520"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":[""],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["520"],"content-type":["application/json"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["520"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv",""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["520"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv","v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"content-length":["520"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":[""],"x-grok-session-id":[""]}"####,
        r####"{"accept":["text/event-stream"],"content-length":["520"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":[""],"x-grok-session-id":[""],"x-grok-transient-retry":[""],"x-grok-turn-idx":[""]}"####,
        r####"{"accept":["text/event-stream"],"content-length":["520"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"content-length":["520"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"content-length":["520"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":[""],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"content-length":["520"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":[""],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"content-length":["520"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"content-length":["520"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv",""],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"content-length":["520"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-configured-conv","v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["text/event-stream"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["610"],"content-type":["application/json"],"x-codex-beta-features":["remote_compaction_v2"],"x-grok-agent-id":[""],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":[""],"x-grok-session-id":["v3n5-session"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-client-version":[""],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":[""],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-group-id":[""],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["","v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["","v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-mixed-empty":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["","v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"traceparent":["00-11111111111111111111111111111111-2222222222222222-01"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-empty-only":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-sibling":["first","","second"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"],"x-v3n5-control":["injected-control"],"x-v3n5-empty-control":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"traceparent":["00-11111111111111111111111111111111-2222222222222222-01"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["v3n5-identifier"],"x-grok-client-version":["v3n5-version"],"x-grok-conv-group-id":["v3n5-group"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-configured-deployment","v3n5-request-deployment"],"x-grok-extra":["v3n5-extra"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-configured-user","v3n5-request-user"],"x-v3n5-control":["configured-control","injected-control"],"x-v3n5-empty-control":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"traceparent":["00-11111111111111111111111111111111-2222222222222222-01"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-client-version":["v3n5-version"],"x-grok-conv-group-id":["v3n5-group"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-configured-deployment","v3n5-request-deployment"],"x-grok-extra":["v3n5-extra"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-configured-user","v3n5-request-user"],"x-v3n5-control":["configured-control","injected-control"],"x-v3n5-empty-control":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["541"],"content-type":["application/json"],"traceparent":["00-11111111111111111111111111111111-2222222222222222-01"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":[""],"x-grok-client-version":["v3n5-version"],"x-grok-conv-group-id":["v3n5-group"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-configured-deployment","v3n5-request-deployment"],"x-grok-extra":["v3n5-extra"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-configured-user","v3n5-request-user"],"x-v3n5-control":["configured-control","injected-control"],"x-v3n5-empty-control":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-client-version":[""],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":[""],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-group-id":[""],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["","v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["","v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-mixed-empty":[""],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["","v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"traceparent":["00-11111111111111111111111111111111-2222222222222222-01"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-empty-only":[""],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-sibling":["first","","second"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"],"x-v3n5-control":["injected-control"],"x-v3n5-empty-control":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"traceparent":["00-11111111111111111111111111111111-2222222222222222-01"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["v3n5-identifier"],"x-grok-client-version":["v3n5-version"],"x-grok-conv-group-id":["v3n5-group"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-configured-deployment","v3n5-request-deployment"],"x-grok-extra":["v3n5-extra"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-configured-user","v3n5-request-user"],"x-v3n5-control":["configured-control","injected-control"],"x-v3n5-empty-control":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"traceparent":["00-11111111111111111111111111111111-2222222222222222-01"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-client-version":["v3n5-version"],"x-grok-conv-group-id":["v3n5-group"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-configured-deployment","v3n5-request-deployment"],"x-grok-extra":["v3n5-extra"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-configured-user","v3n5-request-user"],"x-v3n5-control":["configured-control","injected-control"],"x-v3n5-empty-control":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["506"],"content-type":["application/json"],"traceparent":["00-11111111111111111111111111111111-2222222222222222-01"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":[""],"x-grok-client-version":["v3n5-version"],"x-grok-conv-group-id":["v3n5-group"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-configured-deployment","v3n5-request-deployment"],"x-grok-extra":["v3n5-extra"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-configured-user","v3n5-request-user"],"x-v3n5-control":["configured-control","injected-control"],"x-v3n5-empty-control":[""]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-client-version":[""],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":[""],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-group-id":[""],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["","v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["","v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-mixed-empty":[""],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["","v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"traceparent":["00-11111111111111111111111111111111-2222222222222222-01"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-empty-only":[""],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-sibling":["first","","second"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"],"x-v3n5-control":["injected-control"],"x-v3n5-empty-control":[""]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"traceparent":["00-11111111111111111111111111111111-2222222222222222-01"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["v3n5-identifier"],"x-grok-client-version":["v3n5-version"],"x-grok-conv-group-id":["v3n5-group"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-configured-deployment","v3n5-request-deployment"],"x-grok-extra":["v3n5-extra"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-configured-user","v3n5-request-user"],"x-v3n5-control":["configured-control","injected-control"],"x-v3n5-empty-control":[""]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"traceparent":["00-11111111111111111111111111111111-2222222222222222-01"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-client-version":["v3n5-version"],"x-grok-conv-group-id":["v3n5-group"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-configured-deployment","v3n5-request-deployment"],"x-grok-extra":["v3n5-extra"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-configured-user","v3n5-request-user"],"x-v3n5-control":["configured-control","injected-control"],"x-v3n5-empty-control":[""]}"####,
        r####"{"accept":["*/*"],"content-length":["506"],"content-type":["application/json"],"traceparent":["00-11111111111111111111111111111111-2222222222222222-01"],"x-api-key":["v3n5-synthetic-credential"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":[""],"x-grok-client-version":["v3n5-version"],"x-grok-conv-group-id":["v3n5-group"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-configured-deployment","v3n5-request-deployment"],"x-grok-extra":["v3n5-extra"],"x-grok-model-override":["claude-opus-5"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-configured-user","v3n5-request-user"],"x-v3n5-control":["configured-control","injected-control"],"x-v3n5-empty-control":[""]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-client-version":[""],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":[""],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-group-id":[""],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["","v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["","v3n5-request-user"]}"####,
        r####"{"accept":["*/*"],"authorization":["Bearer $V3N5_TOKEN"],"content-length":["373"],"content-type":["application/json"],"x-grok-agent-id":["v3n5-agent"],"x-grok-client-identifier":["grok-shell"],"x-grok-conv-id":["v3n5-conv"],"x-grok-deployment-id":["v3n5-request-deployment"],"x-grok-mixed-empty":[""],"x-grok-model-override":["gpt-5.6-sol"],"x-grok-req-id":["","v3n5-request"],"x-grok-session-id":["v3n5-session"],"x-grok-transient-retry":["3"],"x-grok-turn-idx":["0"],"x-grok-user-id":["v3n5-request-user"]}"####,
    ];

    const V3N5_PARENT_CASES: &[(&str, usize, usize)] = &[
        ("Absent/Chat/Bearer/none", 0, 0),
        ("ExplicitEmpty/Chat/Bearer/all-empty", 0, 1),
        ("Preserve/Chat/Bearer/populated", 0, 2),
        ("Preserve/Chat/Bearer/x-grok-conv-id", 0, 3),
        ("Preserve/Chat/Bearer/x-grok-req-id", 0, 4),
        ("Preserve/Chat/Bearer/x-grok-session-id", 0, 5),
        ("Preserve/Chat/Bearer/x-grok-agent-id", 0, 6),
        ("Preserve/Chat/Bearer/configured-only", 0, 7),
        ("Preserve/Chat/Bearer/configured-and-request", 0, 8),
        ("EmptyModel/Chat/Bearer/empty-request-model", 1, 9),
        ("Absent/ChatStream/Bearer/none", 2, 10),
        ("ExplicitEmpty/ChatStream/Bearer/all-empty", 2, 11),
        ("Preserve/ChatStream/Bearer/populated", 2, 12),
        ("Preserve/ChatStream/Bearer/x-grok-conv-id", 2, 13),
        ("Preserve/ChatStream/Bearer/x-grok-req-id", 2, 14),
        ("Preserve/ChatStream/Bearer/x-grok-session-id", 2, 15),
        ("Preserve/ChatStream/Bearer/x-grok-agent-id", 2, 16),
        ("Preserve/ChatStream/Bearer/configured-only", 2, 17),
        ("Preserve/ChatStream/Bearer/configured-and-request", 2, 18),
        ("EmptyModel/ChatStream/Bearer/empty-request-model", 3, 19),
        ("Absent/Responses/Bearer/none", 4, 20),
        ("ExplicitEmpty/Responses/Bearer/all-empty", 5, 21),
        ("Preserve/Responses/Bearer/populated", 6, 22),
        ("Preserve/Responses/Bearer/x-grok-conv-id", 5, 23),
        ("Preserve/Responses/Bearer/x-grok-req-id", 6, 24),
        ("Preserve/Responses/Bearer/x-grok-session-id", 6, 25),
        ("Preserve/Responses/Bearer/x-grok-agent-id", 6, 26),
        ("Preserve/Responses/Bearer/configured-only", 4, 27),
        ("Preserve/Responses/Bearer/configured-and-request", 6, 28),
        ("EmptyModel/Responses/Bearer/empty-request-model", 7, 29),
        ("Absent/ResponsesStream/Bearer/none", 8, 30),
        ("ExplicitEmpty/ResponsesStream/Bearer/all-empty", 9, 31),
        ("Preserve/ResponsesStream/Bearer/populated", 10, 32),
        ("Preserve/ResponsesStream/Bearer/x-grok-conv-id", 9, 33),
        ("Preserve/ResponsesStream/Bearer/x-grok-req-id", 10, 34),
        ("Preserve/ResponsesStream/Bearer/x-grok-session-id", 10, 35),
        ("Preserve/ResponsesStream/Bearer/x-grok-agent-id", 10, 36),
        ("Preserve/ResponsesStream/Bearer/configured-only", 8, 37),
        (
            "Preserve/ResponsesStream/Bearer/configured-and-request",
            10,
            38,
        ),
        (
            "EmptyModel/ResponsesStream/Bearer/empty-request-model",
            11,
            39,
        ),
        ("Absent/RemoteV2/Bearer/none", 12, 40),
        ("ExplicitEmpty/RemoteV2/Bearer/all-empty", 12, 41),
        ("Preserve/RemoteV2/Bearer/populated", 12, 42),
        ("Preserve/RemoteV2/Bearer/x-grok-conv-id", 12, 43),
        ("Preserve/RemoteV2/Bearer/x-grok-req-id", 12, 44),
        ("Preserve/RemoteV2/Bearer/x-grok-session-id", 12, 45),
        ("Preserve/RemoteV2/Bearer/x-grok-agent-id", 12, 46),
        ("Preserve/RemoteV2/Bearer/configured-only", 12, 47),
        ("Preserve/RemoteV2/Bearer/configured-and-request", 12, 48),
        ("Absent/Messages/Bearer/none", 13, 49),
        ("ExplicitEmpty/Messages/Bearer/all-empty", 13, 50),
        ("Preserve/Messages/Bearer/populated", 13, 51),
        ("Preserve/Messages/Bearer/x-grok-conv-id", 13, 52),
        ("Preserve/Messages/Bearer/x-grok-req-id", 13, 53),
        ("Preserve/Messages/Bearer/x-grok-session-id", 13, 54),
        ("Preserve/Messages/Bearer/x-grok-agent-id", 13, 55),
        ("Preserve/Messages/Bearer/configured-only", 13, 56),
        ("Preserve/Messages/Bearer/configured-and-request", 13, 57),
        ("EmptyModel/Messages/Bearer/empty-request-model", 13, 49),
        ("Absent/Messages/XApiKey/none", 13, 58),
        ("ExplicitEmpty/Messages/XApiKey/all-empty", 13, 59),
        ("Preserve/Messages/XApiKey/populated", 13, 60),
        ("Preserve/Messages/XApiKey/x-grok-conv-id", 13, 61),
        ("Preserve/Messages/XApiKey/x-grok-req-id", 13, 62),
        ("Preserve/Messages/XApiKey/x-grok-session-id", 13, 63),
        ("Preserve/Messages/XApiKey/x-grok-agent-id", 13, 64),
        ("Preserve/Messages/XApiKey/configured-only", 13, 65),
        ("Preserve/Messages/XApiKey/configured-and-request", 13, 66),
        ("EmptyModel/Messages/XApiKey/empty-request-model", 13, 58),
        ("Absent/MessagesStream/Bearer/none", 14, 67),
        ("ExplicitEmpty/MessagesStream/Bearer/all-empty", 14, 68),
        ("Preserve/MessagesStream/Bearer/populated", 14, 69),
        ("Preserve/MessagesStream/Bearer/x-grok-conv-id", 14, 70),
        ("Preserve/MessagesStream/Bearer/x-grok-req-id", 14, 71),
        ("Preserve/MessagesStream/Bearer/x-grok-session-id", 14, 72),
        ("Preserve/MessagesStream/Bearer/x-grok-agent-id", 14, 73),
        ("Preserve/MessagesStream/Bearer/configured-only", 14, 74),
        (
            "Preserve/MessagesStream/Bearer/configured-and-request",
            14,
            75,
        ),
        (
            "EmptyModel/MessagesStream/Bearer/empty-request-model",
            14,
            67,
        ),
        ("Absent/MessagesStream/XApiKey/none", 14, 76),
        ("ExplicitEmpty/MessagesStream/XApiKey/all-empty", 14, 77),
        ("Preserve/MessagesStream/XApiKey/populated", 14, 78),
        ("Preserve/MessagesStream/XApiKey/x-grok-conv-id", 14, 79),
        ("Preserve/MessagesStream/XApiKey/x-grok-req-id", 14, 80),
        ("Preserve/MessagesStream/XApiKey/x-grok-session-id", 14, 81),
        ("Preserve/MessagesStream/XApiKey/x-grok-agent-id", 14, 82),
        ("Preserve/MessagesStream/XApiKey/configured-only", 14, 83),
        (
            "Preserve/MessagesStream/XApiKey/configured-and-request",
            14,
            84,
        ),
        (
            "EmptyModel/MessagesStream/XApiKey/empty-request-model",
            14,
            76,
        ),
        ("Absent/RemoteV2/Bearer/session-only", 12, 85),
        (
            "Auxiliary/CollectResponses/Bearer/from-items-id-free",
            8,
            30,
        ),
        (
            "Auxiliary/CollectMessages/Bearer/from-items-id-free",
            14,
            67,
        ),
        (
            "Auxiliary/CollectMessages/XApiKey/from-items-id-free",
            14,
            76,
        ),
        ("Defaults/Responses/Bearer/version", 6, 86),
        ("Defaults/Responses/Bearer/identifier", 6, 87),
        ("Defaults/Responses/Bearer/group", 6, 88),
        ("Defaults/Responses/Bearer/deployment", 6, 89),
        ("Defaults/Responses/Bearer/user", 6, 90),
        ("Defaults/Responses/Bearer/extra", 6, 91),
        ("Injected/Responses/Bearer/two-survivors-and-empty", 6, 92),
        ("Identity/Responses/Bearer/populated", 6, 93),
        ("Identity/Responses/Bearer/identifier-none", 6, 94),
        ("Identity/Responses/Bearer/identifier-empty", 6, 95),
        ("Defaults/Messages/Bearer/version", 13, 96),
        ("Defaults/Messages/Bearer/identifier", 13, 97),
        ("Defaults/Messages/Bearer/group", 13, 98),
        ("Defaults/Messages/Bearer/deployment", 13, 99),
        ("Defaults/Messages/Bearer/user", 13, 100),
        ("Defaults/Messages/Bearer/extra", 13, 101),
        ("Injected/Messages/Bearer/two-survivors-and-empty", 13, 102),
        ("Identity/Messages/Bearer/populated", 13, 103),
        ("Identity/Messages/Bearer/identifier-none", 13, 104),
        ("Identity/Messages/Bearer/identifier-empty", 13, 105),
        ("Defaults/Messages/XApiKey/version", 13, 106),
        ("Defaults/Messages/XApiKey/identifier", 13, 107),
        ("Defaults/Messages/XApiKey/group", 13, 108),
        ("Defaults/Messages/XApiKey/deployment", 13, 109),
        ("Defaults/Messages/XApiKey/user", 13, 110),
        ("Defaults/Messages/XApiKey/extra", 13, 111),
        ("Injected/Messages/XApiKey/two-survivors-and-empty", 13, 112),
        ("Identity/Messages/XApiKey/populated", 13, 113),
        ("Identity/Messages/XApiKey/identifier-none", 13, 114),
        ("Identity/Messages/XApiKey/identifier-empty", 13, 115),
        ("Defaults/Chat/Bearer/version", 0, 116),
        ("Defaults/Chat/Bearer/identifier", 0, 117),
        ("Defaults/Chat/Bearer/group", 0, 118),
        ("Defaults/Chat/Bearer/deployment", 0, 119),
        ("Defaults/Chat/Bearer/user", 0, 120),
        ("Defaults/Chat/Bearer/extra", 0, 121),
    ];

    fn v3n5_fixed_headers(headers: &HeaderMap) -> std::collections::BTreeMap<String, Vec<String>> {
        let mut values = v3n5_header_values(headers);
        // Exact controls retain x-grok-*, authorization/x-api-key, content-type, accept,
        // beta headers and all other default/injected names, including empty non-x-grok values.
        // Host and User-Agent are checked exactly at receipt against the listener/configuration.
        values.remove("host");
        values.remove("user-agent");
        // Reqwest compression features change this header; compare it within each test below.
        values.remove("accept-encoding");
        values
    }

    fn v3n5_parent_indexes(name: &str) -> (usize, usize) {
        V3N5_PARENT_CASES
            .iter()
            .find_map(|&(case, body, headers)| (case == name).then_some((body, headers)))
            .expect("fixed input has frozen parent controls")
    }

    fn v3n5_parent_headers(index: usize) -> std::collections::BTreeMap<String, Vec<String>> {
        let headers = V3N5_PARENT_HEADERS[index].replace("$V3N5_TOKEN", "v3n5-synthetic-credential");
        serde_json::from_str(&headers).expect("frozen parent multimap")
    }

    // Keep the frozen parent controls. Only first-party extensions and the
    // corresponding content length change on the loopback receiver.
    fn v3n5_loopback_body(index: usize) -> String {
        V3N5_PARENT_BODIES[index].replace(r#","no_inline_citations""#, "")
    }

    fn v3n5_loopback_headers(
        body: usize,
        index: usize,
    ) -> std::collections::BTreeMap<String, Vec<String>> {
        let mut headers = v3n5_parent_headers(index);
        headers.retain(|name, _| !name.starts_with("x-grok-"));
        headers.insert(
            "content-length".into(),
            vec![v3n5_loopback_body(body).len().to_string()],
        );
        headers
    }

    fn v3n5_assert_parent_preservation(observations: &[V3n5Observed]) {
        let mut accept_encoding = None;
        for observed in observations {
            if observed.expected_completion == V3n5Completion::InvalidModel {
                continue;
            }
            let received = &observed.received[0];
            let values: Vec<_> = received
                .headers
                .get_all("accept-encoding")
                .iter()
                .map(HeaderValue::as_bytes)
                .collect();
            if let Some(expected) = &accept_encoding {
                assert_eq!(
                    &values, expected,
                    "V3N5_TRANSPORT_PRESERVATION: {}",
                    observed.name
                );
            } else {
                accept_encoding = Some(values);
            }
            let (body_index, header_index) = v3n5_parent_indexes(&observed.name);
            assert_eq!(
                received.body.as_ref(),
                v3n5_loopback_body(body_index).as_bytes(),
                "V3N5_BODY_PRESERVATION: {}",
                observed.name
            );
            assert_eq!(
                v3n5_fixed_headers(&received.headers),
                v3n5_loopback_headers(body_index, header_index),
                "V3N5_NONEMPTY_PRESERVATION: {}",
                observed.name
            );
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum V3n5Path {
        Chat,
        ChatStream,
        Responses,
        ResponsesStream,
        RemoteV2,
        Messages,
        MessagesStream,
        CollectResponses,
        CollectMessages,
    }

    impl V3n5Path {
        fn backend(self) -> ApiBackend {
            match self {
                Self::Chat | Self::ChatStream => ApiBackend::ChatCompletions,
                Self::Responses
                | Self::ResponsesStream
                | Self::RemoteV2
                | Self::CollectResponses => ApiBackend::Responses,
                Self::Messages | Self::MessagesStream | Self::CollectMessages => {
                    ApiBackend::Messages
                }
            }
        }

        fn path(self) -> &'static str {
            match self.backend() {
                ApiBackend::ChatCompletions => "/v1/chat/completions",
                ApiBackend::Responses => "/v1/responses",
                ApiBackend::Messages => "/v1/messages",
                ApiBackend::GenerateContent | ApiBackend::Interactions => {
                    unreachable!("no V3n5Path maps to GenerateContent/Interactions")
                }
            }
        }

        fn streaming(self) -> bool {
            !matches!(self, Self::Chat | Self::Responses | Self::Messages)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum V3n5Group {
        Absent,
        ExplicitEmpty,
        EmptyModel,
        Preserve,
        Auxiliary,
        Defaults,
        Injected,
        Identity,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum V3n5Completion {
        Success,
        InvalidModel,
    }

    struct V3n5Case {
        name: String,
        group: V3n5Group,
        path: V3n5Path,
        config: SamplerConfig,
        request: ConversationRequest,
        completion: V3n5Completion,
    }

    const V3N5_HEADER_NAMES: [&str; 8] = [
        "x-grok-conv-id",
        "x-grok-req-id",
        "x-grok-session-id",
        "x-grok-agent-id",
        "x-grok-turn-idx",
        "x-grok-transient-retry",
        "x-grok-deployment-id",
        "x-grok-user-id",
    ];
    const V3N5_IDS: [&str; 8] = [
        "v3n5-conv",
        "v3n5-request",
        "v3n5-session",
        "v3n5-agent",
        "0",
        "3",
        "v3n5-request-deployment",
        "v3n5-request-user",
    ];

    fn v3n5_set_ids(request: &mut ConversationRequest, values: [Option<&str>; 8]) {
        let [conv, req, session, agent, turn, retry, deployment, user] =
            values.map(|v| v.map(str::to_owned));
        request.x_grok_conv_id = conv;
        request.x_grok_req_id = req;
        request.x_grok_session_id = session;
        request.x_grok_agent_id = agent;
        request.x_grok_turn_idx = turn;
        request.x_grok_transient_retry = retry;
        request.x_grok_deployment_id = deployment;
        request.x_grok_user_id = user;
    }

    fn v3n5_case(group: V3n5Group, label: &str, path: V3n5Path, auth: AuthScheme) -> V3n5Case {
        let model = if path.backend() == ApiBackend::Messages {
            "claude-opus-5"
        } else {
            "gpt-5.6-sol"
        };
        let mut request = ConversationRequest::from_items(vec![
            xai_grok_sampling_types::ConversationItem::system("v3n5 fixed system"),
            xai_grok_sampling_types::ConversationItem::user("v3n5 fixed user history"),
        ]);
        request.model = Some(model.to_owned());
        request.max_output_tokens = Some(if path == V3n5Path::RemoteV2 {
            20_000
        } else {
            128
        });
        request.user_id = Some("v3n5-metadata-user".to_owned());
        request.cache_ttl = Some("1h".to_owned());
        request.tools = vec![xai_grok_sampling_types::ToolSpec {
            name: "v3n5_lookup".to_owned(),
            description: Some("Fixed local test tool".to_owned()),
            parameters: serde_json::json!({"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false}),
            exposure: xai_grok_sampling_types::ToolExposure::default(),

            namespace: None,
        }];
        if path == V3n5Path::RemoteV2 {
            request.prompt_cache_key = Some("v3n5-cache-affinity".to_owned());
        }
        V3n5Case {
            name: format!("{group:?}/{path:?}/{auth:?}/{label}"),
            group,
            path,
            request,
            completion: V3n5Completion::Success,
            config: SamplerConfig {
                model: model.to_owned(),
                api_backend: path.backend(),
                auth_scheme: auth,
                api_key: Some("v3n5-synthetic-credential".to_owned()),
                origin_client: Some(OriginClientInfo {
                    product: "v3n5-test".to_owned(),
                    version: Some("1".to_owned()),
                }),
                model_family: (path == V3n5Path::RemoteV2).then(|| "codex".into()),
                extra_response_includes: vec!["no_inline_citations".to_owned()],
                ..minimal_config()
            },
        }
    }

    #[derive(Debug)]
    struct V3n5Injector {
        empty_siblings: bool,
    }

    impl crate::config::HeaderInjector for V3n5Injector {
        fn inject(&self, headers: &mut HeaderMap) {
            if self.empty_siblings {
                headers.append("x-grok-sibling", HeaderValue::from_static(""));
                headers.append("x-grok-sibling", HeaderValue::from_static("second"));
                headers.append("x-grok-empty-only", HeaderValue::from_static(""));
            }
            headers.append(
                "traceparent",
                HeaderValue::from_static("00-11111111111111111111111111111111-2222222222222222-01"),
            );
            headers.append(
                "x-v3n5-control",
                HeaderValue::from_static("injected-control"),
            );
            headers.append("x-v3n5-empty-control", HeaderValue::from_static(""));
        }
    }

    fn v3n5_cases() -> Vec<V3n5Case> {
        use V3n5Group::*;
        use V3n5Path::*;
        let mut cases = Vec::new();
        let senders = [
            Chat,
            ChatStream,
            Responses,
            ResponsesStream,
            RemoteV2,
            Messages,
            MessagesStream,
        ];
        for path in senders {
            let schemes: &[AuthScheme] = if path.backend() == ApiBackend::Messages {
                &[AuthScheme::Bearer, AuthScheme::XApiKey]
            } else {
                &[AuthScheme::Bearer]
            };
            for &auth in schemes {
                cases.push(v3n5_case(Absent, "none", path, auth));
                let mut empty = v3n5_case(ExplicitEmpty, "all-empty", path, auth);
                v3n5_set_ids(&mut empty.request, [Some(""); 8]);
                cases.push(empty);
                let mut populated = v3n5_case(Preserve, "populated", path, auth);
                v3n5_set_ids(&mut populated.request, V3N5_IDS.map(Some));
                cases.push(populated);
                for field in 0..4 {
                    let mut mixed = v3n5_case(Preserve, V3N5_HEADER_NAMES[field], path, auth);
                    let mut values = V3N5_IDS.map(Some);
                    values[field] = Some("");
                    v3n5_set_ids(&mut mixed.request, values);
                    cases.push(mixed);
                }
                for label in ["configured-only", "configured-and-request"] {
                    let mut defaults = v3n5_case(Preserve, label, path, auth);
                    v3n5_set_ids(&mut defaults.request, V3N5_IDS.map(Some));
                    if label == "configured-only" {
                        defaults.request.x_grok_conv_id = None;
                    }
                    defaults.config.extra_headers.insert(
                        "X-Grok-Conv-Id".to_owned(),
                        "v3n5-configured-conv".to_owned(),
                    );
                    cases.push(defaults);
                }
                if path != RemoteV2 {
                    let mut empty_model = v3n5_case(EmptyModel, "empty-request-model", path, auth);
                    empty_model.request.model = Some(String::new());
                    cases.push(empty_model);
                    if path.backend() == ApiBackend::Messages {
                        let mut invalid =
                            v3n5_case(EmptyModel, "invalid-default-model", path, auth);
                        invalid.request.model = Some(String::new());
                        invalid.config.model.clear();
                        invalid.completion = V3n5Completion::InvalidModel;
                        cases.push(invalid);
                    }
                }
            }
        }
        let mut remote = v3n5_case(Absent, "session-only", RemoteV2, AuthScheme::Bearer);
        remote.request.x_grok_session_id = Some(V3N5_IDS[2].to_owned());
        cases.push(remote);
        for (path, auth) in [
            (CollectResponses, AuthScheme::Bearer),
            (CollectMessages, AuthScheme::Bearer),
            (CollectMessages, AuthScheme::XApiKey),
        ] {
            cases.push(v3n5_case(Auxiliary, "from-items-id-free", path, auth));
        }
        for (path, auth) in [
            (Responses, AuthScheme::Bearer),
            (Messages, AuthScheme::Bearer),
            (Messages, AuthScheme::XApiKey),
            (Chat, AuthScheme::Bearer),
        ] {
            for field in [
                "version",
                "identifier",
                "group",
                "deployment",
                "user",
                "extra",
            ] {
                let mut case = v3n5_case(Defaults, field, path, auth);
                v3n5_set_ids(&mut case.request, V3N5_IDS.map(Some));
                match field {
                    "version" => case.config.client_version = Some(String::new()),
                    "identifier" => case.config.client_identifier = Some(String::new()),
                    "group" => case.config.conversation_group_id = Some(String::new().into()),
                    "deployment" => case.config.deployment_id = Some(String::new()),
                    "user" => case.config.user_id = Some(String::new()),
                    "extra" => {
                        case.config
                            .extra_headers
                            .insert("X-GrOk-Mixed-Empty".to_owned(), String::new());
                        case.config
                            .extra_headers
                            .insert("X-gRoK-Req-ID".to_owned(), String::new());
                    }
                    _ => unreachable!(),
                }
                cases.push(case);
            }
            if path == Chat {
                continue;
            }
            let mut injected = v3n5_case(Injected, "two-survivors-and-empty", path, auth);
            v3n5_set_ids(&mut injected.request, V3N5_IDS.map(Some));
            injected
                .config
                .extra_headers
                .insert("X-GrOk-Sibling".to_owned(), "first".to_owned());
            injected.config.header_injector = Some(Arc::new(V3n5Injector {
                empty_siblings: true,
            }));
            cases.push(injected);
            for label in ["populated", "identifier-none", "identifier-empty"] {
                let mut case = v3n5_case(Identity, label, path, auth);
                v3n5_set_ids(&mut case.request, V3N5_IDS.map(Some));
                case.config.client_version = Some("v3n5-version".to_owned());
                case.config.client_identifier = match label {
                    "identifier-none" => None,
                    "identifier-empty" => Some(String::new()),
                    _ => Some("v3n5-identifier".to_owned()),
                };
                case.config.conversation_group_id = Some("v3n5-group".to_owned().into());
                case.config.deployment_id = Some("v3n5-configured-deployment".to_owned());
                case.config.user_id = Some("v3n5-configured-user".to_owned());
                case.config
                    .extra_headers
                    .insert("X-GrOk-Extra".to_owned(), "v3n5-extra".to_owned());
                case.config
                    .extra_headers
                    .insert("x-v3n5-control".to_owned(), "configured-control".to_owned());
                case.config.header_injector = Some(Arc::new(V3n5Injector {
                    empty_siblings: false,
                }));
                cases.push(case);
            }
        }
        cases
    }

    fn v3n5_success_reply(path: V3n5Path) -> (&'static str, String) {
        let message = serde_json::json!({
            "id":"msg-v3n5","type":"message","role":"assistant","model":"claude-opus-5",
            "content":[{"type":"text","text":"v3n5-ok"}],"stop_reason":"end_turn",
            "stop_sequence":null,"usage":{"input_tokens":5,"output_tokens":3}
        });
        let output = serde_json::json!({
            "type":"message","id":"msg-v3n5","status":"completed","role":"assistant",
            "content":[{"type":"output_text","text":"v3n5-ok","annotations":[],"logprobs":[]}]
        });
        let response = serde_json::json!({
            "id":"resp-v3n5","object":"response","created_at":0,"model":"gpt-5.6-sol",
            "status":"completed","output":[output.clone()],
            "usage":{"input_tokens":5,"input_tokens_details":{"cached_tokens":0},"output_tokens":3,
                     "output_tokens_details":{"reasoning_tokens":0},"total_tokens":8}
        });
        if !path.streaming() {
            let body = match path.backend() {
                ApiBackend::ChatCompletions => serde_json::json!({
                    "id":"chat-v3n5","object":"chat.completion","created":0,"model":"gpt-5.6-sol",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"v3n5-ok"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}
                }),
                ApiBackend::Responses => response,
                ApiBackend::Messages => message,
                ApiBackend::GenerateContent | ApiBackend::Interactions => {
                    unreachable!("no V3n5Path maps to GenerateContent/Interactions")
                }
            };
            return ("application/json", body.to_string());
        }
        let events = if path == V3n5Path::RemoteV2 {
            vec![
                serde_json::json!({"type":"response.output_item.done","sequence_number":0,"output_index":0,
                    "item":{"type":"compaction","encrypted_content":"v3n5-opaque"}}),
                serde_json::json!({"type":"response.completed","sequence_number":1,
                    "response":{"id":"resp-v3n5","usage":{"input_tokens":5,"output_tokens":3}}}),
            ]
        } else {
            match path.backend() {
                ApiBackend::ChatCompletions => vec![serde_json::json!({
                    "id":"chat-v3n5","object":"chat.completion.chunk","created":0,"model":"gpt-5.6-sol",
                    "choices":[{"index":0,"delta":{"role":"assistant","content":"v3n5-ok"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}
                })],
                ApiBackend::Responses => {
                    let mut started = response.clone();
                    started["status"] = serde_json::json!("in_progress");
                    started["output"] = serde_json::json!([]);
                    vec![
                        serde_json::json!({"type":"response.created","sequence_number":0,"response":started}),
                        serde_json::json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,
                            "item":{"type":"message","id":"msg-v3n5","status":"in_progress","role":"assistant","content":[]}}),
                        serde_json::json!({"type":"response.content_part.added","sequence_number":2,"item_id":"msg-v3n5","output_index":0,"content_index":0,
                            "part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}),
                        serde_json::json!({"type":"response.output_text.delta","sequence_number":3,"item_id":"msg-v3n5","output_index":0,"content_index":0,"delta":"v3n5-ok","logprobs":[]}),
                        serde_json::json!({"type":"response.output_text.done","sequence_number":4,"item_id":"msg-v3n5","output_index":0,"content_index":0,"text":"v3n5-ok","logprobs":[]}),
                        serde_json::json!({"type":"response.content_part.done","sequence_number":5,"item_id":"msg-v3n5","output_index":0,"content_index":0,"part":output["content"][0].clone()}),
                        serde_json::json!({"type":"response.output_item.done","sequence_number":6,"output_index":0,"item":output}),
                        serde_json::json!({"type":"response.completed","sequence_number":7,"response":response}),
                    ]
                }
                ApiBackend::Messages => {
                    let mut started = message;
                    started["content"] = serde_json::json!([]);
                    started["stop_reason"] = serde_json::Value::Null;
                    vec![
                        serde_json::json!({"type":"message_start","message":started}),
                        serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                        serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"v3n5-ok"}}),
                        serde_json::json!({"type":"content_block_stop","index":0}),
                        serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":3}}),
                        serde_json::json!({"type":"message_stop"}),
                    ]
                }
                ApiBackend::GenerateContent | ApiBackend::Interactions => {
                    unreachable!("no V3n5Path maps to GenerateContent/Interactions")
                }
            }
        };
        let mut body = String::new();
        for event in events {
            body.push_str(&format!("data: {event}\n\n"));
        }
        if path.backend() == ApiBackend::ChatCompletions {
            body.push_str("data: [DONE]\n\n");
        }
        ("text/event-stream", body)
    }

    #[tokio::test]
    async fn native_history_responses_final_body_guard() {
        use xai_grok_sampling_types::request_validation::NativeHistoryRequest;
        use xai_grok_sampling_types::ConversationItem as Item;
        let http = K1Http::start().await;
        let mut responses_config = http.config.clone();
        responses_config.api_backend = ApiBackend::Responses;
        let client = SamplingClient::new(responses_config).unwrap();
        let messages = SamplingClient::new(http.config.clone()).unwrap();
        let endpoint = format!("{}/messages", http.config.base_url);
        let prompt = ConversationRequest::from_items(vec![Item::user("Responses guard keeps the body")]);
        let mut anchor = None;
        let _ = client
            .conversation_responses(prompt.clone(), &mut anchor)
            .await;
        assert_eq!(
            http.bodies.lock().unwrap().len(),
            1,
            "an Inactive Responses send still reaches transport"
        );
        assert!(
            String::from_utf8_lossy(&http.bodies.lock().unwrap()[0]).contains("Responses guard keeps the body")
        );
        let prepared = k1_prepare(
            &messages,
            ConversationRequest::from_items(vec![Item::user("Find the account.")]),
            &endpoint,
            true,
        );
        let native = prepared.native_history.unwrap();
        let mut missing = prompt.clone();
        missing.native_history = Some(NativeHistoryRequest::new(native.context().clone(), None));
        let refused = client
            .conversation_responses(missing, &mut anchor)
            .await;
        assert!(refused.is_err(), "Selected Responses without a plan does not send");
        assert_eq!(http.bodies.lock().unwrap().len(), 1);
        let mut stale = prompt.clone();
        stale.native_history = Some(NativeHistoryRequest::new(
            native.context().clone(),
            native.plan().cloned(),
        ));
        let refused = client.conversation_responses(stale, &mut anchor).await;
        assert!(refused.is_err(), "a Responses body that is not the plan carrier does not send");
        assert_eq!(
            http.bodies.lock().unwrap().len(),
            1,
            "the stale carrier is refused before HTTP"
        );
    }

    fn v3n5_responses_wrapper(request: &ConversationRequest) -> CreateResponseWrapper {
        CreateResponseWrapper {
            inner: request.into(),
            x_grok_conv_id: request.x_grok_conv_id.clone(),
            x_grok_req_id: request.x_grok_req_id.clone(),
            x_grok_session_id: request.x_grok_session_id.clone(),
            x_grok_agent_id: request.x_grok_agent_id.clone(),
            x_grok_turn_idx: request.x_grok_turn_idx.clone(),
            x_grok_transient_retry: request.x_grok_transient_retry.clone(),
            x_grok_deployment_id: request.x_grok_deployment_id.clone(),
            x_grok_user_id: request.x_grok_user_id.clone(),
            ..Default::default()
        }
    }

    fn v3n5_messages_wrapper(request: &ConversationRequest) -> MessagesRequestWrapper {
        MessagesRequestWrapper {
            inner: xai_grok_sampling_types::build_messages_request(request),
            x_grok_conv_id: request.x_grok_conv_id.clone(),
            x_grok_req_id: request.x_grok_req_id.clone(),
            x_grok_session_id: request.x_grok_session_id.clone(),
            x_grok_agent_id: request.x_grok_agent_id.clone(),
            x_grok_turn_idx: request.x_grok_turn_idx.clone(),
            x_grok_transient_retry: request.x_grok_transient_retry.clone(),
            x_grok_deployment_id: request.x_grok_deployment_id.clone(),
            x_grok_user_id: request.x_grok_user_id.clone(),
            ..Default::default()
        }
    }

    async fn v3n5_send(
        client: &SamplingClient,
        case: &V3n5Case,
    ) -> std::result::Result<serde_json::Value, String> {
        use V3n5Path::*;
        let mut text = String::new();
        let mut terminal = false;
        match case.path {
            Chat => {
                let response = client
                    .chat_completion(case.request.clone().into())
                    .await
                    .map_err(|e| e.to_string())?;
                let value = serde_json::to_value(response).map_err(|e| e.to_string())?;
                return Ok(
                    serde_json::json!({"text":value["choices"][0]["message"]["content"], "terminal":value["choices"][0]["finish_reason"] == "stop"}),
                );
            }
            ChatStream => {
                let (mut stream, _) = client
                    .chat_completion_stream(case.request.clone().into())
                    .await
                    .map_err(|e| e.to_string())?;
                while let Some(chunk) = stream.next().await {
                    for choice in chunk.map_err(|e| e.to_string())?.choices {
                        if let Some(part) = choice.delta.content {
                            text.push_str(&part);
                        }
                        terminal |= choice.finish_reason
                            == Some(xai_grok_sampling_types::FinishReason::Stop);
                    }
                }
            }
            Responses => {
                let response = client
                    .create_response(
                        v3n5_responses_wrapper(&case.request),
                        &mut DAnchorState::default(),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                let value = serde_json::to_value(response).map_err(|e| e.to_string())?;
                return Ok(
                    serde_json::json!({"text":value["output"][0]["content"][0]["text"], "terminal":value["status"] == "completed"}),
                );
            }
            ResponsesStream => {
                let (mut stream, _, _) = client
                    .create_response_stream(
                        v3n5_responses_wrapper(&case.request),
                        &mut DAnchorState::default(),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                while let Some(event) = stream.next().await {
                    match event.map_err(|e| e.to_string())? {
                        ResponsesStreamItem::Event(
                            rs::ResponseStreamEvent::ResponseOutputTextDelta(delta),
                        ) => text.push_str(&delta.delta),
                        ResponsesStreamItem::Event(rs::ResponseStreamEvent::ResponseCompleted(
                            done,
                        )) => {
                            terminal = serde_json::to_value(done.response)
                                .map_err(|e| e.to_string())?["status"]
                                == "completed";
                        }
                        _ => {}
                    }
                }
            }
            RemoteV2 => {
                let response = client
                    .compact_codex_conversation_v2(
                        case.request.clone(),
                        "v3n5 fixed compaction instructions",
                        true,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                let request = ConversationRequest::from_items(vec![response.compaction_item]);
                let replay = request.raw_responses_input_replacements(
                    xai_grok_sampling_types::ResponsesReplayDialect::Codex,
                );
                return Ok(
                    serde_json::json!({"response_id":response.response_id,"compaction":replay.first().map(|item| &item.value),"total_tokens":response.usage.map(|usage| usage.total_tokens)}),
                );
            }
            Messages => {
                let response = client
                    .create_message(v3n5_messages_wrapper(&case.request))
                    .await
                    .map_err(|e| e.to_string())?;
                let value = serde_json::to_value(response).map_err(|e| e.to_string())?;
                return Ok(
                    serde_json::json!({"text":value["content"][0]["text"], "terminal":value["stop_reason"] == "end_turn"}),
                );
            }
            MessagesStream => {
                let (mut stream, _) = client
                    .create_message_stream(v3n5_messages_wrapper(&case.request))
                    .await
                    .map_err(|e| e.to_string())?;
                let mut end_turn = false;
                while let Some(event) = stream.next().await {
                    match event.map_err(|e| e.to_string())? {
                        messages::MessageStreamEvent::ContentBlockDelta {
                            delta: messages::StreamDelta::TextDelta { text: part },
                            ..
                        } => text.push_str(&part),
                        messages::MessageStreamEvent::MessageDelta { delta, .. } => {
                            end_turn = serde_json::to_value(delta).map_err(|e| e.to_string())?["stop_reason"]
                                == "end_turn";
                        }
                        messages::MessageStreamEvent::MessageStop => terminal = true,
                        _ => {}
                    }
                }
                terminal &= end_turn;
            }
            CollectResponses | CollectMessages => {
                let response = client
                    .conversation_collect(case.request.clone())
                    .await
                    .map_err(|e| e.to_string())?;
                text = response.assistant_text();
                terminal = response.stop_reason == Some(xai_grok_sampling_types::StopReason::Stop);
            }
        }
        Ok(serde_json::json!({"text":text,"terminal":terminal}))
    }

    #[derive(Debug)]
    struct V3n5Received {
        method: String,
        path: String,
        headers: HeaderMap,
        body: Bytes,
    }

    #[derive(Debug)]
    struct V3n5Observed {
        name: String,
        group: V3n5Group,
        path: V3n5Path,
        expected_completion: V3n5Completion,
        expected_host: String,
        expected_ua: String,
        completion: std::result::Result<serde_json::Value, String>,
        received: Vec<V3n5Received>,
        request_count: usize,
        dropped_captures: usize,
        server_joined: bool,
    }

    fn v3n5_header_values(headers: &HeaderMap) -> std::collections::BTreeMap<String, Vec<String>> {
        headers
            .keys()
            .map(|name| {
                let values = headers
                    .get_all(name)
                    .iter()
                    .map(|value| {
                        String::from_utf8(value.as_bytes().to_vec())
                            .expect("synthetic ASCII headers")
                    })
                    .collect();
                (name.as_str().to_owned(), values)
            })
            .collect()
    }

    async fn v3n5_exchange(case: &V3n5Case) -> std::result::Result<V3n5Observed, String> {
        use futures_util::FutureExt;
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let mut config = case.config.clone();
        config.base_url = format!("http://{addr}/v1");
        let expected_ua = user_agent_string_for(
            config
                .origin_client
                .as_ref()
                .ok_or("missing fixed test origin")?,
        );
        let client = SamplingClient::new(config).map_err(|e| e.to_string())?;
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let count = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let handler_count = count.clone();
        let handler_dropped = dropped.clone();
        let (content_type, reply) = v3n5_success_reply(case.path);
        let app = Router::new().route(
            case.path.path(),
            post(
                move |method: axum::http::Method,
                      uri: axum::http::Uri,
                      headers: HeaderMap,
                      body: Bytes| {
                    let tx = tx.clone();
                    let count = handler_count.clone();
                    let dropped = handler_dropped.clone();
                    let reply = reply.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        let received = V3n5Received {
                            method: method.to_string(),
                            path: uri.to_string(),
                            headers,
                            body,
                        };
                        if tx.try_send(received).is_err() {
                            dropped.fetch_add(1, Ordering::SeqCst);
                        }
                        ([("content-type", content_type)], reply)
                    }
                },
            ),
        );
        let (stop_tx, stop_rx) = oneshot::channel();
        let mut server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stop_rx.await;
                })
                .await
        });
        let completion = match tokio::time::timeout(
            Duration::from_secs(15),
            std::panic::AssertUnwindSafe(v3n5_send(&client, case)).catch_unwind(),
        )
        .await
        {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("client panicked".to_owned()),
            Err(_) => Err("client completion deadline".to_owned()),
        };
        let _ = stop_tx.send(());
        let server_joined = match tokio::time::timeout(Duration::from_secs(5), &mut server).await {
            Ok(Ok(Ok(()))) => true,
            Ok(_) => false,
            Err(_) => {
                server.abort();
                let _ = server.await;
                false
            }
        };
        let mut received = Vec::new();
        while let Ok(request) = rx.try_recv() {
            received.push(request);
        }
        Ok(V3n5Observed {
            name: case.name.clone(),
            group: case.group,
            path: case.path,
            expected_completion: case.completion,
            expected_host: addr.to_string(),
            expected_ua,
            completion,
            received,
            request_count: count.load(Ordering::SeqCst),
            dropped_captures: dropped.load(Ordering::SeqCst),
            server_joined,
        })
    }

    async fn v3n5_capture_cases(group: Option<V3n5Group>) -> Vec<V3n5Observed> {
        use std::io::Write;
        let mut observations = Vec::new();
        let mut setup_errors = Vec::new();
        for case in v3n5_cases()
            .into_iter()
            .filter(|case| group.is_none_or(|group| case.group == group))
        {
            match v3n5_exchange(&case).await {
                Ok(observed) => {
                    let requests: Vec<_> = observed.received.iter().map(|request| serde_json::json!({
                        "method":request.method,"path":request.path,"headers":v3n5_header_values(&request.headers),
                        "raw_body":String::from_utf8(request.body.to_vec()).expect("synthetic JSON body")
                    })).collect();
                    // Direct stdout keeps passive evidence visible under libtest's default capture.
                    writeln!(std::io::stdout().lock(), "V3N5_CAPTURE {}", serde_json::json!({
                        "case":observed.name,"group":format!("{:?}",observed.group),"sender":format!("{:?}",observed.path),
                        "expected_completion":format!("{:?}",observed.expected_completion),"completion":observed.completion,
                        "request_count":observed.request_count,"dropped_captures":observed.dropped_captures,
                        "server_joined":observed.server_joined,"requests":requests
                    })).expect("write synthetic capture evidence");
                    observations.push(observed);
                }
                Err(error) => setup_errors.push(format!("{}: {error}", case.name)),
            }
        }
        assert!(
            setup_errors.is_empty(),
            "V3N5_SETUP_FAILURE: {setup_errors:?}"
        );
        for observed in &observations {
            assert!(
                observed.server_joined && observed.dropped_captures == 0,
                "V3N5_SETUP_FAILURE: {observed:?}"
            );
            match observed.expected_completion {
                V3n5Completion::InvalidModel => {
                    assert_eq!(
                        observed.request_count, 0,
                        "invalid model must not submit: {}",
                        observed.name
                    );
                    let error = observed
                        .completion
                        .as_ref()
                        .expect_err("invalid model must be rejected");
                    assert_eq!(
                        error,
                        "request validation failed: messages request is missing required field 'model' (non-retryable, local)",
                        "wrong validation failure"
                    );
                }
                V3n5Completion::Success => {
                    assert_eq!(
                        observed.request_count, 1,
                        "V3N5_SETUP_FAILURE: {}",
                        observed.name
                    );
                    assert_eq!(
                        observed.received.len(),
                        1,
                        "V3N5_SETUP_FAILURE: {}",
                        observed.name
                    );
                    let result = observed
                        .completion
                        .as_ref()
                        .expect("successful client completion before any header assertion");
                    if observed.path == V3n5Path::RemoteV2 {
                        assert_eq!(result["response_id"], "resp-v3n5");
                        assert_eq!(result["compaction"]["encrypted_content"], "v3n5-opaque");
                        assert_eq!(result["total_tokens"], 8);
                    } else {
                        assert_eq!(
                            result,
                            &serde_json::json!({"text":"v3n5-ok","terminal":true}),
                            "V3N5_SETUP_FAILURE: {}",
                            observed.name
                        );
                    }
                    let received = &observed.received[0];
                    assert_eq!(
                        (&*received.method, &*received.path),
                        ("POST", observed.path.path())
                    );
                    assert_eq!(
                        received
                            .headers
                            .get_all("host")
                            .iter()
                            .map(HeaderValue::as_bytes)
                            .collect::<Vec<_>>(),
                        vec![observed.expected_host.as_bytes()]
                    );
                    assert_eq!(
                        received
                            .headers
                            .get_all(USER_AGENT)
                            .iter()
                            .map(HeaderValue::as_bytes)
                            .collect::<Vec<_>>(),
                        vec![observed.expected_ua.as_bytes()]
                    );
                }
            }
        }
        observations
    }

    #[tokio::test]
    #[serial]
    async fn v3n5_parent_transport_controls() {
        let _ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let observations = v3n5_capture_cases(None).await;
        assert_eq!(observations.len(), 133);
        v3n5_assert_parent_preservation(&observations);
    }

    /// Provenance: hyper-grok-build@45e984f3 — packages/ai/xai-grok-sampler/src/pi_messages.rs :: decode_done_unknown_and_crlf_multidata_payload (re-expressed; row 8 on the Anthropic SSE framing: the eventsource adapter the messages decode loop uses below delivers CRLF-terminated and multi-`data:` events intact, and `[DONE]` arrives as a data payload — the loop's clean-end condition is `data == "[DONE]"` in this file; unknown event TYPES are the serde-level R1 half, sampling-types)
    #[tokio::test]
    async fn sse_framing_crlf_multidata_and_done_payload() {
        use eventsource_stream::Eventsource;
        use futures_util::StreamExt;

        async fn datas(input: &str) -> Vec<String> {
            let byte_stream = futures_util::stream::iter(vec![Ok::<_, std::io::Error>(
                axum::body::Bytes::copy_from_slice(input.as_bytes()),
            )]);
            let mut events = byte_stream.eventsource();
            let mut out = Vec::new();
            while let Some(Ok(event)) = events.next().await {
                out.push(event.data);
            }
            out
        }

        let payload = r#"{"type":"ping"}"#;
        assert_eq!(
            datas(&format!("data: {payload}\r\n\r\n")).await,
            vec![payload.to_owned()],
            "CRLF line endings must parse identically to LF"
        );
        assert_eq!(
            datas(&format!("data: {payload}\n\n")).await,
            vec![payload.to_owned()]
        );
        assert_eq!(
            datas("data: a\r\ndata: b\r\n\r\n").await,
            vec!["a\nb".to_owned()],
            "multi-`data:` lines join with a single newline (SSE spec)"
        );
        assert_eq!(
            datas("data: [DONE]\r\n\r\n").await,
            vec!["[DONE]".to_owned()],
            "[DONE] arrives intact as a data payload for the loop's clean-end condition"
        );
    }

    #[test]
    fn splice_extra_tool_entries_extends_existing_tools_array() {
        let mut body = serde_json::json!({ "tools": [{ "type": "function" }] });
        splice_extra_tool_entries(&mut body, vec![serde_json::json!({ "type": "web_search" })]);
        assert_eq!(
            body.get("tools"),
            Some(&serde_json::json!([{ "type": "function" }, { "type": "web_search" }]))
        );
    }

    #[test]
    fn splice_extra_tool_entries_creates_tools_array_when_absent() {
        let mut body = serde_json::json!({});
        splice_extra_tool_entries(&mut body, vec![serde_json::json!({ "type": "web_search" })]);
        assert_eq!(
            body.get("tools"),
            Some(&serde_json::json!([{ "type": "web_search" }]))
        );
    }

    #[test]
    fn splice_extra_tool_entries_noop_when_empty() {
        let mut body = serde_json::json!({ "tools": [{ "type": "function" }] });
        splice_extra_tool_entries(&mut body, vec![]);
        assert_eq!(
            body.get("tools"),
            Some(&serde_json::json!([{ "type": "function" }]))
        );
    }

    /// The sampler's own splice, not `splice_responses_extra_tools` called
    /// directly. Server mode is the bare `{"type":"tool_search"}` at `tools[0]`,
    /// and a deferred function behind it keeps `defer_loading`.
    #[test]
    fn server_tool_search_declaration_leads_and_keeps_defer_loading() {
        let mut body = serde_json::json!({
            "tools": [{
                "type": "function",
                "name": "lookup_shipping_eta",
                "defer_loading": true
            }]
        });
        let entries = xai_grok_sampling_types::extra_tool_entries_for_route(
            &[],
            None,
            xai_grok_sampling_types::ToolSearchMode::Server,
            &[xai_grok_sampling_types::ToolSpec {
                name: "lookup_shipping_eta".to_owned(),
                description: None,
                parameters: serde_json::json!({"type": "object"}),
                exposure: xai_grok_sampling_types::ToolExposure::Deferred,

                namespace: None,
            }],
        );
        splice_extra_tool_entries(&mut body, entries);
        assert_eq!(
            body["tools"][0],
            serde_json::json!({"type": "tool_search"})
        );
        assert_eq!(body["tools"][1]["name"], "lookup_shipping_eta");
        assert_eq!(body["tools"][1]["defer_loading"], true);
    }

    #[test]
    fn admitted_route_declaration_leads_the_typed_tools_array() {
        let hosted = [
            xai_grok_sampling_types::HostedTool::WebSearch { options: None },
            xai_grok_sampling_types::HostedTool::XSearch { options: None },
        ];
        let admitted_route = xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        };
        let entries =
            xai_grok_sampling_types::extra_tool_entries_for_route(
                &hosted,
                Some(admitted_route),
                xai_grok_sampling_types::ToolSearchMode::Off,
                &[],
            );
        let tool_types = |body: &serde_json::Value| {
            body["tools"]
                .as_array()
                .map(|tools| {
                    tools
                        .iter()
                        .map(|t| t["type"].as_str().unwrap_or_default().to_owned())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };

        // The serialized body carries no typed `tools`: the splice creates the array, and the
        // declaration leads the top-level array outright.
        let mut untyped = serde_json::json!({ "model": "gpt-5.6-sol" });
        splice_extra_tool_entries(&mut untyped, entries.clone());
        assert_eq!(
            tool_types(&untyped),
            ["tool_search", "web_search", "x_search"],
            "with no typed tools the declaration is tools[0]"
        );

        // The serialized body carries typed function tools: the declaration is hoisted ahead of
        // every one of them, and the hosted entries still append behind it in the request's order.
        let mut typed = serde_json::json!({ "tools": [{ "type": "function" }] });
        splice_extra_tool_entries(&mut typed, entries);
        assert_eq!(
            tool_types(&typed),
            ["tool_search", "function", "web_search", "x_search"],
            "the declaration is tools[0] even where the typed body already declared a tool"
        );
    }

    /// The blast-radius twin, at the body level: every un-admitted route must splice exactly what
    /// [`xai_grok_sampling_types::extra_tool_entries`] splices today, byte for byte, and a route
    /// with nothing to splice must leave the body's key set untouched (no empty `tools` array).
    #[test]
    fn unadmitted_route_splices_the_same_bytes_as_today() {
        let hosted = [
            xai_grok_sampling_types::HostedTool::WebSearch { options: None },
            xai_grok_sampling_types::HostedTool::XSearch { options: None },
        ];
        let typed_body = || serde_json::json!({ "tools": [{ "type": "function" }] });
        let today = xai_grok_sampling_types::extra_tool_entries(&hosted);
        for decline in [
            None,
            Some(xai_grok_sampling_types::SearchAdmission {
                supports_search_tool: false,
                has_searchable_tools: false,
            }),
            Some(xai_grok_sampling_types::SearchAdmission {
                supports_search_tool: true,
                has_searchable_tools: false,
            }),
            Some(xai_grok_sampling_types::SearchAdmission {
                supports_search_tool: false,
                has_searchable_tools: true,
            }),
        ] {
            let mut routed = typed_body();
            splice_extra_tool_entries(
                &mut routed,
                xai_grok_sampling_types::extra_tool_entries_for_route(
                    &hosted,
                    decline,
                    xai_grok_sampling_types::ToolSearchMode::Off,
                    &[],
                ),
            );
            let mut current = typed_body();
            splice_extra_tool_entries(&mut current, today.clone());
            assert_eq!(
                serde_json::to_string(&routed).expect("body serializes"),
                serde_json::to_string(&current).expect("body serializes"),
                "an un-admitted route must not move one byte of the body: {decline:?}"
            );
        }

        let mut no_additions = serde_json::json!({ "model": "gpt-5.6-sol" });
        splice_extra_tool_entries(
            &mut no_additions,
            xai_grok_sampling_types::extra_tool_entries_for_route(
                &[],
                None,
                xai_grok_sampling_types::ToolSearchMode::Off,
                &[],
            ),
        );
        assert!(
            no_additions.get("tools").is_none(),
            "nothing to splice must not create a tools array"
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // apex-waj.35 requirement 4 — the admission rides the REQUEST.
    //
    // The two tests above pin the producer and the splice. They cannot see what
    // these tests were written for: a request whose `search_admission` says
    // "admitted" still went out with no declaration, because all three
    // Responses-wire body sites in this file called the admission-less
    // `extra_tool_entries`. So every assertion below starts from a
    // `ConversationRequest` and ends at the serialized body, one per site:
    // `codex_compaction_request_body`, `conversation_responses` and
    // `conversation_stream_responses` (the last two through a real axum
    // listener, so the assertion is on the bytes that leave the crate).
    // ─────────────────────────────────────────────────────────────────────────

    /// A request that declares a function tool, carries a hosted tool, and rides
    /// an admitted route — the shape a live `supports_search_tool` row produces.
    fn route_request(
        admission: Option<xai_grok_sampling_types::SearchAdmission>,
    ) -> ConversationRequest {
        ConversationRequest {
            items: vec![xai_grok_sampling_types::ConversationItem::user("hi")],
            tools: vec![xai_grok_sampling_types::ToolSpec {
                name: "read_file".to_owned(),
                description: Some("Read a file".to_owned()),
                parameters: serde_json::json!({"type": "object"}),
                exposure: xai_grok_sampling_types::ToolExposure::default(),

                namespace: None,
            }],
            hosted_tools: vec![xai_grok_sampling_types::HostedTool::WebSearch { options: None }],
            search_admission: admission,
            model: Some("gpt-5.6-sol".to_owned()),
            ..Default::default()
        }
    }

    const ADMITTED: xai_grok_sampling_types::SearchAdmission =
        xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: true,
            has_searchable_tools: true,
        };

    /// `tool_search` entries plus each function's name and `defer_loading`.
    /// Hosted grants such as `external_web_access` stay out of this view.
    fn declaration_view(body: &serde_json::Value) -> Vec<serde_json::Value> {
        body.get("tools")
            .and_then(serde_json::Value::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| {
                        match tool.get("type").and_then(serde_json::Value::as_str) {
                            Some("tool_search") => Some(tool.clone()),
                            Some("function") => Some(serde_json::json!({
                                "type": "function",
                                "name": tool.get("name").cloned().unwrap_or(serde_json::Value::Null),
                                "defer_loading": tool.get("defer_loading").cloned().unwrap_or(serde_json::Value::Null),
                            })),
                            _ => None,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The declaration types in the final top-level `tools` array, in wire order.
    fn wire_tool_types(body: &serde_json::Value) -> Vec<String> {
        body["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .map(|t| t["type"].as_str().unwrap_or_default().to_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Site 1 of 3: `codex_compaction_request_body`.
    #[test]
    fn admitted_route_sends_the_declaration_on_the_codex_compaction_body() {
        use xai_grok_sampling_types::{ToolExposure, ToolSearchMode};
        let mut client = SamplingClient::new(SamplerConfig {
            base_url: "https://api.openai.com/v1".into(),
            model: "gpt-5.6-sol".into(),
            api_backend: ApiBackend::Responses,
            model_family: Some("codex".into()),
            ..SamplerConfig::default()
        }).unwrap();
        client.wire.tool_search = ToolSearchMode::Client;
        let mut request = route_request(Some(ADMITTED));
        let mut deferred = request.tools.first().unwrap().clone();
        deferred.exposure = ToolExposure::Deferred;
        deferred.name = "hidden".into();
        request.tools.push(deferred);
        request.tool_search = ToolSearchMode::Client;
        client.apply_conversation_defaults(&mut request).unwrap();
        let body = client
            .codex_compaction_request_body(
                &request,
                "",
                /* include_compaction_trigger */ true,
                &mut DAnchorState::default(),
            )
            .expect("compaction body builds");
        assert_eq!(
            wire_tool_types(&body),
            ["tool_search", "function", "web_search"],
            "the admitted route must lead the top-level tools array with the declaration"
        );
        assert_eq!(
            body["tools"][0]["execution"],
            serde_json::json!("client"),
            "ruling D5: the execution value that reaches the wire is `client`"
        );
    }

    /// Hosted Responses `server` on the Codex compaction body. The admission bit
    /// stays false (`legacy_admission_bit` is closed for this mode) and the
    /// entry is exactly `{"type":"tool_search"}`. Stream and unary pass
    /// `request.tool_search` into the same helper, so this body is the sync pin
    /// for all three sites.
    #[test]
    fn server_route_sends_the_bare_declaration_on_the_codex_compaction_body() {
        let client = codex_compaction_body_test_client();
        let mut request = route_request(Some(xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: false,
            has_searchable_tools: true,
        }));
        request.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
        if let Some(tool) = request.tools.first_mut() {
            tool.exposure = xai_grok_sampling_types::ToolExposure::Deferred;
        }
        let body = client
            .codex_compaction_request_body(
                &request,
                "",
                /* include_compaction_trigger */ true,
                &mut DAnchorState::default(),
            )
            .expect("compaction body builds");
        let tools = body["tools"]
            .as_array()
            .expect("server compaction body carries tools");
        assert_eq!(
            serde_json::to_string(tools.first().expect("declaration")).expect("serializes"),
            r#"{"type":"tool_search"}"#,
            "the hosted declaration is bare and leads tools[]"
        );
        let function = tools
            .iter()
            .find(|tool| tool["type"] == "function")
            .expect("deferred function tool");
        assert_eq!(function["defer_loading"], serde_json::json!(true));
        assert_eq!(function["name"], serde_json::json!("read_file"));
    }

    /// Eligible namespaced MCP on the Codex compaction body (test 9 / M11).
    /// Stream and unary share this helper.
    #[test]
    fn eligible_namespace_members_ride_the_codex_compaction_body() {
        let mut request = route_request(Some(xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: false,
            has_searchable_tools: true,
        }));
        request.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
        request.responses_dialect = Some(xai_grok_sampling_types::ResponsesReplayDialect::Codex);
        request.tools = vec![xai_grok_sampling_types::ToolSpec {
            name: "crm__list".to_owned(),
            description: Some("list".to_owned()),
            parameters: serde_json::json!({"type": "object"}),
            exposure: xai_grok_sampling_types::ToolExposure::Deferred,
            namespace: Some("mcp__crm".to_owned()),
        }];
        let body = compaction_body(&request);
        let tools = body["tools"].as_array().expect("tools");
        assert_eq!(
            serde_json::to_string(tools.first().expect("declaration")).expect("serializes"),
            r#"{"type":"tool_search"}"#
        );
        let namespace = tools
            .iter()
            .find(|tool| tool["type"] == "namespace")
            .expect("namespace");
        assert!(namespace.get("defer_loading").is_none());
        assert_eq!(namespace["name"], "mcp__crm");
        assert_eq!(namespace["description"], "Tools for working with crm.");
        assert_eq!(namespace["tools"][0]["name"], "list");
        assert_eq!(namespace["tools"][0]["defer_loading"], true);
    }

    fn server_immediate_request() -> ConversationRequest {
        let mut request = route_request(Some(xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: false,
            has_searchable_tools: true,
        }));
        request.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
        request
    }

    fn off_copy(request: &ConversationRequest) -> ConversationRequest {
        let mut off = request.clone();
        off.tool_search = xai_grok_sampling_types::ToolSearchMode::Off;
        off.search_admission = None;
        off
    }

    fn compaction_body(request: &ConversationRequest) -> serde_json::Value {
        codex_compaction_body_test_client()
            .codex_compaction_request_body(request, "", true, &mut DAnchorState::default())
            .expect("compaction body builds")
    }

    async fn captured_send_body(request: ConversationRequest, streaming: bool) -> serde_json::Value {
        let (client, body_rx, server) = spawn_capture_client(streaming).await;
        let mut anchor = None;
        if streaming {
            let (mut stream, ..) = client
                .conversation_stream_responses(request, &mut anchor)
                .await
                .expect("streaming send starts");
            while stream.next().await.is_some() {}
        } else {
            client
                .conversation_responses(request, &mut anchor)
                .await
                .expect("unary send completes");
        }
        let body = captured_body(&body_rx.await.unwrap());
        server.abort();
        body
    }

    /// Immediate-only Server row: compaction and both send paths omit
    /// `tool_search` and match the same request with the mode forced Off.
    #[tokio::test]
    async fn server_route_without_deferred_tools_matches_off_on_all_three_bodies() {
        let request = server_immediate_request();
        let off = off_copy(&request);
        let compact = compaction_body(&request);
        let compact_off = compaction_body(&off);
        assert!(
            !wire_tool_types(&compact).contains(&"tool_search".to_owned()),
            "compaction declares tool_search with no deferred tool: {compact}"
        );
        assert_eq!(
            compact.get("tools"),
            compact_off.get("tools"),
            "compaction tools must match the Off body"
        );
        for streaming in [false, true] {
            let sent = captured_send_body(request.clone(), streaming).await;
            let sent_off = captured_send_body(off.clone(), streaming).await;
            assert_eq!(
                sent.get("tools"),
                sent_off.get("tools"),
                "the {side} tools must match the Off body",
                side = if streaming { "streaming" } else { "unary" }
            );
            assert!(
                !wire_tool_types(&sent).contains(&"tool_search".to_owned()),
                "{side} declares tool_search with no deferred tool",
                side = if streaming { "streaming" } else { "unary" }
            );
        }
    }

    /// The three body sites share one predicate. Compact and both turn bodies
    /// agree on `tool_search` entries and each function's name plus
    /// `defer_loading`, for a row that declares and one that does not.
    #[tokio::test]
    async fn compact_body_tools_equal_the_turn_body() {
        for request in [server_immediate_request(), {
            let mut deferred = server_immediate_request();
            if let Some(tool) = deferred.tools.first_mut() {
                tool.exposure = xai_grok_sampling_types::ToolExposure::Deferred;
            }
            deferred
        }] {
            let compact = compaction_body(&request);
            let compact_view = declaration_view(&compact);
            for streaming in [false, true] {
                let sent = captured_send_body(request.clone(), streaming).await;
                assert_eq!(
                    compact_view,
                    declaration_view(&sent),
                    "compact declaration differs from the {side} turn body",
                    side = if streaming { "streaming" } else { "unary" }
                );
            }
        }
    }

    /// A deferred function whose name collides with a hosted tool is dropped,
    /// so it does not license a declaration. Compaction matches Off.
    #[test]
    fn server_route_deferred_collision_omits_the_declaration_on_compaction() {
        let mut request = server_immediate_request();
        request.tools = vec![xai_grok_sampling_types::ToolSpec {
            name: "web_search".to_owned(),
            description: Some("local".to_owned()),
            parameters: serde_json::json!({"type": "object"}),
            exposure: xai_grok_sampling_types::ToolExposure::Deferred,

            namespace: None,
        }];
        request.hosted_tools = vec![xai_grok_sampling_types::HostedTool::WebSearch { options: None }];
        let compact = compaction_body(&request);
        let off = compaction_body(&off_copy(&request));
        assert!(
            !wire_tool_types(&compact).contains(&"tool_search".to_owned()),
            "a dropped deferred tool must not declare: {compact}"
        );
        assert_eq!(compact.get("tools"), off.get("tools"));
    }

    fn stored_server_pair(request: &mut ConversationRequest) {
        let call = serde_json::json!({
            "id": "tsc_compact",
            "type": "tool_search_call",
            "status": "completed",
            "arguments": {"paths": ["read_file"]},
            "execution": "server",
            "call_id": null,
            "created_by": "server"
        });
        let output = serde_json::json!({
            "id": "tso_compact",
            "type": "tool_search_output",
            "status": "completed",
            "execution": "server",
            "call_id": null,
            "tools": [{"type": "function", "name": "read_file"}],
            "created_by": "server"
        });
        request.items.extend([
            xai_grok_sampling_types::ConversationItem::Discovery {
                item: xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(call)
                    .expect("call"),
            },
            xai_grok_sampling_types::ConversationItem::Discovery {
                item: xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(output)
                    .expect("output"),
            },
        ]);
    }

    /// No declaration: the Codex splice leaves the stored pair as the text placeholder.
    #[test]
    fn stored_server_pair_with_no_declaration_puts_no_tool_search_item_on_the_wire() {
        let mut request = server_immediate_request();
        stored_server_pair(&mut request);
        let body = codex_compaction_body_test_client()
            .codex_compaction_request_body(&request, "", false, &mut DAnchorState::default())
            .expect("compaction body builds");
        let input = body["input"].as_array().expect("input");
        for item in input {
            let kind = item.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
            assert!(
                kind != "tool_search_call" && kind != "tool_search_output",
                "undeclared Codex row spliced a hosted pair: {item}"
            );
        }
        assert!(
            !wire_tool_types(&body).contains(&"tool_search".to_owned()),
            "undeclared row still declared tool_search: {body}"
        );
    }

    /// `/responses/compact` is this body. A stored server pair carries
    /// `created_by` and `tools_dropped`; the encoded `input` must not, and the
    /// pair itself must still be in the request.
    #[test]
    fn compact_request_sends_the_server_pair_without_created_by() {
        let client = codex_compaction_body_test_client();
        let call = serde_json::json!({
            "id": "tsc_compact",
            "type": "tool_search_call",
            "status": "completed",
            "arguments": {"paths": ["read_file"]},
            "execution": "server",
            "call_id": null,
            "created_by": "server"
        });
        let output = serde_json::json!({
            "id": "tso_compact",
            "type": "tool_search_output",
            "status": "completed",
            "execution": "server",
            "call_id": null,
            "tools": [{"type": "function", "name": "read_file", "output_schema": null}],
            "created_by": "server",
            "tools_dropped": ["internal_only"]
        });
        let mut request = route_request(Some(xai_grok_sampling_types::SearchAdmission {
            supports_search_tool: false,
            has_searchable_tools: true,
        }));
        request.tool_search = xai_grok_sampling_types::ToolSearchMode::Server;
        if let Some(tool) = request.tools.first_mut() {
            tool.exposure = xai_grok_sampling_types::ToolExposure::Deferred;
        }
        request.items.extend([
            xai_grok_sampling_types::ConversationItem::Discovery {
                item: xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(call)
                    .expect("call"),
            },
            xai_grok_sampling_types::ConversationItem::Discovery {
                item: xai_grok_sampling_types::conversation::tool_search::ToolSearchItem::from_wire(output)
                    .expect("output"),
            },
        ]);
        let body = client
            .codex_compaction_request_body(
                &request,
                "",
                /* include_compaction_trigger */ false,
                &mut DAnchorState::default(),
            )
            .expect("compaction body builds");
        let input = body["input"].as_array().expect("input");
        let mut saw_call = false;
        let mut saw_output = false;
        for item in input {
            assert!(item.get("created_by").is_none(), "{item}");
            assert!(item.get("tools_dropped").is_none(), "{item}");
            match item.get("type").and_then(|kind| kind.as_str()) {
                Some("tool_search_call") => saw_call = true,
                Some("tool_search_output") => saw_output = true,
                _ => {}
            }
        }
        assert!(saw_call && saw_output, "the pair is in the compact request: {input:?}");
        assert_eq!(
            serde_json::to_string(body["tools"].as_array().expect("tools").first().expect("declaration"))
                .expect("serializes"),
            r#"{"type":"tool_search"}"#
        );
        assert_eq!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == "read_file")
                .expect("deferred tool")["defer_loading"],
            serde_json::json!(true)
        );
    }

    /// A `SamplingClient` on a local listener that answers one responses request
    /// and hands back the body it received.
    async fn spawn_capture_client(
        streaming: bool,
    ) -> (
        SamplingClient,
        oneshot::Receiver<Bytes>,
        tokio::task::JoinHandle<()>,
    ) {
        let (body_tx, body_rx) = oneshot::channel();
        let body_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(body_tx)));
        let app = Router::new().route(
            "/v1/responses",
            post(move |body: Bytes| {
                let body_tx = body_tx.clone();
                async move {
                    let _ = body_tx.lock().unwrap().take().unwrap().send(body);
                    if streaming {
                        axum::response::Response::builder()
                            .header("content-type", "text/event-stream")
                            .body(axum::body::Body::from("data: [DONE]\n\n"))
                            .unwrap()
                    } else {
                        axum::response::Response::builder()
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(r#"{"id":"resp","object":"response","created_at":0,"model":"test-model","status":"completed","output":[],"usage":{"input_tokens":0,"input_tokens_details":{"cached_tokens":0},"output_tokens":0,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":0}}"#))
                            .unwrap()
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = SamplingClient::new(SamplerConfig {
            base_url: format!("http://{addr}/v1"),
            api_backend: ApiBackend::Responses,
            ..minimal_config()
        })
        .unwrap();
        (client, body_rx, server)
    }

    fn captured_body(raw: &[u8]) -> serde_json::Value {
        serde_json::from_slice(raw).expect("the captured request is JSON")
    }

    /// Sites 2 and 3 of 3: `conversation_responses` and `conversation_stream_responses`,
    /// asserted on the bytes that actually leave the crate.
    #[tokio::test]
    async fn static_only_route_omits_search_despite_legacy_admission_on_both_responses_send_paths() {
        for streaming in [false, true] {
            let (client, body_rx, server) = spawn_capture_client(streaming).await;
            let mut anchor = None;
            if streaming {
                let (mut stream, ..) = client
                    .conversation_stream_responses(route_request(Some(ADMITTED)), &mut anchor)
                    .await
                    .expect("streaming send starts");
                while stream.next().await.is_some() {}
            } else {
                client
                    .conversation_responses(route_request(Some(ADMITTED)), &mut anchor)
                    .await
                    .expect("unary send completes");
            }
            let body = captured_body(&body_rx.await.unwrap());
            server.abort();
            assert_eq!(
                wire_tool_types(&body),
                ["function", "web_search"],
                "a static-only registry cannot admit search on the {side} wire",
                side = if streaming { "streaming" } else { "unary" }
            );
        }
    }

    /// The blast-radius guarantee at the request level, one row per site: an
    /// un-admitted request must keep today's `tools` bytes and carry no declaration.
    /// Site 1 compares the whole body; sites 2 and 3 compare `tools` alone.
    #[tokio::test]
    async fn unadmitted_route_sends_the_same_bytes_as_the_admission_less_call() {
        for decline in [
            None,
            Some(xai_grok_sampling_types::SearchAdmission {
                supports_search_tool: false,
                has_searchable_tools: true,
            }),
            Some(xai_grok_sampling_types::SearchAdmission {
                supports_search_tool: true,
                has_searchable_tools: false,
            }),
        ] {
            // Site 1: the Codex compaction body.
            let client = codex_compaction_body_test_client();
            let routed = client
                .codex_compaction_request_body(
                    &route_request(decline),
                    "",
                    /* include_compaction_trigger */ true,
                    &mut DAnchorState::default(),
                )
                .expect("compaction body builds");
            let mut today = route_request(decline);
            today.search_admission = None;
            let today = client
                .codex_compaction_request_body(
                    &today,
                    "",
                    /* include_compaction_trigger */ true,
                    &mut DAnchorState::default(),
                )
                .expect("compaction body builds");
            assert_eq!(
                serde_json::to_string(&routed).expect("serializes"),
                serde_json::to_string(&today).expect("serializes"),
                "an un-admitted compaction body must not move one byte: {decline:?}"
            );

            // Sites 2 and 3: the two send paths, against the same body with the
            // field forced to None (what the admission-less call emits today).
            for streaming in [false, true] {
                let (client, body_rx, server) = spawn_capture_client(streaming).await;
                let mut anchor = None;
                if streaming {
                    let (mut stream, ..) = client
                        .conversation_stream_responses(route_request(decline), &mut anchor)
                        .await
                        .expect("streaming send starts");
                    while stream.next().await.is_some() {}
                } else {
                    client
                        .conversation_responses(route_request(decline), &mut anchor)
                        .await
                        .expect("unary send completes");
                }
                let routed = captured_body(&body_rx.await.unwrap());
                server.abort();

                let (client, body_rx, server) = spawn_capture_client(streaming).await;
                let mut anchor = None;
                if streaming {
                    let (mut stream, ..) = client
                        .conversation_stream_responses(route_request(None), &mut anchor)
                        .await
                        .expect("streaming send starts");
                    while stream.next().await.is_some() {}
                } else {
                    client
                        .conversation_responses(route_request(None), &mut anchor)
                        .await
                        .expect("unary send completes");
                }
                let today = captured_body(&body_rx.await.unwrap());
                server.abort();

                assert_eq!(
                    routed.get("tools"),
                    today.get("tools"),
                    "an un-admitted {side} wire must splice exactly today's entries: {decline:?}",
                    side = if streaming { "streaming" } else { "unary" }
                );
                assert!(
                    !wire_tool_types(&routed).contains(&"tool_search".to_owned()),
                    "no declaration may reach an un-admitted route: {decline:?}"
                );
            }
        }
    }

    #[test]
    fn remote_compaction_rejects_refusal_after_partial_output_and_anonymous_failures() {
        for terminal in [
            r#"{"type":"response.refusal.delta","delta":"declined"}"#,
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}"#,
            r#"{"type":"response.completed","response":{"id":"r","output":[{"type":"message","content":[{"type":"refusal","refusal":"declined"}]}]}}"#,
        ] {
            let mut collector = CodexRemoteCompactionV2Collector::default();
            collector.absorb("", r#"{"type":"response.output_item.done","item":{"type":"compaction"}}"#).unwrap();
            let error = collector.absorb("", terminal).unwrap_err();
            assert!(error.is_policy_refusal());
            assert!(!error.is_retryable());
        }
        let mut collector = CodexRemoteCompactionV2Collector::default();
        let error = collector.absorb("", r#"{"type":"response.failed","response":{}}"#).unwrap_err();
        assert!(!error.is_retryable());
        assert!(!error.is_policy_refusal());
    }

    #[test]
    fn malformed_chat_tools_cannot_hide_policy_evidence() {
        for body in [
            r#"{"choices":[{"delta":{"refusal":"declined","tool_calls":42}}]}"#,
            r#"{"choices":[{"message":{"refusal":"declined","tool_calls":42}}]}"#,
            r#"{"choices":[{"finish_reason":"content_filter","delta":{"tool_calls":42}}]}"#,
        ] {
            assert!(chat_policy_error(body.as_bytes()).unwrap().is_policy_refusal());
        }
        assert!(chat_policy_error(br#"{"choices":[{"message":{"content":"refusal","refusal":null}}]}"#).is_none());
    }

    #[test]
    fn interaction_status_policy_precedes_transient_error_code() {
        let body = r#"{"interaction":{"status":"failed","error":{"status":"SAFETY","code":"unavailable"}}}"#;
        let event = parse_interactions_event("interaction.completed", body).unwrap();
        assert_eq!(event.error.unwrap().code.as_deref(), Some("SAFETY"));
        let unary = decode_interactions_json_body(body.as_bytes()).pop().unwrap().unwrap();
        assert_eq!(unary.error.unwrap().code.as_deref(), Some("SAFETY"));
    }

    #[test]
    fn structured_policy_precedes_authentication_and_retry() {
        let error = classify_rejection(
            ApiBackend::Responses,
            reqwest::StatusCode::UNAUTHORIZED,
            Some(true),
            br#"{"error":{"type":"content_filter","message":"encrypted_content"}}"#,
        ).unwrap();
        assert!(error.is_policy_refusal());
        assert!(!error.is_retryable());
        assert!(!stream_collect_error(SamplingErrorInfo::from(&error)).is_retryable());
    }

    #[test]
    fn stream_collect_error_preserves_should_retry() {
        let info = SamplingErrorInfo {
            kind: crate::events::SamplingErrorKind::Api,
            status_code: Some(529),
            message: "Overloaded".into(),
            is_retryable: true,
            retry_after_secs: Some(3),
            should_retry: Some(false),
            error_code: Some(ApiErrorCode::InvalidImage),
            model_metadata: None,
            empty_response_context: None,
            doom_loop_triggers: None,
            doom_loop_aborted_at_chunk: None,
            credential: xai_grok_sampling_types::SentCredential::Unknown,
        };
        // SamplingError is not PartialEq (it carries reqwest/serde errors), so destructure once and compare all fields in a single assert
        let SamplingError::Api {
            status,
            message,
            model_metadata,
            retry_after_secs,
            should_retry,
            error_code,
        } = stream_collect_error(info)
        else {
            panic!("expected Api");
        };
        assert_eq!(
            (
                status.as_u16(),
                message.as_str(),
                model_metadata.is_none(),
                retry_after_secs,
                should_retry,
                error_code,
            ),
            (
                529,
                "Overloaded",
                true,
                Some(3),
                Some(false),
                Some(ApiErrorCode::InvalidImage)
            ),
        );
    }

    fn minimal_config() -> SamplerConfig {
        SamplerConfig {
            api_key: Some("test-key".to_string()),
            base_url: "https://example.test".to_string(),
            model: "test-model".to_string(),
            context_window: 8192,
            ..Default::default()
        }
    }

    /// The serialized StreamingChatRequest flattens all ChatCompletionRequest fields at top level.
    /// The wrapper adds `stream: true` and `stream_options.include_usage: true`.
    #[test]
    fn streaming_chat_request_serializes_correctly() {
        let request = ChatCompletionRequest {
            model: Some("test-model".into()),
            messages: vec![ChatRequestMessage::user("hello")],
            temperature: Some(0.7),
            max_tokens: None,
            top_p: None,
            frequency_penalty: None,
            presence_penalty: None,
            user: None,
            tools: None,
            tool_choice: None,
            search_parameters: None,
            response_format: None,
            reasoning_effort: None,
            x_grok_conv_id: None,
            x_grok_req_id: None,
            x_grok_session_id: None,
            x_grok_turn_idx: None,
            x_grok_transient_retry: None,
            x_grok_agent_id: None,
            x_grok_deployment_id: None,
            x_grok_user_id: None,
            trace: None,
            traceparent: None,
        };

        let wrapper = StreamingChatRequest {
            inner: &request,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
        };

        let json: serde_json::Value = serde_json::to_value(&wrapper).unwrap();
        let obj = json.as_object().unwrap();

        assert_eq!(obj.get("stream").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            obj.get("stream_options")
                .and_then(|v| v.get("include_usage"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        assert!(
            !obj.keys().any(|k| k.starts_with("x_grok_")),
            "x_grok_* are header fields and must never serialize into the body: {:?}",
            obj.keys().collect::<Vec<_>>()
        );
        assert!(
            obj.get("traceparent").is_none(),
            "traceparent rides the span, never the body"
        );

        assert!(
            obj.get("inner").is_none(),
            "inner field should be flattened"
        );
        assert_eq!(
            obj.get("model").and_then(|v| v.as_str()),
            Some("test-model")
        );
        assert!(obj.get("messages").is_some());
        let temp = obj.get("temperature").and_then(|v| v.as_f64()).unwrap();
        assert!((temp - 0.7).abs() < 0.001, "temperature should be ~0.7");

        assert!(obj.get("max_tokens").is_none());
        assert!(obj.get("tools").is_none());
    }

    const EMPTY_RESPONSE_JSON: &str = r#"{"id":"resp","object":"response","created_at":0,"model":"test-model","status":"completed","output":[],"usage":{"input_tokens":0,"input_tokens_details":{"cached_tokens":0},"output_tokens":0,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":0}}"#;

    async fn capture_response_body(streaming: bool) -> serde_json::Value {
        let (body_tx, body_rx) = oneshot::channel();
        let body_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(body_tx)));
        let app = Router::new().route(
            "/v1/responses",
            post(move |body: Bytes| {
                let body_tx = body_tx.clone();
                async move {
                    let _ = body_tx.lock().unwrap().take().unwrap().send(body);
                    if streaming {
                        axum::response::Response::builder()
                            .header("content-type", "text/event-stream")
                            .body(axum::body::Body::from("data: [DONE]\n\n"))
                            .unwrap()
                    } else {
                        axum::response::Response::builder()
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(EMPTY_RESPONSE_JSON))
                            .unwrap()
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = SamplingClient::new(SamplerConfig {
            base_url: format!("http://{addr}/v1"),
            api_backend: ApiBackend::Responses,
            extra_response_includes: vec!["no_inline_citations".to_owned()],
            ..minimal_config()
        })
        .unwrap();
        let mut request = rs::CreateResponse {
            input: rs::InputParam::Text("hi".to_owned()),
            include: Some(vec![rs::IncludeEnum::ReasoningEncryptedContent]),
            tools: Some(vec![rs::Tool::WebSearch(rs::WebSearchTool::default())]),
            ..Default::default()
        };
        let mut wrapper = CreateResponseWrapper::new(request.clone());
        wrapper.extra_tool_entries = vec![serde_json::json!({"type": "x_search"})];
        if streaming {
            let (_stream, _model_metadata, _doom_loop_collector) = client
                .create_response_stream(wrapper, &mut DAnchorState::default())
                .await
                .expect("streaming request should succeed");
        } else {
            request.tools = None;
            client
                .create_response(
                    CreateResponseWrapper::new(request),
                    &mut DAnchorState::default(),
                )
                .await
                .expect("unary request should succeed");
        }
        let body = body_rx.await.unwrap();
        server.abort();
        serde_json::from_slice(&body).unwrap()
    }

    /// A2 (FMTL-HARDEN-1, T6): a responses-wire request that violates
    /// exactly ONE hard invariant — an AzStrict model carrying a
    /// reasoning input item with a POPULATED content list (H-1).
    /// `store` defaults to false (H-4 clean), the reasoning id is a
    /// non-empty string (H-3 clean, D-5), no `encrypted_content`
    /// (H-2 clean), no `encitem_*`/`litellm_enc:` rides (H-5 clean),
    /// no `x-litellm-tags` header (H-6 clean) => n=1, rules="H-1".
    /// `InputParam::Items` is the fork's list variant (NOT `Array`).
    fn t6_violating_request() -> rs::CreateResponse {
        rs::CreateResponse {
            model: Some("gpt-5.6-sol".to_string()),
            input: rs::InputParam::Items(vec![
                rs::InputItem::Item(rs::Item::Message(rs::MessageItem::Input(
                    rs::InputMessage {
                        content: vec![rs::InputContent::InputText(rs::InputTextContent {
                            text: "hi".to_string(),
                            prompt_cache_breakpoint: None,
                        })],
                        role: rs::InputRole::User,
                        status: None,
                    },
                ))),
                rs::InputItem::Item(rs::Item::Reasoning(rs::ReasoningItem {
                    id: Some("rs_0123456789abcdef0123456789abcdef".to_string()),
                    summary: vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                        text: "s".to_string(),
                    })],
                    content: Some(vec![rs::ReasoningItemContent::ReasoningText(
                        rs::ReasoningTextContent {
                            text: "chain of thought".to_string(),
                        },
                    )]),
                    encrypted_content: None,
                    status: None,
                })),
            ]),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn t6_invalid_body_is_a_typed_failure_before_dispatch_in_every_build() {
        let client = SamplingClient::new(SamplerConfig {
            api_backend: ApiBackend::Responses,
            ..minimal_config()
        }).unwrap();
        let error = client.create_response(
            CreateResponseWrapper::new(t6_violating_request()),
            &mut DAnchorState::default(),
        ).await.unwrap_err();
        assert!(!error.is_retryable());
        assert!(matches!(
            error,
            SamplingError::RequestValidation(
                RequestValidationError::WirePolicyMismatch { field: "H-1" }
            )
        ));
    }

    #[test]
    fn pending_hosted_search_requires_a_native_history_plan_before_http() {
        let client = SamplingClient::new(SamplerConfig {
            api_backend: ApiBackend::Messages,
            ..minimal_config()
        }).unwrap();
        let pending: messages::MessagesRequest = serde_json::from_value(serde_json::json!({
            "model":"test-model", "max_tokens":64,
            "messages":[
                {"role":"user","content":"lookup"},
                {"role":"assistant","content":[{
                    "type":"server_tool_use","id":"srvtoolu_pending",
                    "name":"tool_search_tool_regex","input":{}
                }]}
            ]
        })).unwrap();
        let encoded = xai_grok_sampling_types::request_validation::validate_and_encode_messages_request(
            &pending,
        ).unwrap();
        let built = client.http.post(client.endpoint("messages"))
            .body(encoded.as_bytes().to_vec()).build().unwrap();
        let error = client.validate_native_messages_http(
            &mut client.inactive_native_history(), &built, &encoded,
        ).unwrap_err();
        assert!(matches!(
            error,
            SamplingError::RequestValidation(RequestValidationError::NativeHistory {
                reason: NativePlanRefusal::MissingPlan
            })
        ));
    }

    #[test]
    fn final_response_lint_checks_the_route_budget_and_stream_mode() {
        let mut client = SamplingClient::new(minimal_config()).unwrap();
        client.wire.max_output_tokens = std::num::NonZeroU32::new(64);
        for limit in [0, 65] {
            let body = serde_json::json!({"max_output_tokens": limit, "stream": true, "store": false});
            assert!(matches!(
                client.outbound_lint_gate("test", &body, true),
                Err(SamplingError::RequestValidation(RequestValidationError::MaxTokensOutOfRange { .. }))
            ));
        }
        let body = serde_json::json!({"max_output_tokens": 64, "stream": true, "store": false});
        assert!(client.outbound_lint_gate("test", &body, true).is_ok());
        assert!(matches!(
            client.outbound_lint_gate("test", &body, false),
            Err(SamplingError::RequestValidation(RequestValidationError::WirePolicyMismatch { field: "stream" }))
        ));
    }

    #[tokio::test]
    async fn response_call_sites_emit_final_includes_and_stream_fields() {
        let unary = capture_response_body(false).await;
        assert_eq!(
            Some(&serde_json::json!(["reasoning.encrypted_content"])),
            unary.get("include"),
        );

        let stream = capture_response_body(true).await;
        assert_eq!(
            Some(&serde_json::json!(["reasoning.encrypted_content"])),
            stream.get("include"),
        );
        assert_eq!(Some(true), stream.get("stream").and_then(|v| v.as_bool()));
        assert!(
            stream
                .get("tools")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .any(|tool| tool.get("type") == Some(&serde_json::json!("x_search")))
        );
    }

    const EMPTY_CHAT_COMPLETION_JSON: &str =
        r#"{"id":"chat","object":"chat.completion","created":0,"model":"test-model","choices":[{"index":0,"message":{"role":"assistant","content":""},"finish_reason":"stop"}]}"#;
    const EMPTY_MESSAGE_JSON: &str = r#"{"id":"msg","type":"message","role":"assistant","content":[],"model":"test-model","stop_reason":"end_turn","usage":{"input_tokens":0,"output_tokens":0}}"#;

    /// One conversation request through `backend` (unary or SSE) against a mock
    /// that hands back the request's headers and raw body.
    async fn capture_request(
        backend: ApiBackend,
        streaming: bool,
        request_compression: RequestCompression,
        input: &str,
    ) -> (axum::http::HeaderMap, Bytes) {
        use xai_grok_sampling_types::{ContentPart, ConversationItem, UserItem};

        let (content_type, reply) = match (streaming, &backend) {
            (_, ApiBackend::GenerateContent) => (
                "text/event-stream",
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            ),
            (_, ApiBackend::Interactions) => (
                "text/event-stream",
                "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"i_1\",\"status\":\"completed\"}}\n\n",
            ),
            (true, _) => ("text/event-stream", "data: [DONE]\n\n"),
            (false, ApiBackend::Responses) => ("application/json", EMPTY_RESPONSE_JSON),
            (false, ApiBackend::ChatCompletions) => {
                ("application/json", EMPTY_CHAT_COMPLETION_JSON)
            }
            (false, ApiBackend::Messages) => ("application/json", EMPTY_MESSAGE_JSON),
        };
        let (tx, rx) = oneshot::channel();
        let tx = Arc::new(std::sync::Mutex::new(Some(tx)));
        let handler = post(move |headers: axum::http::HeaderMap, body: Bytes| {
            let tx = tx.clone();
            async move {
                let _ = tx.lock().unwrap().take().unwrap().send((headers, body));
                axum::response::Response::builder()
                    .header("content-type", content_type)
                    .body(axum::body::Body::from(reply))
                    .unwrap()
            }
        });
        let app = Router::new()
            .route("/v1/chat/completions", handler.clone())
            .route("/v1/responses", handler.clone())
            .route("/v1/messages", handler.clone())
            .route("/v1/models/test-model:streamGenerateContent", handler.clone())
            .route("/v1/interactions", handler);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = SamplingClient::new(SamplerConfig {
            base_url: format!("http://{addr}/v1"),
            api_backend: backend.clone(),
            request_compression,
            ..minimal_config()
        })
        .unwrap();
        let request = ConversationRequest {
            items: vec![ConversationItem::User(UserItem {
                content: vec![ContentPart::Text {
                    text: Arc::from(input),
                }],
                ..Default::default()
            })],
            ..Default::default()
        };
        let sent = match (streaming, &backend) {
            (false, ApiBackend::ChatCompletions) => client.conversation(request).await.map(drop),
            (true, ApiBackend::ChatCompletions) => {
                client.conversation_stream(request).await.map(drop)
            }
            (false, ApiBackend::Responses) => client
                .conversation_responses(request, &mut None)
                .await
                .map(drop),
            (true, ApiBackend::Responses) => client
                .conversation_stream_responses(request, &mut None)
                .await
                .map(drop),
            (false, ApiBackend::Messages) => client.conversation_messages(request).await.map(drop),
            (true, ApiBackend::Messages) => {
                client.conversation_stream_messages(request).await.map(drop)
            }
            (_, ApiBackend::GenerateContent) => {
                let (mut stream, _) = client
                    .conversation_stream_generate_content(request)
                    .await
                    .unwrap();
                while let Some(chunk) = stream.next().await {
                    chunk.unwrap();
                }
                Ok(())
            }
            (_, ApiBackend::Interactions) => {
                let (mut stream, _) = client
                    .conversation_stream_interactions(request)
                    .await
                    .unwrap();
                while let Some(chunk) = stream.next().await {
                    chunk.unwrap();
                }
                Ok(())
            }
        };
        sent.unwrap_or_else(|e| panic!("{backend:?} streaming={streaming}: {e}"));
        let captured = rx.await.unwrap();
        server.abort();
        captured
    }

    fn large_input() -> String {
        "x".repeat(2 * crate::request_compression::MIN_COMPRESS_BYTES)
    }

    fn header<'a>(headers: &'a axum::http::HeaderMap, name: HeaderName) -> Option<&'a str> {
        headers.get(name).and_then(|v| v.to_str().ok())
    }

    #[tokio::test]
    async fn every_chat_route_compresses_large_bodies_when_configured() {
        let input = large_input();
        for backend in [
            ApiBackend::ChatCompletions,
            ApiBackend::Responses,
            ApiBackend::Messages,
        ] {
            for streaming in [false, true] {
                let route = format!("{backend:?} streaming={streaming}");
                let (headers, body) =
                    capture_request(backend.clone(), streaming, RequestCompression::Zstd, &input)
                        .await;
                assert_eq!(Some("zstd"), header(&headers, CONTENT_ENCODING), "{route}");
                assert_eq!(
                    Some("application/json"),
                    header(&headers, CONTENT_TYPE),
                    "{route}: the encoding wraps a JSON body"
                );
                assert!(
                    !headers.contains_key("x-grok-model-override"),
                    "{route}: private model header on loopback"
                );
                assert!(
                    body.len() < input.len() / 10,
                    "{route}: zstd body should shrink the padding"
                );
                let decoded = String::from_utf8(zstd::decode_all(body.as_ref()).unwrap()).unwrap();
                serde_json::from_str::<serde_json::Value>(&decoded).expect("decoded body is JSON");
                assert!(decoded.contains(&input), "{route}: payload lost");
            }
        }
    }

    #[tokio::test]
    async fn native_gemini_keeps_json_plain_when_proxy_compression_is_configured() {
        let input = large_input();
        let (headers, body) = capture_request(
            ApiBackend::GenerateContent,
            true,
            RequestCompression::Zstd,
            &input,
        )
        .await;
        assert_eq!(None, header(&headers, CONTENT_ENCODING));
        assert_eq!(Some("application/json"), header(&headers, CONTENT_TYPE));
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["contents"][0]["parts"][0]["text"], input);
    }

    /// Bodies past the offload threshold compress on the blocking pool; the
    /// wire result must be indistinguishable from the inline path.
    #[tokio::test]
    async fn offloaded_large_body_compresses_like_the_inline_path() {
        let input = "y".repeat(3 * 1024 * 1024);
        let (headers, body) = capture_request(
            ApiBackend::Responses,
            false,
            RequestCompression::Zstd,
            &input,
        )
        .await;
        assert_eq!(Some("zstd"), header(&headers, CONTENT_ENCODING));
        let decoded = String::from_utf8(zstd::decode_all(body.as_ref()).unwrap()).unwrap();
        assert!(decoded.contains(&input), "payload lost on the offload path");
    }

    #[tokio::test]
    async fn small_body_is_sent_plain_even_when_configured() {
        let (headers, body) = capture_request(
            ApiBackend::Responses,
            false,
            RequestCompression::Zstd,
            "small-plain-body",
        )
        .await;
        assert_eq!(None, header(&headers, CONTENT_ENCODING));
        assert_eq!(Some("application/json"), header(&headers, CONTENT_TYPE));
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains("small-plain-body")
        );
    }

    #[tokio::test]
    async fn large_body_stays_plain_when_not_configured() {
        let input = large_input();
        let (headers, body) = capture_request(
            ApiBackend::Responses,
            true,
            RequestCompression::None,
            &input,
        )
        .await;
        assert_eq!(None, header(&headers, CONTENT_ENCODING));
        assert_eq!(Some("application/json"), header(&headers, CONTENT_TYPE));
        assert!(std::str::from_utf8(&body).unwrap().contains(&input));
    }

    #[test]
    fn append_response_includes_preserves_typed_values_and_deduplicates() {
        let typed = [
            "reasoning.encrypted_content",
            "web_search_call.action.sources",
        ];
        let mut body = serde_json::json!({ "include": typed });
        append_response_includes(
            &mut body,
            &[
                "no_inline_citations".to_owned(),
                "no_inline_citations".to_owned(),
            ],
        );
        assert_eq!(
            Some(&serde_json::json!([
                "reasoning.encrypted_content",
                "web_search_call.action.sources",
                "no_inline_citations",
            ])),
            body.get("include"),
        );

        let mut unchanged = serde_json::json!({ "include": typed });
        let expected = unchanged.clone();
        append_response_includes(&mut unchanged, &[]);
        assert_eq!(expected, unchanged);

        for mut body in [
            serde_json::json!({}),
            serde_json::json!({ "include": null }),
        ] {
            append_response_includes(&mut body, &["no_inline_citations".to_owned()]);
            assert_eq!(
                Some(&serde_json::json!(["no_inline_citations"])),
                body.get("include")
            );
        }
    }

    #[test]
    fn extract_retry_after_parses_seconds() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "30".parse().unwrap());
        assert_eq!(extract_retry_after(&headers), Some(30));
    }

    #[test]
    fn extract_retry_after_caps_at_120() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "3600".parse().unwrap());
        assert_eq!(extract_retry_after(&headers), Some(120));
    }

    #[test]
    fn extract_retry_after_zero_is_valid() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "0".parse().unwrap());
        assert_eq!(extract_retry_after(&headers), Some(0));
    }

    #[test]
    fn extract_retry_after_ignores_http_date() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Fri, 31 Dec 2025 23:59:59 GMT".parse().unwrap(),
        );
        assert_eq!(extract_retry_after(&headers), None);
    }

    #[test]
    fn extract_retry_after_none_when_missing() {
        let headers = reqwest::header::HeaderMap::new();
        assert_eq!(extract_retry_after(&headers), None);
    }

    #[test]
    fn extract_should_retry_true() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-should-retry", "true".parse().unwrap());
        assert_eq!(extract_should_retry(&headers), Some(true));
    }

    #[test]
    fn extract_should_retry_true_case_insensitive() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-should-retry", "TRUE".parse().unwrap());
        assert_eq!(extract_should_retry(&headers), Some(true));
    }

    #[test]
    fn extract_should_retry_false() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-should-retry", "false".parse().unwrap());
        assert_eq!(extract_should_retry(&headers), Some(false));
    }

    #[test]
    fn extract_should_retry_unknown_value_is_none() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-should-retry", "banana".parse().unwrap());
        assert_eq!(extract_should_retry(&headers), None);
    }

    #[test]
    fn extract_should_retry_absent_is_none() {
        let headers = reqwest::header::HeaderMap::new();
        assert_eq!(extract_should_retry(&headers), None);
    }

    #[test]
    fn new_with_minimal_config_succeeds() {
        let client = SamplingClient::new(minimal_config()).expect("client should construct");
        assert_eq!(client.api_backend(), ApiBackend::ChatCompletions);
    }

    /// ANTHROPIC-WIRE-1 (cut 1, probe A/B2 2026-09-15): the Responses wire
    /// must never serialize an omitted max_output_tokens — an omitted field
    /// takes the per-model upstream (proxy/LiteLLM) default, which for
    /// claude-opus-5 is exactly 4,096 and is consumed 100% by default-on
    /// reasoning (text_tokens 0), leaving the turn with no usable output.
    /// A no-budget request must therefore carry an explicit cap: the
    /// per-model `max_completion_tokens` config when set, else the
    /// alias-aware R5 table row, else the 64K floor.
    #[test]
    fn no_budget_conversation_requests_carry_explicit_responses_caps() {
        let cases: &[(&str, u32)] = &[
            ("claude-opus-4-6", 128_000),
            ("claude-sonnet-5", 128_000),
            ("claude-haiku-4.5", 64_000),
            ("some-unknown-slug", 64_000),
        ];
        for (model, expected) in cases {
            let client = SamplingClient::new(SamplerConfig {
                model: model.to_string(),
                max_completion_tokens: None,
                api_backend: ApiBackend::Responses,
                ..minimal_config()
            })
            .expect("client should build");
            let mut request = ConversationRequest {
                model: Some(model.to_string()),
                max_output_tokens: None,
                ..Default::default()
            };
            client
                .apply_conversation_defaults(&mut request)
                .expect("defaults apply");
            let created: rs::CreateResponse = (&request).into();
            let json = serde_json::to_value(&created).expect("serialize");
            assert_eq!(
                json.get("max_output_tokens").and_then(|v| v.as_u64()),
                Some(u64::from(*expected)),
                "model {model}: an omitted max_output_tokens takes the \
                 per-model upstream default — the wire must carry an explicit cap"
            );
        }

        // A configured per-model budget still wins.
        let client = SamplingClient::new(SamplerConfig {
            max_completion_tokens: Some(999),
            ..minimal_config()
        })
        .expect("client should build");
        let mut request = ConversationRequest::default();
        client
            .apply_conversation_defaults(&mut request)
            .expect("defaults apply");
        let created: rs::CreateResponse = (&request).into();
        let json = serde_json::to_value(&created).expect("serialize");
        assert_eq!(
            json.get("max_output_tokens").and_then(|v| v.as_u64()),
            Some(999),
            "a configured budget wins over the fallback"
        );
    }

    /// ANTHROPIC-WIRE-1 (cut 5, pipeline level): every one of the 14 fleet
    /// claude keys carries a NON-ZERO explicit cap after the client default
    /// fill — the 12 config-pinned messages keys through
    /// `apply_conversation_defaults` + `build_messages_request` (128000 via
    /// table/alias, 64000 floor for the two no-row sonnet 4.5 spellings)
    /// and the 2 opus-4.5 spellings on the responses wire (64000 floor).
    /// The standalone builder keeps the pre-warm 0 for the no-row slugs;
    /// the pipeline never does.
    #[test]
    fn no_budget_claude_matrix_keys_carry_nonzero_explicit_caps() {
        let messages_cases: &[(&str, u64)] = &[
            ("claude-sonnet-5", 128_000),
            ("claude-opus-5", 128_000),
            ("claude-sonnet-4.5", 64_000),
            ("claude-sonnet-4.6", 128_000),
            ("claude-opus-4.6", 128_000),
            ("claude-opus-4.7", 128_000),
            ("claude-opus-4.8", 128_000),
            ("claude-sonnet-4-5", 64_000),
            ("claude-sonnet-4-6", 128_000),
            ("claude-opus-4-6", 128_000),
            ("claude-opus-4-7", 128_000),
            ("claude-opus-4-8", 128_000),
        ];
        for (model, expected) in messages_cases {
            let client = SamplingClient::new(SamplerConfig {
                model: model.to_string(),
                max_completion_tokens: None,
                api_backend: ApiBackend::Messages,
                ..minimal_config()
            })
            .expect("client should build");
            let mut request = ConversationRequest {
                model: Some(model.to_string()),
                max_output_tokens: None,
                ..Default::default()
            };
            client
                .apply_conversation_defaults(&mut request)
                .expect("defaults apply");
            let built = xai_grok_sampling_types::build_messages_request(&request);
            assert_eq!(
                built.max_tokens(),
                *expected as u32,
                "model {model}: the messages wire must carry a non-zero explicit cap"
            );
        }

        // The 2 opus-4.5 spellings on the responses wire: the 64K floor.
        for model in ["claude-opus-4.5", "claude-opus-4-5"] {
            let client = SamplingClient::new(SamplerConfig {
                model: model.to_string(),
                max_completion_tokens: None,
                api_backend: ApiBackend::Responses,
                ..minimal_config()
            })
            .expect("client should build");
            let mut request = ConversationRequest {
                model: Some(model.to_string()),
                max_output_tokens: None,
                ..Default::default()
            };
            client
                .apply_conversation_defaults(&mut request)
                .expect("defaults apply");
            let created: rs::CreateResponse = (&request).into();
            let json = serde_json::to_value(&created).expect("serialize");
            assert_eq!(
                json.get("max_output_tokens").and_then(|v| v.as_u64()),
                Some(64_000),
                "model {model}: no row in either spelling — the 64K floor \
                 must still be explicit on the responses wire"
            );
        }
    }

    #[test]
    fn apply_env_http_headers_resolves_trims_skips_and_overrides() {
        let mut map = IndexMap::new();
        map.insert("x-tenant-token".to_string(), "TENANT".to_string());
        map.insert("x-blank".to_string(), "BLANK".to_string());
        map.insert("x-missing".to_string(), "MISSING".to_string());
        map.insert("x-override".to_string(), "OVERRIDE".to_string());
        map.insert("x invalid".to_string(), "INVALID".to_string());

        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-override"),
            HeaderValue::from_static("static"),
        );

        apply_env_http_headers(
            &map,
            |var| match var {
                // Leading space and trailing newline exercise trimming
                "TENANT" => Some(" tenant-secret\n".to_string()),
                "BLANK" => Some("   ".to_string()),
                "OVERRIDE" => Some("from-env".to_string()),
                "INVALID" => Some("value".to_string()),
                _ => None,
            },
            &mut headers,
        );

        assert_eq!(headers.get("x-tenant-token").unwrap(), "tenant-secret");
        assert!(headers.get("x-blank").is_none());
        assert!(headers.get("x-missing").is_none());
        // A resolved env value overrides an existing header of the same name.
        assert_eq!(headers.get("x-override").unwrap(), "from-env");
        // An invalid header name is skipped rather than panicking.
        assert!(headers.get("x invalid").is_none());
    }

    #[test]
    fn endpoint_appends_path_before_a_base_url_query_without_configured_params() {
        let template =
            EndpointTemplate::new("https://gateway.example/v1?api-version=x", &IndexMap::new());
        let url = template.url_for_path("responses");
        assert!(
            url.starts_with("https://gateway.example/v1/responses?"),
            "url: {url}"
        );
        assert!(url.contains("api-version=x"), "url: {url}");
        assert!(!url.contains("x/responses"), "url: {url}");
    }

    #[test]
    fn messages_plus_anthropic_api_key_uses_x_api_key_and_not_authorization() {
        let cfg = SamplerConfig {
            api_key: Some("anthropic-key-abc123".to_string()),
            api_backend: ApiBackend::Messages,
            auth_scheme: AuthScheme::XApiKey,
            ..minimal_config()
        };
        let client = SamplingClient::new(cfg).expect("client should build");
        assert!(
            client
                .default_headers
                .get(HeaderName::from_static("x-api-key"))
                .is_some()
        );
        assert!(client.default_headers.get(AUTHORIZATION).is_none());
    }

    #[test]
    fn messages_plus_bearer_uses_authorization_and_not_x_api_key() {
        let cfg = SamplerConfig {
            api_key: Some("bearer-key-abc123".to_string()),
            api_backend: ApiBackend::Messages,
            auth_scheme: AuthScheme::Bearer,
            ..minimal_config()
        };
        let client = SamplingClient::new(cfg).expect("client should build");
        assert!(client.default_headers.get(AUTHORIZATION).is_some());
        assert!(
            client
                .default_headers
                .get(HeaderName::from_static("x-api-key"))
                .is_none()
        );
    }

    // Regression: a past change dropped User-Agent from sampling requests.
    #[test]
    fn sampling_client_always_has_user_agent() {
        let client = SamplingClient::new(minimal_config()).expect("build");
        assert!(client.default_headers.contains_key(USER_AGENT));
    }

    // Regression: a past change dropped HeaderInjector (traceparent) from sampling requests.
    #[test]
    fn header_injector_is_called_in_post() {
        #[derive(Debug)]
        struct TestInjector;
        impl crate::config::HeaderInjector for TestInjector {
            fn inject(&self, headers: &mut HeaderMap) {
                headers.insert(
                    HeaderName::from_static("traceparent"),
                    HeaderValue::from_static("00-test-trace-id-00"),
                );
            }
        }

        let mut config = minimal_config();
        config.header_injector = Some(std::sync::Arc::new(TestInjector));
        let client = SamplingClient::new(config).expect("build");
        let SentRequest { builder, .. } = client.post("http://localhost/test");
        let req = builder.build().expect("build request");
        assert!(
            req.headers().contains_key("traceparent"),
            "HeaderInjector should inject traceparent into post() requests"
        );
    }

    /// Nothing listens on port 1: each send fails right after the hook runs.
    #[tokio::test]
    async fn stream_span_adopts_request_traceparent_on_every_backend() {
        #[derive(Debug)]
        struct RecordingInjector(tokio::sync::mpsc::UnboundedSender<String>);
        impl crate::config::HeaderInjector for RecordingInjector {
            fn inject(&self, _headers: &mut HeaderMap) {}
            fn set_span_parent(&self, _span: &tracing::Span, traceparent: &str) {
                self.0
                    .send(traceparent.to_owned())
                    .expect("test receiver alive");
            }
        }

        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
        let injector = Arc::new(RecordingInjector(seen_tx));
        let traceparent = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let client = {
            let mut config = minimal_config();
            config.base_url = "http://127.0.0.1:1".to_string();
            config.header_injector = Some(injector);
            SamplingClient::new(config).expect("build")
        };
        let request = || ConversationRequest {
            items: vec![xai_grok_sampling_types::ConversationItem::user("hi")],
            traceparent: Some(traceparent.to_owned()),
            ..Default::default()
        };

        // Second registered dispatcher: other tests' threads cannot cache callsite interest as
        // `never` for this one.
        let _interest_pin = tracing::Dispatch::new(tracing_subscriber::Registry::default());
        let disabled =
            tracing::subscriber::set_default(tracing::subscriber::NoSubscriber::default());
        let refused = client.conversation_stream(request()).await;
        assert!(refused.is_err(), "chat completions: port 1 refuses");
        assert!(
            seen_rx.try_recv().is_err(),
            "a disabled span must not reach the hook"
        );
        drop(disabled);

        let _subscriber = tracing::subscriber::set_default(tracing_subscriber::Registry::default());
        let refused = client.conversation_stream(request()).await;
        assert!(refused.is_err(), "chat completions: port 1 refuses");
        let refused = client
            .conversation_stream_responses(request(), &mut None)
            .await;
        assert!(refused.is_err(), "responses: port 1 refuses");
        let refused = client.conversation_stream_messages(request()).await;
        assert!(refused.is_err(), "messages: port 1 refuses");

        let mut seen = Vec::new();
        while let Ok(tp) = seen_rx.try_recv() {
            seen.push(tp);
        }
        assert_eq!(vec![traceparent; 3], seen);
    }

    #[test]
    #[serial]
    fn user_agent_includes_origin_and_agent_product() {
        // UA-DEFAULT-1: pin the stock form explicitly — hermetic in both
        // builds (apex-deploy defaults the wire UA to the Apex form).
        let _apex_ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let origin = OriginClientInfo {
            product: "my-client".to_string(),
            version: Some("1.2.3".to_string()),
        };
        let ua = user_agent_string_for(&origin);
        assert!(ua.contains("my-client/1.2.3"));
        assert!(ua.contains(AGENT_PRODUCT));
    }

    #[test]
    #[serial]
    fn user_agent_omits_origin_version_when_absent() {
        // UA-DEFAULT-1: pin the stock form explicitly — hermetic in both
        // builds (apex-deploy defaults the wire UA to the Apex form).
        let _apex_ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let origin = OriginClientInfo {
            product: "my-client".to_string(),
            version: None,
        };
        let ua = user_agent_string_for(&origin);
        // No slash between product and the grok-shell agent product.
        assert!(ua.starts_with("my-client grok-shell/"));
    }

    #[test]
    #[serial]
    fn user_agent_collapses_when_origin_matches_agent() {
        // UA-DEFAULT-1: pin the stock form explicitly — hermetic in both
        // builds (apex-deploy defaults the wire UA to the Apex form).
        let _apex_ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let agent_version = xai_grok_version::VERSION.to_string();
        let origin = OriginClientInfo {
            product: AGENT_PRODUCT.to_string(),
            version: Some(agent_version.clone()),
        };
        let ua = user_agent_string_for(&origin);
        // Single product/version slot when the origin and agent match.
        assert!(ua.starts_with(&format!("{}/{}", AGENT_PRODUCT, agent_version)));
    }

    // UA-DEFAULT-1 (apex-ayl.126.3, extension): `APEX_UA` semantics for the
    // sampler's wire UA. The per-request insert in `build_request` sources
    // the UA only from this crate's `user_agent_string_for` mirror (no
    // client-level UA on the sampler's shared clients), so the mirror
    // carries the same build-default flip as
    // `xai_grok_http::UserAgent::render`. `#[serial]` + EnvGuard: the tests
    // mutate the process env and must serialize against any other
    // env-touching test in the binary.
    fn ua_env_apex_expected() -> String {
        let platform = PlatformInfo::current();
        format!(
            "Apex/apexai-{} ({}; {})",
            agent_version(),
            platform.os,
            platform.arch
        )
    }

    /// Unset `APEX_UA`: stock build stays stock (byte-identical pre-cut),
    /// apex-deploy build flips the wire UA to the Apex form (the
    /// zero-config cut).
    #[test]
    #[serial]
    fn user_agent_env_unset_uses_build_default() {
        let _apex_ua = xai_grok_test_support::EnvGuard::unset("APEX_UA");
        let origin = OriginClientInfo {
            product: "my-client".to_string(),
            version: Some("1.2.3".to_string()),
        };
        let ua = user_agent_string_for(&origin);
        #[cfg(feature = "apex-deploy")]
        assert_eq!(
            ua,
            ua_env_apex_expected(),
            "apex-deploy with APEX_UA unset must default the wire UA to the Apex form"
        );
        #[cfg(not(feature = "apex-deploy"))]
        {
            let platform = PlatformInfo::current();
            assert_eq!(
                ua,
                format!(
                    "my-client/1.2.3 {AGENT_PRODUCT}/{} ({}; {})",
                    agent_version(),
                    platform.os,
                    platform.arch
                ),
                "stock build with APEX_UA unset must stay stock"
            );
        }
    }

    /// Any other `APEX_UA` value (e.g. `"1"`): the build default applies,
    /// not the stock fallback. Pin for the ratified truth table's
    /// other-values row: without it, a future "tidy" rewriting the deploy
    /// arm as `== Ok("true") || env.is_err()` flips other-values Apex→stock
    /// in deploy builds and passes every other UA test.
    #[test]
    #[serial]
    fn user_agent_env_other_value_uses_build_default() {
        let _apex_ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "1");
        let origin = OriginClientInfo {
            product: "my-client".to_string(),
            version: Some("1.2.3".to_string()),
        };
        let ua = user_agent_string_for(&origin);
        #[cfg(feature = "apex-deploy")]
        assert_eq!(
            ua,
            ua_env_apex_expected(),
            "apex-deploy with APEX_UA=1 must take the build default (Apex), not the stock fallback"
        );
        #[cfg(not(feature = "apex-deploy"))]
        {
            let platform = PlatformInfo::current();
            assert_eq!(
                ua,
                format!(
                    "my-client/1.2.3 {AGENT_PRODUCT}/{} ({}; {})",
                    agent_version(),
                    platform.os,
                    platform.arch
                ),
                "stock build with APEX_UA=1 must stay stock (only the literal true selects Apex)"
            );
        }
    }

    /// Explicit `APEX_UA=true`: Apex form in both builds (unchanged).
    #[test]
    #[serial]
    fn user_agent_env_true_forces_apex_form_in_both_builds() {
        let _apex_ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "true");
        let origin = OriginClientInfo {
            product: "my-client".to_string(),
            version: Some("1.2.3".to_string()),
        };
        assert_eq!(
            user_agent_string_for(&origin),
            ua_env_apex_expected(),
            "explicit true selects the Apex form in both builds"
        );
    }

    /// Explicit `APEX_UA=false`: stock form in both builds (the new
    /// explicit escape).
    #[test]
    #[serial]
    fn user_agent_env_false_forces_stock_form_in_both_builds() {
        let _apex_ua = xai_grok_test_support::EnvGuard::set("APEX_UA", "false");
        let origin = OriginClientInfo {
            product: "my-client".to_string(),
            version: Some("1.2.3".to_string()),
        };
        let platform = PlatformInfo::current();
        assert_eq!(
            user_agent_string_for(&origin),
            format!(
                "my-client/1.2.3 {AGENT_PRODUCT}/{} ({}; {})",
                agent_version(),
                platform.os,
                platform.arch
            ),
            "explicit false is the stock-form escape in both builds"
        );
    }

    /// Counts callbacks for assertions in the tests below.
    #[derive(Default, Debug)]
    struct CountingCallback {
        invocations: std::sync::Mutex<Vec<(crate::attribution::SamplingConsumer, Option<String>)>>,
    }

    #[derive(Debug)]
    struct StaticBearerResolver(&'static str);

    impl crate::config::BearerResolver for StaticBearerResolver {
        fn current_bearer(&self) -> Option<String> {
            Some(self.0.to_string())
        }
    }

    impl crate::attribution::Auth401AttributionCallback for CountingCallback {
        fn record_401(
            &self,
            consumer: crate::attribution::SamplingConsumer,
            sent_bearer: Option<&str>,
        ) {
            self.invocations
                .lock()
                .unwrap()
                .push((consumer, sent_bearer.map(|s| s.to_string())));
        }
    }

    /// `post()` strips the `"Bearer "` scheme prefix off `Authorization` and captures the tail fragment (see `BEARER_SUFFIX_LEN`).
    #[test]
    fn post_captures_bearer_tail_for_openai_compat() {
        let cfg = SamplerConfig {
            api_key: Some("test-bearer-1234567890".to_string()),
            api_backend: ApiBackend::ChatCompletions,
            ..minimal_config()
        };
        let client = SamplingClient::new(cfg).expect("client should build");
        let SentRequest {
            sent_bearer: bearer,
            ..
        } = client.post("https://example.test/v1/chat/completions");
        assert_eq!(bearer.as_deref(), Some("r-1234567890"));
        assert_eq!(
            bearer.as_deref().map(str::len),
            Some(crate::attribution::BEARER_SUFFIX_LEN),
        );
    }

    /// `post()` captures `x-api-key` for Messages-API backends and keeps the value's tail fragment.
    #[test]
    fn post_captures_x_api_key_tail_for_messages() {
        let cfg = SamplerConfig {
            api_key: Some("anthropic-key-abc123".to_string()),
            api_backend: ApiBackend::Messages,
            auth_scheme: AuthScheme::XApiKey,
            ..minimal_config()
        };
        let client = SamplingClient::new(cfg).expect("client should build");
        let SentRequest {
            sent_bearer: bearer,
            ..
        } = client.post("https://example.test/v1/messages");
        assert_eq!(bearer.as_deref(), Some("c-key-abc123"));
        assert_eq!(
            bearer.as_deref().map(str::len),
            Some(crate::attribution::BEARER_SUFFIX_LEN),
        );
    }

    /// `post()` captures `None` when the request carries no auth header.
    #[test]
    fn post_captures_none_when_no_header() {
        let cfg = SamplerConfig {
            api_key: None,
            api_backend: ApiBackend::ChatCompletions,
            ..minimal_config()
        };
        let client = SamplingClient::new(cfg).expect("client should build");
        let SentRequest {
            sent_bearer: bearer,
            ..
        } = client.post("https://example.test/v1/chat/completions");
        assert!(bearer.is_none());
    }

    /// The race this design closes: a 401 triggers a recovery that rotates the resolver.
    /// A record-time re-read would then attribute a bearer the rejected request never carried.
    /// The attributed fragment must be the one captured when the request was built.
    #[test]
    fn post_capture_is_immune_to_resolver_rotation_after_build() {
        #[derive(Debug)]
        struct RotatingResolver(std::sync::Mutex<String>);
        impl crate::config::BearerResolver for RotatingResolver {
            fn current_bearer(&self) -> Option<String> {
                Some(self.0.lock().unwrap().clone())
            }
        }

        let resolver = std::sync::Arc::new(RotatingResolver(std::sync::Mutex::new(
            "rejected-token-oldtail1".to_string(),
        )));
        let cfg = SamplerConfig {
            api_key: None,
            api_backend: ApiBackend::Responses,
            bearer_resolver: Some(resolver.clone()),
            ..minimal_config()
        };
        let client = SamplingClient::new(cfg).expect("client should build");

        let SentRequest {
            sent_bearer: sent_at_build,
            ..
        } = client.post("https://example.test/v1/responses");
        // The 401 kicks recovery; the resolver rotates before the callback runs.
        *resolver.0.lock().unwrap() = "fresh-token-newtail99".to_string();

        assert_eq!(
            sent_at_build.as_deref(),
            Some("ken-oldtail1"),
            "attribution must describe the bearer the rejected request carried"
        );
        // A record-time re-read would report the rotated token, not the build-time capture.
        assert_eq!(
            client.current_sent_bearer_suffix().as_deref(),
            Some("en-newtail99"),
            "sanity: the build-time capture and a live re-read now differ"
        );
    }

    #[test]
    fn live_bearer_resolver_uses_authorization_for_messages_plus_bearer() {
        let cfg = SamplerConfig {
            api_key: Some("stale-bearer".to_string()),
            api_backend: ApiBackend::Messages,
            auth_scheme: AuthScheme::Bearer,
            bearer_resolver: Some(std::sync::Arc::new(StaticBearerResolver("fresh-bearer"))),
            ..minimal_config()
        };
        let client = SamplingClient::new(cfg).expect("client should build");
        let SentRequest { builder, .. } = client.post("https://example.test/v1/messages");
        let request = builder.build().expect("request should build");
        let auth = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        assert_eq!(auth, Some("Bearer fresh-bearer"));
        assert!(request.headers().get("x-api-key").is_none());
    }

    /// Regression: `api_key` seeds `default_headers` with `Authorization: Bearer ...`.
    /// With a `bearer_resolver` also set, `post()` must produce exactly one `Authorization` header on the wire.
    /// `RequestBuilder::header(AUTHORIZATION, ...)` appends rather than replaces, causing two identical headers and a 400 from cli-chat-proxy.
    #[test]
    fn post_emits_single_authorization_with_api_key_and_bearer_resolver() {
        let cfg = SamplerConfig {
            api_key: Some("stale-bearer".to_string()),
            api_backend: ApiBackend::Responses,
            auth_scheme: AuthScheme::Bearer,
            bearer_resolver: Some(std::sync::Arc::new(StaticBearerResolver("fresh-bearer"))),
            ..minimal_config()
        };
        let client = SamplingClient::new(cfg).expect("client should build");
        let SentRequest { builder, .. } = client.post("https://example.test/v1/responses");
        let request = builder.build().expect("request should build");
        let auth_count = request.headers().get_all(AUTHORIZATION).iter().count();
        assert_eq!(
            auth_count, 1,
            "expected exactly one Authorization header, got {auth_count}"
        );
        assert_eq!(
            request
                .headers()
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer fresh-bearer"),
        );
    }

    fn mss_u5_http_frames() -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
        use serde_json::json;
        let first = json!({"type":"char_location","cited_text":"known","document_index":0,
            "document_title":null,"start_char_index":0,"end_char_index":5,"file_id":"file_mss5"});
        let next = json!({"type":"web_search_result_location","cited_text":"web","encrypted_index":"opaque_mss5",
            "title":null,"url":"https://example.invalid/mss5"});
        let text = json!({"type":"text","text":"known + α","citations":[first,next]});
        let call = json!({"type":"server_tool_use","id":"srvtoolu_mss5_http","name":"tool_search_tool_bm25",
            "input":{"query":"read"},"caller":{"type":"direct","opaque":{"order":[2,1]}}});
        let result = json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_mss5_http",
            "content":{"type":"tool_search_tool_search_result","tool_references":[]}});
        let wire = vec![
            json!({"type":"ping"}),
            json!({"type":"message_start","message":{"id":"mss-u5-http","type":"message",
                "role":"assistant","model":"mss-fixture","content":[],"stop_reason":null,
                "usage":{"input_tokens":3,"output_tokens":0,"server_tool_use":{"web_search_requests":0,"web_fetch_requests":2},
                    "output_tokens_details":{"thinking_tokens":1}}}}),
            json!({"type":"content_block_start","index":3,"content_block":{"type":"text","text":"known","citations":[first]}}),
            json!({"type":"ping"}),
            json!({"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":" + α"}}),
            json!({"type":"content_block_delta","index":3,"delta":{"type":"citations_delta","citation":next}}),
            json!({"type":"content_block_stop","index":3}),
            json!({"type":"ping"}),
            json!({"type":"content_block_start","index":7,"content_block":call}),
            json!({"type":"content_block_stop","index":7}),
            json!({"type":"content_block_start","index":9,"content_block":result}),
            json!({"type":"content_block_stop","index":9}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":"done"},
                "usage":{"output_tokens":7,"server_tool_use":{"web_search_requests":1}}}),
            json!({"type":"ping"}),
            json!({"type":"message_stop"}),
        ];
        (wire, vec![text, call, result])
    }

    #[tokio::test]
    async fn mss_u5_http_known_citations_and_ping_complete() {
        use crate::events::SamplingEvent;
        use serde_json::json;
        let (wire, expected) = mss_u5_http_frames();
        let (attempt, output) = mss_http_capture(wire.clone()).await;
        let attempt = attempt.expect("MSS_U5_HTTP_KNOWN_CAPTURE");
        assert!(attempt.content == expected, "MSS_U5_HTTP_ORDERED_CAPTURE");
        let responses: Vec<_> = output
            .iter()
            .filter_map(|event| match event {
                SamplingEvent::Completed { response, .. } => Some(response),
                _ => None,
            })
            .collect();
        assert_eq!(responses.len(), 1, "MSS_U5_HTTP_KNOWN_COMPLETED");
        assert!(
            !output.iter().any(|event| matches!(
                event,
                SamplingEvent::Failed { .. } | SamplingEvent::ToolCallDelta { .. }
            )),
            "MSS_U5_HTTP_SERVER_ONLY_OUTCOME"
        );
        assert_eq!(responses[0].assistant_text(), "known + α");
        let usage = responses[0].usage.as_ref().unwrap();
        assert_eq!(
            (
                usage.prompt_tokens,
                usage.completion_tokens,
                usage.reasoning_tokens,
                usage.total_tokens
            ),
            (3, 7, 1, 10),
            "MSS_U5_HTTP_USAGE_ONCE"
        );
        assert_eq!(responses[0].stop_sequence.as_deref(), Some("done"));
        let original = json!({"model":"mss-fixture","messages":[{"role":"user","content":"read"}],
            "max_tokens":4096,"stream":true,"tools":[
                {"type":"tool_search_tool_bm25_20251119","name":"tool_search_tool_bm25"},
                {"name":"read","input_schema":{"type":"object"},"defer_loading":true}]});
        let request = serde_json::from_value(original.clone()).unwrap();
        let encoded =
            xai_grok_sampling_types::request_validation::validate_and_encode_messages_request(
                &request,
            )
            .unwrap();
        let body = crate::messages_continuation::ContinuationBody::new(encoded)
            .append(&attempt.content)
            .unwrap();
        let actual: serde_json::Value = serde_json::from_slice(body.encoded().as_bytes()).unwrap();
        let mut expected_body = original.clone();
        expected_body["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"assistant","content":expected}));
        assert!(
            actual == expected_body,
            "MSS_U5_HTTP_CONCRETE_APPEND_EQUALITY"
        );
        let (evidence, _, _) = mss_u4_http_observation(wire.clone()).await;
        let metadata = &evidence["messages_metadata"]["Observed"];
        assert_eq!(
            metadata["observations"].as_array().unwrap().len(),
            2,
            "MSS_U5_PING_ADDS_NO_METADATA_OBSERVATION"
        );
        assert_eq!(metadata["coverage"], "Complete");
        assert_eq!(
            metadata["finalized"]["usage"]["Value"]["server_tool_use"],
            json!({"web_search_requests":1,"web_fetch_requests":2}),
            "MSS_U5_HTTP_CUMULATIVE_FIELDS"
        );
        assert_eq!(metadata["finalized"]["usage"]["Value"]["output_tokens"], 7);
        assert_eq!(
            metadata["finalized"]["stop_sequence"],
            json!({"Value":"done"})
        );
        for (case, position, unknown) in [
            ("top", 2, json!({"type":"future_event","value":"liveness"})),
            (
                "block",
                2,
                json!({"type":"content_block_start","index":2,"content_block":{"type":"future_block"}}),
            ),
            (
                "delta",
                4,
                json!({"type":"content_block_delta","index":3,"delta":{"type":"future_delta"}}),
            ),
            (
                "singular",
                4,
                json!({"type":"content_block_delta","index":3,"delta":{"type":"citation_delta"}}),
            ),
            (
                "malformed-known",
                4,
                json!({"type":"content_block_delta","index":3,
                "delta":{"type":"citations_delta","citation":{"type":"char_location"}}}),
            ),
        ] {
            let mut malformed = wire.clone();
            malformed.insert(position, unknown);
            let (capture, events) = mss_http_capture(malformed).await;
            assert!(
                capture.is_err(),
                "MSS_U5_HTTP_UNKNOWN_NO_FAITHFUL_SUFFIX case={case}"
            );
            let failures: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    SamplingEvent::Failed { error, .. } => Some(error),
                    _ => None,
                })
                .collect();
            assert_eq!(failures.len(), 1, "MSS_U5_HTTP_UNKNOWN_FAILED case={case}");
            assert_eq!(
                failures[0].kind,
                crate::events::SamplingErrorKind::Serialization,
                "MSS_U5_HTTP_UNKNOWN_SERIALIZATION case={case}"
            );
            assert!(!failures[0].is_retryable);
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, SamplingEvent::Completed { .. }))
            );
        }
        use tracing::instrument::WithSubscriber;
        use tracing_subscriber::prelude::*;
        #[derive(Clone)]
        struct PingTiming(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
        struct OutcomeVisitor<'a>(&'a mut Vec<String>);
        impl tracing::field::Visit for OutcomeVisitor<'_> {
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "ttft_outcome" {
                    self.0.push(value.to_owned());
                }
            }
        }
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for PingTiming {
            fn on_record(
                &self,
                _: &tracing::span::Id,
                values: &tracing::span::Record<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                values.record(&mut OutcomeVisitor(&mut self.0.lock().unwrap()));
            }
        }
        let outcomes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(PingTiming(outcomes.clone()));
        let (capture, events) =
            mss_http_capture(vec![json!({"type":"ping"}), json!({"type":"ping"})])
                .with_subscriber(subscriber)
                .await;
        assert!(capture.is_err(), "MSS_U5_HTTP_PING_ONLY_NO_FAITHFUL_SUFFIX");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, SamplingEvent::Completed { .. }))
        );
        assert_eq!(
            *outcomes.lock().unwrap(),
            vec!["end_of_stream".to_owned()],
            "MSS_U5_HTTP_PING_TTFT_NO_CONTENT_PROGRESS"
        );
    }

    #[tokio::test]
    async fn mss_u2_http_citations_reach_capture() {
        use crate::events::SamplingEvent;
        use serde_json::json;
        let citations = [
            json!({"type":"char_location","cited_text":"char α","document_index":0,"document_title":null,
                "start_char_index":0,"end_char_index":4,"file_id":"file_http_α","extra":{"keep":true}}),
            json!({"type":"page_location","cited_text":"page","document_index":1,"document_title":"PDF",
                "start_page_number":1,"end_page_number":2,"file_id":null}),
            json!({"type":"content_block_location","cited_text":"blocks","document_index":2,"document_title":null,
                "start_block_index":1,"end_block_index":3,"file_id":"file_http_blocks"}),
            json!({"type":"web_search_result_location","cited_text":"web","encrypted_index":"opaque_http_α\\\"",
                "title":null,"url":"https://example.invalid/web"}),
            json!({"type":"search_result_location","cited_text":"search","search_result_index":3,
                "source":"https://example.invalid/source","title":null,"start_block_index":0,"end_block_index":1}),
        ];
        for presence in [
            None,
            Some(json!(null)),
            Some(json!([])),
            Some(json!([citations[0]])),
        ] {
            let mut first = json!({"type":"text","text":"first α"});
            if let Some(presence) = presence {
                first["citations"] = presence;
            }
            let second = json!({"type":"text","text":"second","citations":null});
            let server = json!({"type":"server_tool_use","id":"srvtoolu_u2_http","name":"tool_search_tool_bm25",
                "input":{"query":"read"},"caller":{"type":"direct","opaque":"kept"}});
            let result = json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_u2_http",
                "content":{"type":"tool_search_tool_search_result","tool_references":[]}});
            let mut wire = vec![
                json!({"type":"message_start","message":{"id":"msg_u2_http","type":"message",
                "role":"assistant","model":"mss-fixture","content":[],"stop_reason":null,
                "usage":{"input_tokens":3,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":3,"content_block":first}),
                json!({"type":"content_block_start","index":11,"content_block":second}),
            ];
            for (ordinal, index) in [(0, 3), (3, 11), (1, 3), (2, 11), (4, 3)] {
                wire.push(json!({"type":"content_block_delta","index":index,
                    "delta":{"type":"citations_delta","citation":citations[ordinal]}}));
            }
            wire.extend([json!({"type":"content_block_stop","index":11}),
                json!({"type":"content_block_stop","index":3}),
                json!({"type":"content_block_start","index":20,"content_block":server}),
                json!({"type":"content_block_stop","index":20}),
                json!({"type":"content_block_start","index":21,"content_block":result}),
                json!({"type":"content_block_stop","index":21}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}),
                json!({"type":"message_stop"})]);
            let mut expected_first = first
                .get("citations")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            expected_first.extend([
                citations[0].clone(),
                citations[1].clone(),
                citations[4].clone(),
            ]);
            first["citations"] = json!(expected_first);
            let expected_second =
                json!({"type":"text","text":"second","citations":[citations[3],citations[2]]});
            let expected = vec![first, expected_second, server, result];
            let (attempt, output) = mss_http_capture(wire).await;
            let attempt = attempt.expect("MSS_U2_HTTP_CITATIONS_CAPTURE");
            assert_eq!(attempt.content, expected, "MSS_U2_HTTP_CITATIONS_EXACT");
            let typed: Vec<xai_grok_sampling_types::messages::ContentBlock> =
                serde_json::from_value(json!(attempt.content)).unwrap();
            assert_eq!(serde_json::to_value(typed).unwrap(), json!(expected));
            assert!(
                !output
                    .iter()
                    .any(|event| matches!(event, SamplingEvent::ToolCallDelta { .. }))
            );
        }
    }

    async fn mss_u3_http_evidence(
        wire: Vec<serde_json::Value>,
    ) -> (serde_json::Value, Vec<crate::events::SamplingEvent>) {
        use futures_util::{StreamExt, stream};
        use std::time::Duration;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let data = wire
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        let chunks: Vec<Bytes> = data
            .as_bytes()
            .chunks(5)
            .map(Bytes::copy_from_slice)
            .collect();
        let app = Router::new().route(
            "/v1/messages",
            post(move || {
                let chunks = chunks.clone();
                async move {
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from_stream(stream::iter(
                            chunks.into_iter().map(Ok::<_, std::convert::Infallible>),
                        )))
                        .unwrap()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = SamplingClient::new(SamplerConfig {
            base_url: format!("http://{address}/v1"),
            api_backend: ApiBackend::Messages,
            model: "mss-fixture".to_owned(),
            max_retries: Some(0),
            max_completion_tokens: Some(4096),
            ..minimal_config()
        })
        .unwrap();
        let request = MessagesRequestWrapper::new(
            serde_json::from_value(serde_json::json!({
            "model":"mss-fixture","messages":[{"role":"user","content":"read"}],
            "max_tokens":4096,"stream":true}))
            .unwrap(),
        );
        let (frames, _) = client
            .create_message_stream_with_carrier(
                request,
                None,
                None,
                client.inactive_native_history(),
            )
            .await
            .unwrap();
        let lease = NativeCaptureLease::issue(
            "mss-u3-http-lineage".into(),
            "mss-u3-http".into(),
            1,
            1,
            NATIVE_SOURCE_BYTES,
        );
        let mut capture = crate::messages_continuation::AttemptCapture::passive(lease);
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            crate::stream::messages::stream_messages_tracked(
                frames,
                None,
                crate::types::RequestId::from("mss-u3-http"),
                Duration::from_secs(10),
                Some(&mut capture),
            )
            .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        server.abort();
        let _ = server.await;
        let status = if output
            .iter()
            .any(|event| matches!(event, crate::events::SamplingEvent::Completed { .. }))
        {
            NativeResponseStatus::Accepted
        } else {
            NativeResponseStatus::PartialTerminal(NativeUnavailable::Failed)
        };
        let evidence = capture
            .seal_native(1, status, true, 1, None)
            .expect("MSS_U3_HTTP_REAL_SEAL");
        (serde_json::to_value(evidence).unwrap(), output)
    }

    #[tokio::test]
    async fn mss_u3_http_usage_reaches_capture() {
        use crate::events::SamplingEvent;
        use serde_json::json;
        let server = json!({"type":"server_tool_use","id":"srvtoolu_u3_http","name":"tool_search_tool_bm25","input":{}});
        let result = json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_u3_http",
            "content":{"type":"tool_search_tool_search_result","tool_references":[]}});
        let wire = vec![
            json!({"type":"message_start","message":{"id":"msg_u3_http","type":"message",
            "role":"assistant","model":"mss-fixture","content":[],"stop_reason":null,
            "usage":{"input_tokens":3,"output_tokens":0,"server_tool_use":{"web_search_requests":1,"web_fetch_requests":2}}}}),
            json!({"type":"content_block_start","index":2,"content_block":server}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"content_block_start","index":9,"content_block":result}),
            json!({"type":"content_block_stop","index":9}),
            json!({"type":"message_delta","delta":{},"usage":{"output_tokens":2,"server_tool_use":{"web_search_requests":3}}}),
            json!({"type":"message_delta","delta":{},"usage":{"output_tokens":4,"server_tool_use":{"web_fetch_requests":4}}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ];
        let (evidence, output) = mss_u3_http_evidence(wire.clone()).await;
        let metadata = &evidence["messages_metadata"]["Observed"];
        assert!(metadata.is_object(), "MSS_U3_HTTP_FINAL_HANDOFF");
        assert_eq!(
            metadata["finalized"]["usage"],
            json!({"Value":{"input_tokens":3,"output_tokens":7,
            "server_tool_use":{"web_search_requests":3,"web_fetch_requests":4}}})
        );
        assert_eq!(metadata["observations"].as_array().unwrap().len(), 4);
        assert_eq!(metadata["coverage"], "Complete");
        assert_eq!(
            output
                .iter()
                .filter(|event| matches!(event, SamplingEvent::Completed { .. }))
                .count(),
            1
        );
        let mut partial = wire[..wire.len() - 2].to_vec();
        partial.push(json!({"type":"message_delta","delta":{},
            "usage":{"server_tool_use":{"web_search_requests":999}}}));
        let (evidence, output) = mss_u3_http_evidence(partial).await;
        let metadata = &evidence["messages_metadata"]["Observed"];
        assert_eq!(metadata["observations"].as_array().unwrap().len(), 3);
        assert_eq!(metadata["finalized"]["usage"]["Value"]["output_tokens"], 4);
        assert_eq!(metadata["finalized"]["terminal_observation"], json!(null));
        assert_eq!(metadata["coverage"], json!({"Partial":{"reason":"Failed"}}));
        assert_eq!(evidence["status"], json!({"PartialTerminal":"Failed"}));
        assert!(
            !output
                .iter()
                .any(|event| matches!(event, SamplingEvent::Completed { .. }))
        );
    }

    async fn mss_u4_http_observation(
        wire: Vec<serde_json::Value>,
    ) -> (
        serde_json::Value,
        Vec<crate::events::SamplingEvent>,
        Vec<serde_json::Value>,
    ) {
        use futures_util::{StreamExt, stream};
        use std::time::Duration;
        use xai_grok_sampling_types::conversation::native_search_history::*;
        let data = wire
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        let chunks: Vec<Bytes> = data
            .as_bytes()
            .chunks(3)
            .map(Bytes::copy_from_slice)
            .collect();
        let app = Router::new().route(
            "/v1/messages",
            post(move || {
                let chunks = chunks.clone();
                async move {
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from_stream(stream::iter(
                            chunks.into_iter().map(Ok::<_, std::convert::Infallible>),
                        )))
                        .unwrap()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = SamplingClient::new(SamplerConfig {
            base_url: format!("http://{address}/v1"),
            api_backend: ApiBackend::Messages,
            model: "mss-fixture".into(),
            max_retries: Some(0),
            max_completion_tokens: Some(4096),
            ..minimal_config()
        })
        .unwrap();
        let request = MessagesRequestWrapper::new(
            serde_json::from_value(serde_json::json!({
            "model":"mss-fixture","messages":[{"role":"user","content":"read"}],
            "max_tokens":4096,"stream":true}))
            .unwrap(),
        );
        let (frames, _) = client
            .create_message_stream_with_carrier(
                request,
                None,
                None,
                client.inactive_native_history(),
            )
            .await
            .unwrap();
        let typed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = typed.clone();
        let frames = frames
            .inspect(move |frame| {
                if let Ok(frame) = frame {
                    observed
                        .lock()
                        .unwrap()
                        .push(serde_json::to_value(&frame.event).unwrap());
                }
            })
            .boxed();
        let mut capture =
            crate::messages_continuation::AttemptCapture::passive(NativeCaptureLease::issue(
                "mss-u4-http-lineage".into(),
                "mss-u4-http".into(),
                1,
                1,
                NATIVE_SOURCE_BYTES,
            ));
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            crate::stream::messages::stream_messages_tracked(
                frames,
                None,
                crate::types::RequestId::from("mss-u4-http"),
                Duration::from_secs(10),
                Some(&mut capture),
            )
            .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        server.abort();
        let _ = server.await;
        let status = if output
            .iter()
            .any(|event| matches!(event, crate::events::SamplingEvent::Completed { .. }))
        {
            NativeResponseStatus::Accepted
        } else {
            NativeResponseStatus::PartialTerminal(NativeUnavailable::Failed)
        };
        let evidence = capture.seal_native(1, status, true, 1, None).unwrap();
        let typed = typed.lock().unwrap().clone();
        (serde_json::to_value(evidence).unwrap(), output, typed)
    }

    #[tokio::test]
    async fn mss_u4_http_terminal_metadata_reaches_capture() {
        use crate::events::SamplingEvent;
        use serde_json::json;
        let details = json!({"type":null,"category":"terminal","explanation":"ordinary-terminal",
            "resumable":false,"fallback_has_prefill_claim":true,"opaque":{"empty":[],"null":null}});
        let wire = vec![
            json!({"type":"message_start","message":{"id":"mss-u4-http","type":"message",
            "role":"assistant","model":"mss-fixture","content":[],"stop_reason":null,
            "stop_details":{"explanation":"start-only"},"usage":{"input_tokens":3,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"server_tool_use",
                "id":"srvtoolu_u4_http","name":"tool_search_tool_bm25","input":{}}}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"content_block_start","index":9,"content_block":{"type":"tool_search_tool_result",
                "tool_use_id":"srvtoolu_u4_http","content":{"type":"tool_search_tool_search_result","tool_references":[]}}}),
            json!({"type":"content_block_stop","index":9}),
            json!({"type":"message_delta","delta":{"stop_details":{"explanation":"nonterminal-only"},
                "stop_sequence":"nonterminal-only"},"usage":{"output_tokens":2}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null,
                "stop_details":details},"usage":{"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ];
        let (evidence, output, typed) = mss_u4_http_observation(wire.clone()).await;
        assert_eq!(
            typed[6]["delta"], wire[6]["delta"],
            "MSS_U4_FRAGMENTED_HTTP_TYPED_TERMINAL"
        );
        let metadata = &evidence["messages_metadata"]["Observed"];
        assert_eq!(
            metadata["finalized"]["stop_details"],
            json!({"Value":details}),
            "MSS_U4_HTTP_FINAL_STOP_HANDOFF"
        );
        assert_eq!(
            metadata["finalized"]["stop_reason"],
            json!({"Value":"end_turn"})
        );
        assert_eq!(metadata["finalized"]["stop_sequence"], "Null");
        assert_eq!(metadata["observations"].as_array().unwrap().len(), 3);
        assert_eq!(metadata["coverage"], "Complete");
        let responses: Vec<_> = output
            .iter()
            .filter_map(|event| match event {
                SamplingEvent::Completed { response, .. } => Some(response),
                _ => None,
            })
            .collect();
        assert_eq!(responses.len(), 1);
        assert_eq!(
            responses[0].stop_sequence, None,
            "MSS_U4_HTTP_TERMINAL_SEQUENCE_REPLACES"
        );
        assert_eq!(
            responses[0].stop_message.as_deref(),
            Some("ordinary-terminal")
        );
        assert!(
            !output
                .iter()
                .any(|event| matches!(event, SamplingEvent::Failed { .. }))
        );
        assert!(
            !output
                .iter()
                .any(|event| matches!(event, SamplingEvent::ToolCallDelta { .. }))
        );
    }

    async fn mss_http_capture(
        wire: Vec<serde_json::Value>,
    ) -> (
        std::result::Result<
            crate::messages_continuation::CompletedAttempt,
            crate::messages_continuation::CaptureError,
        >,
        Vec<crate::events::SamplingEvent>,
    ) {
        use futures_util::{StreamExt, stream};
        use std::time::Duration;
        let bytes = wire
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        let chunks: Vec<Bytes> = bytes
            .as_bytes()
            .chunks(7)
            .map(Bytes::copy_from_slice)
            .collect();
        let app = Router::new().route(
            "/v1/messages",
            post(move || {
                let chunks = chunks.clone();
                async move {
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from_stream(stream::iter(
                            chunks.into_iter().map(Ok::<_, std::convert::Infallible>),
                        )))
                        .unwrap()
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = SamplingClient::new(SamplerConfig {
            base_url: format!("http://{address}/v1"),
            api_backend: ApiBackend::Messages,
            model: "mss-fixture".to_owned(),
            max_completion_tokens: Some(4096),
            max_retries: Some(0),
            ..minimal_config()
        })
        .unwrap();
        let request = MessagesRequestWrapper::new(
            serde_json::from_value(serde_json::json!({
            "model":"mss-fixture","messages":[{"role":"user","content":"read"}],
            "max_tokens":4096,"stream":true}))
            .unwrap(),
        );
        let (frames, _) = client
            .create_message_stream_with_carrier(
                request,
                None,
                None,
                client.inactive_native_history(),
            )
            .await
            .unwrap();
        let mut capture = crate::messages_continuation::AttemptCapture::default();
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            crate::stream::messages::stream_messages_tracked(
                frames,
                None,
                crate::types::RequestId::from("mss-http"),
                Duration::from_secs(10),
                Some(&mut capture),
            )
            .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
        server.abort();
        let _ = server.await;
        (
            capture.completed.ok_or(
                capture
                    .failure
                    .unwrap_or(crate::messages_continuation::CaptureError::IncompleteStream),
            ),
            output,
        )
    }

    #[tokio::test]
    async fn mss_u1_http_caller_reaches_capture() {
        use crate::events::SamplingEvent;
        use serde_json::json;
        for with_client in [false, true] {
            let server = json!({"type":"server_tool_use","id":"srvtoolu_mss_http",
                "name":"tool_search_tool_bm25","input":{"query":"read α"},
                "caller":{"type":"direct","opaque":[null,"exact"]}});
            let result = json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_mss_http",
                "content":{"type":"tool_search_tool_search_result","tool_references":[]}});
            let mut expected = vec![server.clone(), result.clone()];
            let mut start_server = server;
            start_server["input"] = json!({});
            let mut wire = vec![
                json!({"type":"message_start","message":{
                    "id":"msg_mss_http","type":"message","role":"assistant","model":"mss-fixture",
                    "content":[],"stop_reason":null,"usage":{"input_tokens":3,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":2,"content_block":start_server}),
                json!({"type":"content_block_delta","index":2,"delta":{
                    "type":"input_json_delta","partial_json":"{\"query\":\"read "}}),
                json!({"type":"content_block_delta","index":2,"delta":{
                    "type":"input_json_delta","partial_json":"α\"}"}}),
                json!({"type":"content_block_stop","index":2}),
                json!({"type":"content_block_start","index":8,"content_block":result}),
                json!({"type":"content_block_stop","index":8}),
            ];
            if with_client {
                let client = json!({"type":"tool_use","id":"client_mss_http","name":"read",
                    "input":{"path":"a"},"caller":{"type":"direct","opaque":"client"}});
                expected.push(client.clone());
                wire.extend([
                    json!({"type":"content_block_start","index":9,"content_block":client}),
                    json!({"type":"content_block_stop","index":9}),
                ]);
            }
            wire.extend([
                json!({"type":"message_delta","delta":{
                    "stop_reason":if with_client { "tool_use" } else { "end_turn" }},
                    "usage":{"output_tokens":7}}),
                json!({"type":"message_stop"}),
            ]);
            let (attempt, output) = mss_http_capture(wire).await;
            let attempt = attempt.expect("MSS_U1_FRAGMENTED_HTTP_CALLER_CAPTURE");
            assert_eq!(attempt.content, expected, "MSS_U1_HTTP_EXACT_CALLER");
            let displayed: Vec<_> = output
                .iter()
                .filter_map(|event| match event {
                    SamplingEvent::MessagesToolSearchDisplay { item, .. } => {
                        Some(item.raw().clone())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(displayed, expected[..2], "MSS_U1_HTTP_DISCOVERY_CALLER");
            let ids: Vec<_> = output
                .iter()
                .filter_map(|event| match event {
                    SamplingEvent::ToolCallDelta { id: Some(id), .. } => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                ids,
                if with_client {
                    vec!["client_mss_http"]
                } else {
                    vec![]
                }
            );
            assert_eq!(
                output
                    .iter()
                    .filter(|event| matches!(event, SamplingEvent::Completed { .. }))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn live_bearer_resolver_uses_x_api_key_for_messages_plus_anthropic_api_key() {
        let cfg = SamplerConfig {
            api_key: Some("stale-anthropic".to_string()),
            api_backend: ApiBackend::Messages,
            auth_scheme: AuthScheme::XApiKey,
            bearer_resolver: Some(std::sync::Arc::new(StaticBearerResolver("fresh-anthropic"))),
            ..minimal_config()
        };
        let client = SamplingClient::new(cfg).expect("client should build");
        let SentRequest { builder, .. } = client.post("https://example.test/v1/messages");
        let request = builder.build().expect("request should build");
        let api_key = request
            .headers()
            .get("x-api-key")
            .and_then(|v| v.to_str().ok());
        assert_eq!(api_key, Some("fresh-anthropic"));
        assert!(request.headers().get(AUTHORIZATION).is_none());
    }

    /// The callback receives the `post()`-captured fragment only; the full bearer never crosses the crate boundary.
    #[test]
    fn record_401_attribution_invokes_callback_with_captured_bearer() {
        let cb = std::sync::Arc::new(CountingCallback::default());
        let cb_dyn: crate::attribution::SharedAttributionCallback = cb.clone();
        let cfg = SamplerConfig {
            api_key: Some("the-bearer-1234567890-extra-tail".to_string()),
            api_backend: ApiBackend::ChatCompletions,
            attribution_callback: Some(cb_dyn),
            bearer_resolver: None,
            ..minimal_config()
        };
        let client = SamplingClient::new(cfg).expect("client should build");
        let SentRequest { sent_bearer, .. } =
            client.post("https://example.test/v1/chat/completions");
        client.record_401_attribution(
            crate::attribution::SamplingConsumer::ChatCompletionsStream,
            sent_bearer.as_deref(),
        );
        let calls = cb.invocations.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            nth(&calls, 0).0,
            crate::attribution::SamplingConsumer::ChatCompletionsStream
        );
        assert_eq!(nth(&calls, 0).1.as_deref(), Some("0-extra-tail"));
        assert_eq!(
            nth(&calls, 0).1.as_deref().map(str::len),
            Some(crate::attribution::BEARER_SUFFIX_LEN),
        );
    }

    /// When a bearer_resolver is wired but returns `None`, attribution must report no sent bearer (not the construction-time default header seed).
    #[test]
    fn bearer_resolver_none_attribution_ignores_default_headers() {
        #[derive(Debug)]
        struct EmptyResolver;
        impl crate::config::BearerResolver for EmptyResolver {
            fn current_bearer(&self) -> Option<String> {
                None
            }
        }

        let cfg = SamplerConfig {
            api_key: Some("stale-seed-token".to_string()),
            api_backend: ApiBackend::Responses,
            bearer_resolver: Some(std::sync::Arc::new(EmptyResolver)),
            ..minimal_config()
        };
        let client = SamplingClient::new(cfg).expect("client should build");
        assert_eq!(
            client.current_sent_bearer_suffix(),
            None,
            "resolver None must not attribute a stripped default seed"
        );
    }

    /// A wired bearer_resolver that returns `None` means a hard-expired session with no live access token.
    /// Default Authorization / x-api-key must be stripped so a stale seed key cannot ride the wire.
    #[test]
    fn bearer_resolver_none_strips_default_authorization() {
        #[derive(Debug)]
        struct EmptyResolver;
        impl crate::config::BearerResolver for EmptyResolver {
            fn current_bearer(&self) -> Option<String> {
                None
            }
        }

        let cfg = SamplerConfig {
            api_key: Some("stale-token".to_string()),
            api_backend: ApiBackend::Responses,
            bearer_resolver: Some(std::sync::Arc::new(EmptyResolver)),
            ..minimal_config()
        };
        let client = SamplingClient::new(cfg).expect("client should build");
        let SentRequest {
            builder,
            sent_bearer: sent,
        } = client.post("https://example.test/v1/responses");
        let request = builder.body("").build().expect("request should build");
        assert_eq!(sent, None, "capture must agree: nothing was sent");
        assert!(
            request.headers().get(AUTHORIZATION).is_none(),
            "stale default Authorization must not be sent when resolver is empty"
        );
    }

    /// `response.completed` carrying `usage.context_details.{input_tokens, output_tokens}` rewrites `usage.total_tokens` in place.
    /// The new value is the live context length (`ctx.input + ctx.output`).
    /// Billing fields stay on the wire's cumulative values.
    #[test]
    fn deserialize_response_event_overrides_total_tokens_from_context_details() {
        let sse = r#"{
            "type": "response.completed",
            "sequence_number": 0,
            "response": {
                "id": "resp_1",
                "object": "response",
                "created_at": 0,
                "model": "grok-build",
                "status": "completed",
                "output": [],
                "usage": {
                    "input_tokens": 6003,
                    "input_tokens_details": { "cached_tokens": 1984 },
                    "output_tokens": 711,
                    "output_tokens_details": { "reasoning_tokens": 388 },
                    "total_tokens": 6714,
                    "context_details": {
                        "input_tokens": 5022,
                        "output_tokens": 571
                    }
                }
            }
        }"#;
        let event = deserialize_response_event(sse).expect("parse");
        let rs::ResponseStreamEvent::ResponseCompleted(e) = event else {
            panic!("expected ResponseCompleted");
        };
        let usage = e.response.usage.expect("usage present");
        // Billing fields stay cumulative, unchanged by context_details
        assert_eq!(usage.input_tokens, 6003);
        assert_eq!(usage.output_tokens, 711);
        assert_eq!(usage.input_tokens_details.cached_tokens, 1984);
        assert_eq!(usage.output_tokens_details.reasoning_tokens, 388);
        // total_tokens is rewritten to ctx.input + ctx.output (5022 + 571), not the wire's cumulative total (6714)
        assert_eq!(usage.total_tokens, 5_593);
    }

    /// Third-party OpenAI-compatible gateways (LiteLLM, Vertex passthrough) omit `sequence_number`,
    /// which async_openai declares as a required field. The sanitize path synthesizes one so the
    /// event still reaches the stream transform instead of failing the turn.
    #[test]
    fn deserialize_response_event_defaults_missing_sequence_number() {
        let sse = r#"{
            "type": "response.output_text.delta",
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "delta": "hello"
        }"#;
        let event = deserialize_response_event(sse).expect("parse without sequence_number");
        let rs::ResponseStreamEvent::ResponseOutputTextDelta(e) = event else {
            panic!("expected ResponseOutputTextDelta");
        };
        assert_eq!(e.sequence_number, 0);
        assert_eq!(e.delta, "hello");
        assert_eq!(e.item_id, "msg_1");
    }

    /// A terminal event missing `sequence_number` is repaired *and* still gets the
    /// `context_details` -> `total_tokens` rewrite; the sanitize retry must not skip the overrides.
    #[test]
    fn deserialize_response_event_defaults_sequence_number_on_terminal_event() {
        let sse = r#"{
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "object": "response",
                "created_at": 0,
                "model": "grok-build",
                "status": "completed",
                "output": [],
                "usage": {
                    "input_tokens": 6003,
                    "input_tokens_details": { "cached_tokens": 1984 },
                    "output_tokens": 711,
                    "output_tokens_details": { "reasoning_tokens": 388 },
                    "total_tokens": 6714,
                    "context_details": {
                        "input_tokens": 5022,
                        "output_tokens": 571
                    }
                }
            }
        }"#;
        let event = deserialize_response_event(sse).expect("parse without sequence_number");
        let rs::ResponseStreamEvent::ResponseCompleted(e) = event else {
            panic!("expected ResponseCompleted");
        };
        assert_eq!(e.sequence_number, 0);
        let usage = e.response.usage.expect("usage present");
        assert_eq!(usage.total_tokens, 5_593);
    }

    /// A present `sequence_number` is never clobbered by the default.
    #[test]
    fn deserialize_response_event_preserves_present_sequence_number() {
        let sse = r#"{
            "type": "response.output_text.delta",
            "sequence_number": 42,
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "delta": "hi"
        }"#;
        let event = deserialize_response_event(sse).expect("parse");
        let rs::ResponseStreamEvent::ResponseOutputTextDelta(e) = event else {
            panic!("expected ResponseOutputTextDelta");
        };
        assert_eq!(e.sequence_number, 42);
    }

    /// LiteLLM's responses-compat synthesis omits `summary_index` on reasoning-summary frames
    /// (OpenAI always sends it), and `async_openai` declares the field as required on exactly the
    /// four summary event structs. Without the sanitize-path default the first such frame fails to
    /// deserialize and the whole turn dies with
    /// `serialization error: missing field 'summary_index'`. The wire shape below is the verbatim
    /// AT-AZ-VXG-r2 frame: type/item_id/output_index/delta/model — NO `sequence_number`,
    /// NO `summary_index`.
    #[test]
    fn deserialize_response_event_defaults_missing_summary_index_on_delta() {
        let sse = r#"{
            "type": "response.reasoning_summary_text.delta",
            "item_id": "reasoning_item_1",
            "output_index": 0,
            "delta": "a thought",
            "model": "gemini-3.5-flash"
        }"#;
        let event = deserialize_response_event(sse).expect("parse without summary_index");
        let rs::ResponseStreamEvent::ResponseReasoningSummaryTextDelta(e) = event else {
            panic!("expected ResponseReasoningSummaryTextDelta");
        };
        assert_eq!(e.summary_index, 0);
        assert_eq!(e.sequence_number, 0);
        assert_eq!(e.delta, "a thought");
    }

    /// A `.text.done` frame with `sequence_number` present but `summary_index` absent: the default
    /// engages without touching the supplied sequence number.
    #[test]
    fn deserialize_response_event_defaults_missing_summary_index_on_text_done() {
        let sse = r#"{
            "type": "response.reasoning_summary_text.done",
            "sequence_number": 4,
            "item_id": "reasoning_item_1",
            "output_index": 0,
            "text": "a thought"
        }"#;
        let event = deserialize_response_event(sse).expect("parse without summary_index");
        let rs::ResponseStreamEvent::ResponseReasoningSummaryTextDone(e) = event else {
            panic!("expected ResponseReasoningSummaryTextDone");
        };
        assert_eq!(e.summary_index, 0);
        assert_eq!(e.sequence_number, 4);
        assert_eq!(e.text, "a thought");
    }

    /// A `.part.added` frame with the full part shape but no `summary_index`: defaulted to 0,
    /// part content intact.
    #[test]
    fn deserialize_response_event_defaults_missing_summary_index_on_part_added() {
        let sse = r#"{
            "type": "response.reasoning_summary_part.added",
            "sequence_number": 3,
            "item_id": "reasoning_item_1",
            "output_index": 0,
            "part": { "type": "summary_text", "text": "a thought" }
        }"#;
        let event = deserialize_response_event(sse).expect("parse without summary_index");
        let rs::ResponseStreamEvent::ResponseReasoningSummaryPartAdded(e) = event else {
            panic!("expected ResponseReasoningSummaryPartAdded");
        };
        assert_eq!(e.summary_index, 0);
        assert_eq!(
            e.part,
            rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                text: "a thought".to_owned()
            })
        );
    }

    /// A `.part.done` frame with the full part shape but no `summary_index`: defaulted to 0,
    /// part content intact.
    #[test]
    fn deserialize_response_event_defaults_missing_summary_index_on_part_done() {
        let sse = r#"{
            "type": "response.reasoning_summary_part.done",
            "sequence_number": 3,
            "item_id": "reasoning_item_1",
            "output_index": 0,
            "part": { "type": "summary_text", "text": "a thought" }
        }"#;
        let event = deserialize_response_event(sse).expect("parse without summary_index");
        let rs::ResponseStreamEvent::ResponseReasoningSummaryPartDone(e) = event else {
            panic!("expected ResponseReasoningSummaryPartDone");
        };
        assert_eq!(e.summary_index, 0);
        assert_eq!(
            e.part,
            rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                text: "a thought".to_owned()
            })
        );
    }

    /// A present `summary_index` is never clobbered by the default (regression guard: passes
    /// before and after the cut).
    #[test]
    fn deserialize_response_event_preserves_present_summary_index() {
        let sse = r#"{
            "type": "response.reasoning_summary_text.delta",
            "sequence_number": 1,
            "item_id": "reasoning_item_1",
            "output_index": 0,
            "summary_index": 2,
            "delta": "hi"
        }"#;
        let event = deserialize_response_event(sse).expect("parse");
        let rs::ResponseStreamEvent::ResponseReasoningSummaryTextDelta(e) = event else {
            panic!("expected ResponseReasoningSummaryTextDelta");
        };
        assert_eq!(e.summary_index, 2);
    }

    /// LiteLLM's gemini responses-compat adapter synthesizes Gemini thinking as a
    /// `reasoning_text` content part whose payload field is `reasoning` (OpenAI's
    /// `reasoning_text` part uses `text`); `async_openai`'s `ReasoningTextContent`
    /// declares `text` required. The wire shape below is the verbatim AT-AZ-VXG-r2
    /// resp-003 frame_index 9 kill frame: type/item_id/output_index/content_index/
    /// part/model — NO `sequence_number`, part with NO `text`.
    #[test]
    fn normalize_content_part_done_reasoning_text_defaults_text_from_reasoning() {
        let sse = r#"{
            "type": "response.content_part.done",
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "part": { "type": "reasoning_text", "reasoning": "X" },
            "model": "gemini-3.5-flash"
        }"#;
        let event = deserialize_response_event(sse).expect("parse without text");
        let rs::ResponseStreamEvent::ResponseContentPartDone(e) = event else {
            panic!("expected ResponseContentPartDone");
        };
        assert_eq!(e.sequence_number, 0);
        let rs::OutputContent::ReasoningText(rs::ReasoningTextContent { text }) = e.part else {
            panic!("expected a reasoning_text part");
        };
        assert_eq!(text, "X");
    }

    /// A `reasoning_text` part with NEITHER `reasoning` NOR `text` still parses; the default
    /// engages as an empty string rather than a fabricated one.
    #[test]
    fn normalize_content_part_done_reasoning_text_no_reasoning_field_defaults_empty() {
        let sse = r#"{
            "type": "response.content_part.done",
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "part": { "type": "reasoning_text" }
        }"#;
        let event = deserialize_response_event(sse).expect("parse without reasoning or text");
        let rs::ResponseStreamEvent::ResponseContentPartDone(e) = event else {
            panic!("expected ResponseContentPartDone");
        };
        assert_eq!(e.sequence_number, 0);
        let rs::OutputContent::ReasoningText(rs::ReasoningTextContent { text }) = e.part else {
            panic!("expected a reasoning_text part");
        };
        assert_eq!(text, "");
    }

    /// A present `text` is never clobbered by the default, even when `reasoning` also arrives
    /// (regression guard: passes before and after the cut).
    #[test]
    fn normalize_content_part_done_reasoning_text_present_text_not_clobbered() {
        let sse = r#"{
            "type": "response.content_part.done",
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "part": { "type": "reasoning_text", "text": "keep", "reasoning": "other" }
        }"#;
        let event = deserialize_response_event(sse).expect("parse");
        let rs::ResponseStreamEvent::ResponseContentPartDone(e) = event else {
            panic!("expected ResponseContentPartDone");
        };
        let rs::OutputContent::ReasoningText(rs::ReasoningTextContent { text }) = e.part else {
            panic!("expected a reasoning_text part");
        };
        assert_eq!(text, "keep");
    }

    /// An `output_text` part passes through the normalize path byte-identical (scope guard: the
    /// repair must reach only `reasoning_text` parts).
    #[test]
    fn normalize_content_part_done_reasoning_text_output_text_part_untouched() {
        let mut value: serde_json::Value = serde_json::from_str(
            r#"{
                "type": "response.content_part.done",
                "item_id": "msg_1",
                "output_index": 0,
                "content_index": 1,
                "part": {
                    "type": "output_text",
                    "text": "visible text",
                    "annotations": [{ "type": "url_citation", "url_citation": { "url": "https://example.com", "title": "example" } }]
                }
            }"#,
        )
        .expect("fixture json");
        let part_before = serde_json::to_string(&value["part"]).expect("serialize part");
        normalize_response_event_for_dialect(&mut value, ResponsesWireDialect::Xai, "");
        let part_after = serde_json::to_string(&value["part"]).expect("serialize part");
        assert_eq!(
            part_after, part_before,
            "an output_text part must pass through byte-identical"
        );
    }

    /// The kill frame under the Strict dialect is NOT repaired: normalization is
    /// lenient-dialect-scoped, so the frame stays fatal (scope guard).
    #[test]
    fn normalize_content_part_done_reasoning_text_strict_dialect_untouched() {
        let decoded = decode_responses_sse_frame(
            "",
            r#"{
                "type": "response.content_part.done",
                "item_id": "msg_1",
                "output_index": 0,
                "content_index": 0,
                "part": { "type": "reasoning_text", "reasoning": "X" }
            }"#,
            ResponsesWireDialect::Strict,
        );
        assert!(matches!(decoded, Err(SamplingError::Serialization(_))));
    }

    /// A gateway that echoes `text: {}` without the required `format` still parses; the Responses
    /// API documents `{"type": "text"}` as the default, so the sanitize path restores it.
    #[test]
    fn deserialize_response_event_defaults_missing_text_format() {
        let sse = r#"{
            "type": "response.completed",
            "sequence_number": 0,
            "response": {
                "id": "resp_1",
                "object": "response",
                "created_at": 0,
                "model": "grok-build",
                "status": "completed",
                "text": {},
                "output": []
            }
        }"#;
        let event = deserialize_response_event(sse).expect("parse with bare text object");
        let rs::ResponseStreamEvent::ResponseCompleted(e) = event else {
            panic!("expected ResponseCompleted");
        };
        assert!(matches!(
            e.response.text.expect("text present").format,
            rs::TextResponseFormatConfiguration::Text
        ));
    }

    /// Regression for a live LiteLLM gateway (xai/grok-4.6 routed via Vertex) capture.
    /// Its terminal event fails strict parsing on *two* fields at once: a bare `text: {}` and a
    /// `usage` block with no `input_tokens_details`. Repairing only the first left the second to
    /// fail, which killed every turn on that gateway.
    #[test]
    fn deserialize_response_event_repairs_litellm_terminal_event() {
        // Captured verbatim off the wire; only the opaque `id` is abbreviated.
        let sse = r#"{
            "type": "response.completed",
            "response": {
                "id": "resp_bGl0ZWxsbTpjdXN0b21fbGxt",
                "created_at": 1788312531,
                "metadata": {},
                "model": "xai/grok-4.6",
                "object": "response",
                "output": [{
                    "type": "message",
                    "id": "chatcmpl-46f4d709",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "Hi!", "annotations": []}]
                }],
                "parallel_tool_calls": false,
                "temperature": 0.0,
                "tool_choice": "auto",
                "tools": [],
                "status": "completed",
                "text": {},
                "usage": {
                    "input_tokens": 9,
                    "output_tokens": 10,
                    "output_tokens_details": {"reasoning_tokens": 0},
                    "total_tokens": 19
                }
            },
            "model": "grok-4.6"
        }"#;
        let event =
            deserialize_response_event(sse).expect("live gateway terminal event must parse");
        let rs::ResponseStreamEvent::ResponseCompleted(e) = event else {
            panic!("expected ResponseCompleted");
        };
        let usage = e.response.usage.expect("usage preserved");
        assert_eq!(usage.input_tokens, 9);
        assert_eq!(usage.output_tokens, 10);
        // The omitted breakdown is synthesized rather than dropping the whole turn.
        assert_eq!(usage.input_tokens_details.cached_tokens, 0);
        assert_eq!(usage.output_tokens_details.reasoning_tokens, 0);
        assert_eq!(e.response.output.len(), 1, "assistant message must survive");
    }

    /// A `text` object the client cannot repair (unknown `format` shape) falls through to the
    /// echo-drop tier: the field is discarded and the turn's real content still arrives.
    #[test]
    fn deserialize_response_event_drops_unparseable_echoed_config() {
        let sse = r#"{
            "type": "response.completed",
            "sequence_number": 0,
            "response": {
                "id": "resp_1",
                "object": "response",
                "created_at": 0,
                "model": "grok-build",
                "status": "completed",
                "text": { "format": { "type": "not_a_real_format" } },
                "output": [],
                "usage": {
                    "input_tokens": 10,
                    "input_tokens_details": { "cached_tokens": 0 },
                    "output_tokens": 5,
                    "output_tokens_details": { "reasoning_tokens": 0 },
                    "total_tokens": 15
                }
            }
        }"#;
        let event = deserialize_response_event(sse).expect("parse via echo-drop tier");
        let rs::ResponseStreamEvent::ResponseCompleted(e) = event else {
            panic!("expected ResponseCompleted");
        };
        assert!(e.response.text.is_none(), "unparseable echo dropped");
        // The fields the client actually reads survive.
        assert_eq!(e.response.usage.expect("usage").total_tokens, 15);
    }

    /// Reasoning and message output items missing the fields async_openai marks required
    /// (`summary`, `status`, `annotations`) still parse. These carry the turn's real content,
    /// so failing here is what silently kills the agent loop rather than just the text.
    #[test]
    fn deserialize_response_event_repairs_output_items() {
        let sse = r#"{
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "object": "response",
                "created_at": 0,
                "model": "grok-build",
                "status": "completed",
                "output": [
                    { "type": "reasoning", "id": "rs_1" },
                    {
                        "type": "message",
                        "id": "msg_1",
                        "content": [ { "type": "output_text", "text": "an answer" } ]
                    },
                    {
                        "type": "function_call",
                        "call_id": "call_1",
                        "name": "read_file",
                        "arguments": "{\"path\":\"a.txt\"}"
                    }
                ]
            }
        }"#;
        let event = deserialize_response_event(sse).expect("parse gateway-shaped output items");
        let rs::ResponseStreamEvent::ResponseCompleted(e) = event else {
            panic!("expected ResponseCompleted");
        };
        assert_eq!(e.response.output.len(), 3, "no output item was dropped");
        // The tool call survives intact -- this is what keeps the agent loop alive.
        let rs::OutputItem::FunctionCall(call) = &e.response.output[2] else {
            panic!("expected FunctionCall");
        };
        assert_eq!(call.name, "read_file");
        assert_eq!(call.call_id, "call_1");
    }

    /// The same repair applies to streaming `response.output_item.done`, where the item
    /// arrives at `/item` rather than inside `/response/output`.
    #[test]
    fn deserialize_response_event_repairs_streamed_output_item() {
        let sse = r#"{
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "function_call",
                "call_id": "call_9",
                "name": "run_shell",
                "arguments": "{}"
            }
        }"#;
        let event = deserialize_response_event(sse).expect("parse streamed item");
        let rs::ResponseStreamEvent::ResponseOutputItemDone(e) = event else {
            panic!("expected ResponseOutputItemDone");
        };
        let rs::OutputItem::FunctionCall(call) = &e.item else {
            panic!("expected FunctionCall");
        };
        assert_eq!(call.name, "run_shell");
    }

    #[test]
    fn deserialize_response_event_stashes_cost_in_metadata() {
        let make = |ticks: i64| {
            format!(
                r#"{{
                "type": "response.completed",
                "sequence_number": 0,
                "response": {{
                    "id": "resp_1", "object": "response", "created_at": 0,
                    "model": "grok-build", "status": "completed", "output": [],
                    "usage": {{
                        "input_tokens": 10,
                        "input_tokens_details": {{ "cached_tokens": 0 }},
                        "output_tokens": 5,
                        "output_tokens_details": {{ "reasoning_tokens": 0 }},
                        "total_tokens": 15,
                        "cost_in_usd_ticks": {ticks}
                    }}
                }}
            }}"#
            )
        };

        let event = deserialize_response_event(&make(78)).expect("parse");
        let rs::ResponseStreamEvent::ResponseCompleted(e) = event else {
            panic!("expected ResponseCompleted");
        };
        assert_eq!(
            e.response
                .metadata
                .as_ref()
                .and_then(|m| m.get(COST_USD_TICKS_METADATA_KEY))
                .map(String::as_str),
            Some("78")
        );

        // The REST mapper backfills 0 for unbilled requests: no stash.
        let event = deserialize_response_event(&make(0)).expect("parse");
        let rs::ResponseStreamEvent::ResponseCompleted(e) = event else {
            panic!("expected ResponseCompleted");
        };
        assert!(e.response.metadata.is_none());
    }

    #[test]
    fn deserialize_response_event_total_tokens_unchanged_when_context_details_absent() {
        // Older / non-Responses backends omit `context_details`.
        // `total_tokens` passes through from the wire unchanged.
        let sse = r#"{
            "type": "response.completed",
            "sequence_number": 0,
            "response": {
                "id": "resp_1",
                "object": "response",
                "created_at": 0,
                "model": "grok-build",
                "status": "completed",
                "output": [],
                "usage": {
                    "input_tokens": 10000,
                    "input_tokens_details": { "cached_tokens": 0 },
                    "output_tokens": 100,
                    "output_tokens_details": { "reasoning_tokens": 0 },
                    "total_tokens": 10100
                }
            }
        }"#;
        let event = deserialize_response_event(sse).expect("parse");
        let rs::ResponseStreamEvent::ResponseCompleted(e) = event else {
            panic!("expected ResponseCompleted");
        };
        let usage = e.response.usage.expect("usage present");
        assert_eq!(usage.total_tokens, 10_100);
    }

    #[test]
    fn deserialize_response_event_total_tokens_unchanged_when_context_details_partial() {
        // Defensive: if the backend ever ships only one of the two context_details fields, we can't know the live context size
        // Leave `total_tokens` on the wire's cumulative value instead of guessing; treating the missing half as 0 would silently under-report
        let sse = r#"{
            "type": "response.completed",
            "sequence_number": 0,
            "response": {
                "id": "resp_1",
                "object": "response",
                "created_at": 0,
                "model": "grok-build",
                "status": "completed",
                "output": [],
                "usage": {
                    "input_tokens": 6003,
                    "input_tokens_details": { "cached_tokens": 1984 },
                    "output_tokens": 711,
                    "output_tokens_details": { "reasoning_tokens": 388 },
                    "total_tokens": 6714,
                    "context_details": {
                        "input_tokens": 5022
                    }
                }
            }
        }"#;
        let event = deserialize_response_event(sse).expect("parse");
        let rs::ResponseStreamEvent::ResponseCompleted(e) = event else {
            panic!("expected ResponseCompleted");
        };
        let usage = e.response.usage.expect("usage present");
        assert_eq!(usage.total_tokens, 6_714);
    }

    #[test]
    fn deserialize_response_event_ignores_context_details_on_non_terminal_events() {
        // Non-terminal events don't carry final usage; even if the backend ever echoed `context_details` on one, we don't touch it
        let sse = r#"{
            "type": "response.output_text.delta",
            "sequence_number": 0,
            "item_id": "item-1",
            "output_index": 0,
            "content_index": 0,
            "delta": "hello",
            "logprobs": []
        }"#;
        let event = deserialize_response_event(sse).expect("non-terminal event parses");
        assert!(matches!(
            event,
            rs::ResponseStreamEvent::ResponseOutputTextDelta(_)
        ));
    }

    /// A request as the builder emits it: `reasoning.summary` already set to the built-in default.
    fn built_response_request() -> CreateResponseWrapper {
        CreateResponseWrapper::new(rs::CreateResponse {
            reasoning: Some(rs::Reasoning {
                effort: Some(rs::ReasoningEffort::High),
                summary: Some(rs::ReasoningSummary::Concise),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    fn client_with_summary(
        summary: Option<xai_grok_sampling_types::ReasoningSummary>,
    ) -> SamplingClient {
        SamplingClient::new(SamplerConfig {
            reasoning_summary: summary,
            ..minimal_config()
        })
        .expect("client should construct")
    }

    #[test]
    fn reasoning_summary_unset_keeps_the_built_request() {
        let client = client_with_summary(None);
        let mut request = built_response_request();
        client.apply_response_defaults(&mut request).unwrap();
        let reasoning = request.inner.reasoning.expect("reasoning block kept");
        assert_eq!(reasoning.effort, Some(rs::ReasoningEffort::High));
        assert_eq!(reasoning.summary, Some(rs::ReasoningSummary::Concise));
    }

    #[test]
    fn reasoning_summary_none_omits_the_field_but_keeps_effort() {
        let client = client_with_summary(Some(xai_grok_sampling_types::ReasoningSummary::None));
        let mut request = built_response_request();
        client.apply_response_defaults(&mut request).unwrap();
        let body = serde_json::to_value(&request.inner).unwrap();
        assert_eq!(
            body.get("reasoning"),
            Some(&serde_json::json!({ "effort": "high" }))
        );
        let reasoning = request
            .inner
            .reasoning
            .expect("reasoning block kept for effort");
        assert_eq!(reasoning.effort, Some(rs::ReasoningEffort::High));
        assert_eq!(reasoning.summary, None);
    }

    #[test]
    fn reasoning_summary_override_replaces_the_built_value() {
        let client = client_with_summary(Some(xai_grok_sampling_types::ReasoningSummary::Detailed));
        let mut request = built_response_request();
        client.apply_response_defaults(&mut request).unwrap();
        assert_eq!(
            request.inner.reasoning.unwrap().summary,
            Some(rs::ReasoningSummary::Detailed)
        );
    }

    #[test]
    fn reasoning_summary_adds_a_reasoning_block_only_when_there_is_something_to_send() {
        let with_summary =
            client_with_summary(Some(xai_grok_sampling_types::ReasoningSummary::Auto));
        let mut request = CreateResponseWrapper::new(rs::CreateResponse::default());
        with_summary.apply_response_defaults(&mut request).unwrap();
        assert_eq!(
            request.inner.reasoning,
            Some(rs::Reasoning {
                effort: None,
                summary: Some(rs::ReasoningSummary::Auto),
                ..Default::default()
            })
        );

        let without = client_with_summary(Some(xai_grok_sampling_types::ReasoningSummary::None));
        let mut request = CreateResponseWrapper::new(rs::CreateResponse::default());
        without.apply_response_defaults(&mut request).unwrap();
        assert_eq!(request.inner.reasoning, None);
    }

    #[test]
    fn responses_decoder_maps_named_and_data_only_keepalive_to_heartbeat() {
        let named = decode_responses_sse_frame(
            "keepalive",
            r#"{"type":"keepalive"}"#,
            ResponsesWireDialect::Codex,
        );
        assert!(matches!(named, Ok(ResponsesStreamItem::Heartbeat)));

        let data_only = decode_responses_sse_frame(
            "",
            r#"{"type":"keepalive","sequence_number":1}"#,
            ResponsesWireDialect::Xai,
        );
        assert!(matches!(data_only, Ok(ResponsesStreamItem::Heartbeat)));
    }

    #[test]
    fn responses_decoder_maps_named_and_data_only_metadata_to_heartbeat() {
        let named = decode_responses_sse_frame(
            "response.metadata",
            r#"{"type":"response.metadata"}"#,
            ResponsesWireDialect::Xai,
        );
        assert!(matches!(named, Ok(ResponsesStreamItem::Heartbeat)));

        let data_only = decode_responses_sse_frame(
            "",
            r#"{"type":"response.metadata","sequence_number":2,"metadata":{"request_id":"req_test"}}"#,
            ResponsesWireDialect::Codex,
        );
        assert!(matches!(data_only, Ok(ResponsesStreamItem::Heartbeat)));
    }

    #[test]
    fn codex_decoder_defaults_missing_sequence_number_on_output_delta() {
        let decoded = decode_responses_sse_frame(
            "",
            r#"{"type":"response.output_text.delta","item_id":"item_test","output_index":0,"content_index":0,"delta":"OK","logprobs":[]}"#,
            ResponsesWireDialect::Codex,
        )
        .expect("Codex output delta without sequence_number should parse");

        let ResponsesStreamItem::Event(rs::ResponseStreamEvent::ResponseOutputTextDelta(event)) =
            decoded
        else {
            panic!("expected a text-delta event");
        };
        assert_eq!(event.sequence_number, 0);
        assert_eq!(event.delta, "OK");
    }

    #[test]
    fn xai_decoder_defaults_missing_sequence_number_on_output_delta() {
        let decoded = decode_responses_sse_frame(
            "",
            r#"{"type":"response.output_text.delta","item_id":"item_test","output_index":0,"content_index":0,"delta":"OK","logprobs":[]}"#,
            ResponsesWireDialect::Xai,
        )
        .expect("xAI output delta without sequence_number should parse");

        let ResponsesStreamItem::Event(rs::ResponseStreamEvent::ResponseOutputTextDelta(event)) =
            decoded
        else {
            panic!("expected a text-delta event");
        };
        assert_eq!(event.sequence_number, 0);
        assert_eq!(event.delta, "OK");
    }

    #[test]
    fn all_decoders_reject_missing_or_invalid_sequence_number_on_error_events() {
        for dialect in [
            ResponsesWireDialect::Xai,
            ResponsesWireDialect::Codex,
            ResponsesWireDialect::Strict,
        ] {
            for data in [
                r#"{"type":"error","code":"server_error","message":"boom","param":null}"#,
                r#"{"type":"error","sequence_number":null,"code":"server_error","message":"boom","param":null}"#,
                r#"{"type":"error","sequence_number":"0","code":"server_error","message":"boom","param":null}"#,
            ] {
                let decoded = decode_responses_sse_frame("", data, dialect);
                assert!(
                    matches!(decoded, Err(SamplingError::Serialization(_))),
                    "{dialect:?} must reject a malformed known error event"
                );
            }
        }
    }

    #[test]
    fn all_decoders_preserve_well_formed_error_events() {
        for dialect in [
            ResponsesWireDialect::Xai,
            ResponsesWireDialect::Codex,
            ResponsesWireDialect::Strict,
        ] {
            let decoded = decode_responses_sse_frame(
                "",
                r#"{"type":"error","sequence_number":7,"code":"server_error","message":"boom","param":null}"#,
                dialect,
            )
            .expect("well-formed Responses error should parse");

            let ResponsesStreamItem::Event(rs::ResponseStreamEvent::ResponseError(event)) = decoded
            else {
                panic!("expected a typed Responses error event");
            };
            assert_eq!(event.sequence_number, 7);
            assert_eq!(event.message, "boom");
        }
    }

    #[test]
    fn codex_decoder_defaults_missing_sequence_number_on_sparse_completed_event() {
        let decoded = decode_responses_sse_frame(
            "",
            r#"{"type":"response.completed","response":{"id":"resp_test"}}"#,
            ResponsesWireDialect::Codex,
        )
        .expect("Codex sparse completion without sequence_number should parse");

        let ResponsesStreamItem::Event(rs::ResponseStreamEvent::ResponseCompleted(event)) = decoded
        else {
            panic!("expected a completed event");
        };
        assert_eq!(event.sequence_number, 0);
        assert_eq!(event.response.id, "resp_test");

        let xai = decode_responses_sse_frame(
            "",
            r#"{"type":"response.completed","response":{"id":"resp_test"}}"#,
            ResponsesWireDialect::Xai,
        );
        assert!(matches!(xai, Err(SamplingError::Serialization(_))));
    }

    #[test]
    fn xai_decoder_accepts_live_completed_shape_with_empty_text_config() {
        let decoded = decode_responses_sse_frame(
            "",
            r#"{
                "type":"response.completed",
                "response":{
                    "id":"resp_test",
                    "created_at":1788950451,
                    "metadata":{},
                    "model":"xai/grok-4.6",
                    "object":"response",
                    "output":[{
                        "type":"message",
                        "id":"msg_test",
                        "status":"completed",
                        "role":"assistant",
                        "content":[{"type":"output_text","text":"CHILD_OK","annotations":[]}]
                    }],
                    "parallel_tool_calls":false,
                    "temperature":0.0,
                    "tool_choice":"auto",
                    "tools":[],
                    "status":"completed",
                    "text":{},
                    "usage":{
                        "input_tokens":1020,
                        "output_tokens":2,
                        "output_tokens_details":{"reasoning_tokens":0},
                        "total_tokens":1022
                    }
                },
                "model":"grok-4.6"
            }"#,
            ResponsesWireDialect::Xai,
        )
        .expect("the observed xAI terminal lifecycle shape should parse");

        let ResponsesStreamItem::Event(rs::ResponseStreamEvent::ResponseCompleted(event)) = decoded
        else {
            panic!("expected a completed event");
        };
        assert_eq!(event.sequence_number, 0);
        assert_eq!(event.response.id, "resp_test");
        assert_eq!(event.response.usage.expect("usage").total_tokens, 1022);
    }

    #[test]
    fn xai_decoder_normalizes_response_done_terminal_alias() {
        let data = r#"{
            "type":"response.done",
            "response":{
                "id":"resp_done",
                "created_at":1788950451,
                "metadata":{},
                "model":"xai/grok-4.6",
                "object":"response",
                "output":[],
                "status":"completed",
                "text":{},
                "usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}
            }
        }"#;

        let decoded = decode_responses_sse_frame("", data, ResponsesWireDialect::Xai)
            .expect("xAI response.done should normalize to response.completed");
        let ResponsesStreamItem::Event(rs::ResponseStreamEvent::ResponseCompleted(event)) = decoded
        else {
            panic!("expected a completed event");
        };
        assert_eq!(event.sequence_number, 0);
        assert_eq!(event.response.id, "resp_done");

        assert!(matches!(
            decode_responses_sse_frame("", data, ResponsesWireDialect::Codex),
            Ok(ResponsesStreamItem::Heartbeat)
        ));
        assert!(matches!(
            decode_responses_sse_frame("", data, ResponsesWireDialect::Strict),
            Err(SamplingError::Serialization(_))
        ));
    }

    #[test]
    fn responses_decoder_preserves_literal_auxiliary_names_in_output_text() {
        let decoded = decode_responses_sse_frame(
            "",
            r#"{"type":"response.output_text.delta","sequence_number":8,"item_id":"item_test","output_index":0,"content_index":0,"delta":"keepalive response.metadata","logprobs":[]}"#,
            ResponsesWireDialect::Strict,
        )
        .expect("ordinary output text should parse");

        let ResponsesStreamItem::Event(rs::ResponseStreamEvent::ResponseOutputTextDelta(event)) =
            decoded
        else {
            panic!("expected a text-delta event");
        };
        assert_eq!(event.delta, "keepalive response.metadata");
    }

    #[test]
    fn responses_decoder_keeps_malformed_known_events_as_serialization_errors() {
        for dialect in [
            ResponsesWireDialect::Xai,
            ResponsesWireDialect::Codex,
            ResponsesWireDialect::Strict,
        ] {
            let decoded = decode_responses_sse_frame(
                "",
                r#"{"type":"response.output_text.delta","sequence_number":9}"#,
                dialect,
            );
            assert!(
                matches!(decoded, Err(SamplingError::Serialization(_))),
                "{dialect:?} must not swallow a malformed known event"
            );
        }
    }

    #[test]
    fn decoder_preserves_supplied_sequence_number_for_compatible_dialects() {
        for dialect in [ResponsesWireDialect::Xai, ResponsesWireDialect::Codex] {
            let decoded = decode_responses_sse_frame(
                "",
                r#"{"type":"response.output_text.delta","sequence_number":42,"item_id":"item_test","output_index":0,"content_index":0,"delta":"OK","logprobs":[]}"#,
                dialect,
            )
            .expect("output delta with sequence_number should parse");

            let ResponsesStreamItem::Event(rs::ResponseStreamEvent::ResponseOutputTextDelta(event)) =
                decoded
            else {
                panic!("expected a text-delta event");
            };
            assert_eq!(event.sequence_number, 42);
        }
    }

    fn strict_lifecycle_created_at_frame(
        event_type: &str,
        created_at: serde_json::Value,
    ) -> String {
        serde_json::json!({
            "type": event_type,
            "sequence_number": 1,
            "response": {
                "id": "resp_created_at_test",
                "object": "response",
                "created_at": created_at,
                "model": "qwen3.8-flash-next",
                "status": if event_type == "response.completed" {
                    "completed"
                } else {
                    "in_progress"
                },
                "output": []
            }
        })
        .to_string()
    }

    #[test]
    fn strict_lifecycle_integral_float_created_at_decodes() {
        let mut failures = Vec::new();
        for event_type in [
            "response.created",
            "response.in_progress",
            "response.completed",
        ] {
            let integer =
                strict_lifecycle_created_at_frame(event_type, serde_json::json!(1792951146_u64));
            serde_json::from_str::<rs::ResponseStreamEvent>(&integer)
                .expect("integer twin decodes on the strict fast path");
            let data =
                strict_lifecycle_created_at_frame(event_type, serde_json::json!(1792951146.0));
            match deserialize_response_event_for_dialect(
                &data,
                ResponsesWireDialect::Strict,
                "qwen3.8-flash-next",
            ) {
                Ok(Some(event)) => {
                    let (actual_type, created_at) = match event {
                        rs::ResponseStreamEvent::ResponseCreated(event) => {
                            ("response.created", event.response.created_at)
                        }
                        rs::ResponseStreamEvent::ResponseInProgress(event) => {
                            ("response.in_progress", event.response.created_at)
                        }
                        rs::ResponseStreamEvent::ResponseCompleted(event) => {
                            ("response.completed", event.response.created_at)
                        }
                        event => panic!("unexpected lifecycle event: {event:?}"),
                    };
                    assert_eq!((actual_type, created_at), (event_type, 1792951146));
                }
                result => failures.push(format!("{event_type}: {result:?}")),
            }
        }
        assert!(
            failures.is_empty(),
            "integral-float lifecycle frames must decode: {failures:?}"
        );
    }

    #[test]
    fn strict_lifecycle_integer_created_at_unchanged() {
        for event_type in [
            "response.created",
            "response.in_progress",
            "response.completed",
        ] {
            let data =
                strict_lifecycle_created_at_frame(event_type, serde_json::json!(1792951146_u64));
            let baseline = serde_json::from_str::<rs::ResponseStreamEvent>(&data)
                .expect("integer lifecycle frame decodes on the strict fast path");
            let decoded = deserialize_response_event_for_dialect(
                &data,
                ResponsesWireDialect::Strict,
                "qwen3.8-flash-next",
            )
            .expect("integer lifecycle frame decodes")
            .expect("integer lifecycle frame is not skipped");
            assert_eq!(
                serde_json::to_value(decoded).unwrap(),
                serde_json::to_value(baseline).unwrap(),
                "{event_type} must preserve the whole typed event"
            );
        }
    }

    #[test]
    fn strict_lifecycle_invalid_created_at_stays_rejected() {
        let integer = strict_lifecycle_created_at_frame(
            "response.created",
            serde_json::json!(1792951146_u64),
        );
        serde_json::from_str::<rs::ResponseStreamEvent>(&integer)
            .expect("integer twin decodes on the strict fast path");
        for created_at in [1792951146.5, -1.0] {
            let data = strict_lifecycle_created_at_frame(
                "response.created",
                serde_json::json!(created_at),
            );
            let decoded = deserialize_response_event_for_dialect(
                &data,
                ResponsesWireDialect::Strict,
                "qwen3.8-flash-next",
            );
            assert!(
                matches!(&decoded, Err(SamplingError::Serialization(_))),
                "created_at {created_at:?} must remain rejected: {decoded:?}"
            );
        }
    }

    #[test]
    fn strict_decoder_does_not_synthesize_a_missing_sequence_number() {
        let decoded = decode_responses_sse_frame(
            "",
            r#"{"type":"response.output_text.delta","item_id":"item_test","output_index":0,"content_index":0,"delta":"OK","logprobs":[]}"#,
            ResponsesWireDialect::Strict,
        );
        assert!(matches!(decoded, Err(SamplingError::Serialization(_))));
    }

    #[test]
    fn unknown_future_event_policy_is_dialect_scoped() {
        let codex = decode_responses_sse_frame(
            "",
            r#"{"type":"response.future_semantic_event","sequence_number":9}"#,
            ResponsesWireDialect::Codex,
        );
        assert!(matches!(codex, Ok(ResponsesStreamItem::Heartbeat)));

        let xai = decode_responses_sse_frame(
            "",
            r#"{"type":"response.future_semantic_event","sequence_number":9}"#,
            ResponsesWireDialect::Xai,
        );
        assert!(matches!(xai, Err(SamplingError::Serialization(_))));

        let strict = decode_responses_sse_frame(
            "",
            r#"{"type":"response.future_semantic_event","sequence_number":9}"#,
            ResponsesWireDialect::Strict,
        );
        assert!(matches!(strict, Err(SamplingError::Serialization(_))));
    }

    // -----------------------------------------------------------------------
    // Codex remote compaction v2
    // -----------------------------------------------------------------------

    /// Provenance: open-grok@240c99c9 xai-grok-sampler/src/client.rs:4518 :: codex_remote_compaction_v2_body_keeps_stream_contract_fields (adapted: retain the required output budget)
    #[test]
    fn codex_remote_compaction_v2_body_keeps_stream_contract_fields() {
        let mut body = serde_json::json!({
            "model": "gpt-5.6-sol",
            "input": [{"type": "message", "role": "user", "content": "hello"}],
            "instructions": "system",
            "tools": [{"type": "function", "name": "exec"}],
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "reasoning": {"effort": "high", "summary": "detailed"},
            "service_tier": "priority",
            "prompt_cache_key": "session-key",
            "text": {"format": {"type": "text"}},
            "store": false,
            "stream": true,
            "include": ["reasoning.encrypted_content"],
            "temperature": 0.7,
            "max_output_tokens": 1234
        });
        retain_codex_remote_compaction_v2_request_fields(&mut body).unwrap();
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["service_tier"], "priority");
        assert_eq!(body["prompt_cache_key"], "session-key");
        assert_eq!(
            body["include"],
            serde_json::json!(["reasoning.encrypted_content"])
        );
        assert!(body.get("temperature").is_none());
        assert_eq!(body["max_output_tokens"], 1234);
    }

    /// Provenance: open-grok@240c99c9 xai-grok-sampler/src/client.rs:4551 :: idless_compaction_output_uses_typed_sentinel_only (adapted: the worktree repair pass is `repair_output_item`)
    #[test]
    fn idless_compaction_output_uses_typed_sentinel_only() {
        let mut raw = serde_json::json!({
            "type": "compaction",
            "encrypted_content": "opaque"
        });
        repair_output_item(&mut raw);
        assert_eq!(raw["id"], "");
        let typed: rs::OutputItem = serde_json::from_value(raw).unwrap();
        let rs::OutputItem::Compaction(compaction) = typed else {
            panic!("expected typed compaction");
        };
        assert!(compaction.id.is_empty());
    }

    /// Provenance: open-grok@240c99c9 xai-grok-sampler/src/client.rs:4566 :: remote_compaction_v2_collector_requires_one_done_item_and_completion (adapted: adapter-less `absorb(event, data)`; turn-state assertion dropped — review Claim 5)
    #[test]
    fn remote_compaction_v2_collector_requires_one_done_item_and_completion() {
        let mut collector = CodexRemoteCompactionV2Collector::default();
        collector
            .absorb(
                "response.metadata",
                &serde_json::json!({
                    "type": "response.metadata",
                    "response_id": "resp_meta",
                    "headers": {"X-Codex-Turn-State": "sticky-state"}
                })
                .to_string(),
            )
            .unwrap();
        collector
            .absorb(
                "response.output_item.done",
                &serde_json::json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {"type": "message", "id": "ignored"}
                })
                .to_string(),
            )
            .unwrap();
        collector
            .absorb(
                "response.output_item.done",
                &serde_json::json!({
                    "type": "response.output_item.done",
                    "output_index": 1,
                    "item": {"type": "compaction", "encrypted_content": "opaque"}
                })
                .to_string(),
            )
            .unwrap();
        collector
            .absorb(
                "response.completed",
                &serde_json::json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_completed",
                        "usage": {"input_tokens": 120, "output_tokens": 8}
                    }
                })
                .to_string(),
            )
            .unwrap();

        let result = collector.finish().unwrap();
        assert_eq!(result.response_id, "resp_completed");
        assert_eq!(result.usage.unwrap().total_tokens, 128);
        let request = ConversationRequest::from_items(vec![result.compaction_item]);
        let replay = request.raw_responses_input_replacements(
            xai_grok_sampling_types::ResponsesReplayDialect::Codex,
        );
        assert_eq!(replay[0].value["encrypted_content"], "opaque");
        assert!(replay[0].value.get("id").is_none());
    }

    /// Provenance: open-grok@240c99c9 xai-grok-sampler/src/client.rs:4619 :: remote_compaction_v2_collector_rejects_missing_compaction_item (verbatim)
    #[test]
    fn remote_compaction_v2_collector_rejects_missing_compaction_item() {
        let mut collector = CodexRemoteCompactionV2Collector::default();
        collector
            .absorb(
                "response.completed",
                &serde_json::json!({
                    "type": "response.completed",
                    "response": {"id": "resp_completed"}
                })
                .to_string(),
            )
            .unwrap();

        let error = collector.finish().unwrap_err().to_string();
        assert!(error.contains("expected exactly one compaction output item, got 0"));
    }

    /// Provenance: open-grok@240c99c9 xai-grok-sampler/src/client.rs:4641 :: remote_compaction_v2_collector_rejects_duplicate_compaction_items (verbatim)
    #[test]
    fn remote_compaction_v2_collector_rejects_duplicate_compaction_items() {
        let mut collector = CodexRemoteCompactionV2Collector::default();
        let done = serde_json::json!({
            "type": "response.output_item.done",
            "item": {"type": "compaction", "encrypted_content": "opaque"}
        })
        .to_string();
        collector
            .absorb("response.output_item.done", &done)
            .unwrap();
        collector
            .absorb("response.output_item.done", &done)
            .unwrap();
        collector
            .absorb(
                "response.completed",
                &serde_json::json!({
                    "type": "response.completed",
                    "response": {"id": "resp_completed"}
                })
                .to_string(),
            )
            .unwrap();

        let error = collector.finish().unwrap_err().to_string();
        assert!(error.contains("expected exactly one compaction output item, got 2"));
    }

    /// Provenance: open-grok@240c99c9 xai-grok-sampler/src/client.rs:4669 :: remote_compaction_v2_collector_rejects_eof_before_completion (verbatim)
    #[test]
    fn remote_compaction_v2_collector_rejects_eof_before_completion() {
        let mut collector = CodexRemoteCompactionV2Collector::default();
        collector
            .absorb(
                "response.output_item.done",
                &serde_json::json!({
                    "type": "response.output_item.done",
                    "item": {"type": "compaction", "encrypted_content": "opaque"}
                })
                .to_string(),
            )
            .unwrap();

        let error = collector.finish().unwrap_err().to_string();
        assert!(error.contains("closed before response.completed"));
    }

    /// Provenance: open-grok@240c99c9 xai-grok-sampler/src/client.rs:4691 :: remote_compaction_v2_collector_rejects_completed_without_response_id (verbatim)
    #[test]
    fn remote_compaction_v2_collector_rejects_completed_without_response_id() {
        let mut collector = CodexRemoteCompactionV2Collector::default();
        let error = collector
            .absorb(
                "response.completed",
                &serde_json::json!({
                    "type": "response.completed",
                    "response": {"id": ""}
                })
                .to_string(),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("no response id"));
    }

    /// Provenance: open-grok@240c99c9 xai-grok-sampler/src/client.rs:6123 :: codex_keeps_explicit_compaction_instructions_while_removing_system_input (adapted: OG delegated the role rewrite to the provider adapter — dropped per review Claim 5; the worktree v2 body builder strips the redundant system input itself)
    #[test]
    fn codex_keeps_explicit_compaction_instructions_while_removing_system_input() {
        let client = codex_compaction_body_test_client();
        let request = ConversationRequest::from_items(vec![
            xai_grok_sampling_types::ConversationItem::system("duplicate base"),
            xai_grok_sampling_types::ConversationItem::user("hello"),
        ]);
        let body = client
            .codex_compaction_request_body(
                &request,
                "authoritative compact instructions",
                true,
                &mut DAnchorState::default(),
            )
            .unwrap();
        assert_eq!(body["instructions"], "authoritative compact instructions");
        let input = body["input"].as_array().unwrap();
        // Policy-agnostic: the codex fleet patch may additionally inject the
        // multi-agent v2 developer policy item; the ported contract is
        // "explicit instructions win, system input goes".
        assert!(
            input.iter().all(|item| item["role"] != "system"),
            "system input must be stripped when explicit instructions are set: {input:?}"
        );
        assert!(
            input.iter().any(|item| item["role"] == "user"),
            "the user input must survive the strip: {input:?}"
        );
    }

    #[test]
    fn codex_compaction_falls_back_to_conversation_before_session() {
        let client = codex_compaction_body_test_client();
        let mut request =
            ConversationRequest::from_items(vec![xai_grok_sampling_types::ConversationItem::user(
                "compact me",
            )]);
        request.x_grok_conv_id = Some("conversation".into());
        for session in [None, Some("session".into())] {
            request.x_grok_session_id = session;
            let body = client
                .codex_compaction_request_body(&request, "", true, &mut DAnchorState::default())
                .unwrap();
            assert_eq!(body["prompt_cache_key"], "conversation");
        }
    }

    /// COMPACT-BOUNDARM-1 (apex-ayl.82): the incident shape — the proxy
    /// rejects the trailing `compaction_trigger` item with
    /// `Unsupported Responses API input item type: "compaction_trigger"`.
    /// The v2 model-bound retry re-issues with `include_compaction_trigger
    /// = false`; this pin asserts the wire forms on both sides: the default
    /// body carries exactly one trigger item, the suppressed body carries
    /// none (and nothing else changes).
    #[test]
    fn codex_compaction_trigger_item_is_conditional_on_the_retry_flag() {
        let client = codex_compaction_body_test_client();
        let request = ConversationRequest::from_items(vec![
            xai_grok_sampling_types::ConversationItem::system("base"),
            xai_grok_sampling_types::ConversationItem::user("compact me"),
        ]);
        let count_triggers = |body: &serde_json::Value| {
            body["input"]
                .as_array()
                .map(|input| {
                    input
                        .iter()
                        .filter(|item| item["type"] == "compaction_trigger")
                        .count()
                })
                .unwrap_or(0)
        };
        let default_body = client
            .codex_compaction_request_body(&request, "", true, &mut DAnchorState::default())
            .unwrap();
        assert_eq!(
            count_triggers(&default_body),
            1,
            "the default remote-compaction-v2 body carries exactly one trailing compaction_trigger item: {default_body:?}"
        );
        let suppressed_body = client
            .codex_compaction_request_body(&request, "", false, &mut DAnchorState::default())
            .unwrap();
        assert_eq!(
            count_triggers(&suppressed_body),
            0,
            "the model-bound retry body must omit the compaction_trigger item entirely: {suppressed_body:?}"
        );
        // Nothing else may change: with the trigger removed, the two bodies
        // are identical.
        let mut expected = default_body.clone();
        expected["input"]
            .as_array_mut()
            .expect("default body has an input array")
            .retain(|item| item["type"] != "compaction_trigger");
        assert_eq!(
            expected, suppressed_body,
            "suppressing the trigger must change ONLY the trigger item"
        );
    }

    #[test]
    fn f10_codex_compaction_trigger_retains_supported_output_cap() {
        let client = codex_compaction_body_test_client();
        for cap in [None, Some(20_000), Some(24_000)] {
            let mut request = ConversationRequest::from_items(vec![
                xai_grok_sampling_types::ConversationItem::user("compact me"),
            ]);
            request.max_output_tokens = cap;
            let body = client
                .codex_compaction_request_body(&request, "", true, &mut DAnchorState::default())
                .unwrap();
            assert_eq!(body["max_output_tokens"], cap.unwrap_or(20_000));
        }
    }

    #[test]
    fn f10_codex_compaction_trigger_refuses_lower_output_cap() {
        let client = codex_compaction_body_test_client();
        let mut request =
            ConversationRequest::from_items(vec![xai_grok_sampling_types::ConversationItem::user(
                "compact me",
            )]);
        request.max_output_tokens = Some(19_999);
        let result =
            client.codex_compaction_request_body(&request, "", true, &mut DAnchorState::default());
        assert!(
            result.is_err(),
            "a task cap below 20k must not be widened or sent with a trigger"
        );
        let fallback = client
            .codex_compaction_request_body(&request, "", false, &mut DAnchorState::default())
            .unwrap();
        assert_eq!(fallback["max_output_tokens"], 19_999);
    }

    /// Codex-dialect client fixture for the compaction body builder unit test (no I/O: `new` only resolves the HTTP client and default headers).
    fn codex_compaction_body_test_client() -> SamplingClient {
        SamplingClient::new(SamplerConfig {
            api_key: Some("test-key".into()),
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "gpt-5.6-sol".into(),
            api_backend: ApiBackend::Responses,
            model_family: Some("codex".into()),
            ..SamplerConfig::default()
        })
        .expect("codex sampling client")
    }

    // ─────────────────────────────────────────────────────────────────────────
    // apex-ayl.77 INGRESS-NORMALIZE-1 — RED-first (W2-3 / W2-4 / NF-1)
    //
    // Fixtures: testdata/ingress77/ (hand-authored from donor shapes @
    // open-grok 049664b5; see testdata/ingress77/PROVENANCE.md). No live
    // traffic, sweep-0.
    //
    // RED expectation (base 61dec18): the strict typed boundary rejects all
    // three frame classes — missing `action` (rs::WebSearchToolCall, fork
    // 95b52eb response.rs:1732), unknown variant `x_search_call`
    // (rs::OutputItem, response.rs:2629), missing `id` (rs::CustomToolCall,
    // response.rs:2681) — and `deserialize_response_event_for_dialect`
    // fatals after the repair retry. The strict-parse pins below pass at RED
    // state and MUST keep passing at GREEN: the repair pass is retry-path
    // only, so the raw strict parse never learns the new shapes.
    // ─────────────────────────────────────────────────────────────────────────

    const INGRESS77_ACTIONLESS_WEB_SEARCH_DONE: &str =
        include_str!("../testdata/ingress77/actionless_web_search_call_done.json");
    const INGRESS77_NATIVE_X_SEARCH_ADDED: &str =
        include_str!("../testdata/ingress77/native_x_search_call_added.json");
    const INGRESS77_IDLESS_CUSTOM_TOOL_CALL_ADDED: &str =
        include_str!("../testdata/ingress77/idless_custom_tool_call_added.json");

    /// W2-3 (retagged at the 0.42.1 re-pin; B5): async-openai 0.42.1 made
    /// `WebSearchToolCall.action` an `Option`, so the RAW strict parse of an
    /// action-less `web_search_call` frame now succeeds with `action: None` —
    /// the pre-re-pin fatal (`missing field `action``) is gone. This pins the
    /// raw-parse contract only; the sentinel backfill is the dialect decode's
    /// Ok-path job (`backfill_actionless_web_search_action`), pinned by the
    /// sentinel-ingest test below.
    #[test]
    fn ingress77_actionless_web_search_strict_parse_succeeds_with_action_none() {
        let event: rs::ResponseStreamEvent =
            serde_json::from_str(INGRESS77_ACTIONLESS_WEB_SEARCH_DONE)
                .expect("0.42.1: `action` is `Option`; the raw strict parse no longer fatals");
        let rs::ResponseStreamEvent::ResponseOutputItemDone(done) = event else {
            panic!("expected ResponseOutputItemDone");
        };
        let rs::OutputItem::WebSearchCall(call) = done.item else {
            panic!("expected a WebSearchCall output item");
        };
        assert_eq!(call.id, "ws_123");
        assert!(
            call.action.is_none(),
            "the raw strict parse carries no backfill (the dialect layer owns it): {:?}",
            call.action
        );
    }

    /// W2-3 (RED today → GREEN post-cut): an action-less terminal
    /// web_search_call frame must ingest instead of fataling mid-session.
    /// The sentinel action is filled on ingress (donor
    /// `fill_missing_web_search_action`, open-grok 049664b5 client.rs:503-515)
    /// and never reaches the wire (the D3 strip sites).
    #[test]
    fn ingress77_actionless_web_search_done_ingests_with_sentinel_action() {
        let event = deserialize_response_event_for_dialect(
            INGRESS77_ACTIONLESS_WEB_SEARCH_DONE,
            ResponsesWireDialect::Codex,
            "codex-hermetic",
        )
        .expect("RED today: fatal-deser (missing field `action`); GREEN: sentinel-filled parse");
        let Some(rs::ResponseStreamEvent::ResponseOutputItemDone(done)) = event else {
            panic!("expected ResponseOutputItemDone");
        };
        let rs::OutputItem::WebSearchCall(call) = done.item else {
            panic!("expected WebSearchCall output item");
        };
        assert_eq!(call.id, "ws_123");
        assert_eq!(call.status, rs::WebSearchCallStatus::Completed);
        let Some(rs::WebSearchToolCallAction::Search(search)) = call.action else {
            panic!("expected the sentinel search action");
        };
        assert!(
            search.query.as_deref().map_or(true, str::is_empty),
            "the filled action must be the empty-search sentinel"
        );
    }

    /// W2-4 RED pin: a native xAI x_search_call frame is an unknown variant of
    /// rs::OutputItem. Passes at RED; must keep passing at GREEN.
    #[test]
    fn ingress77_native_x_search_strict_parse_fatals_unknown_variant() {
        let err = serde_json::from_str::<rs::ResponseStreamEvent>(INGRESS77_NATIVE_X_SEARCH_ADDED)
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("unknown variant `x_search_call`"),
            "RED expectation drifted: {msg}"
        );
    }

    /// W2-4 (RED today → GREEN post-cut): a native x_search_call output frame
    /// must ingest as the legacy custom_tool_call carrier (donor
    /// `normalize_x_search_call`, open-grok 049664b5 client.rs:557-591) — the
    /// .76/W2-1 carrier contract the replay dialect consumes. The missing
    /// `sequence_number` is synthesized to 0 by the dialect layer
    /// (`normalize_response_event_for_dialect`, client.rs:179) before the
    /// strict parse — pinned per the donor test at open-grok client.rs:6727.
    #[test]
    fn ingress77_native_x_search_call_normalizes_to_custom_tool_call_carrier() {
        let event = deserialize_response_event_for_dialect(
            INGRESS77_NATIVE_X_SEARCH_ADDED,
            ResponsesWireDialect::Xai,
            "grok-hermetic",
        )
        .expect("RED today: fatal-deser (unknown variant `x_search_call`); GREEN: carrier parse");
        let Some(rs::ResponseStreamEvent::ResponseOutputItemAdded(added)) = event else {
            panic!("expected ResponseOutputItemAdded");
        };
        assert_eq!(
            added.sequence_number, 0,
            "dialect layer synthesizes the missing sequence_number"
        );
        let rs::OutputItem::CustomToolCall(call) = added.item else {
            panic!("expected the normalized custom_tool_call carrier");
        };
        assert_eq!(call.id, "xs_123");
        assert_eq!(call.call_id, "xs_123");
        assert_eq!(call.name, "x_search");
        assert_eq!(call.input, "{\"query\":\"current xAI news\"}");
    }

    /// NF-1 RED pin: an id-less custom_tool_call frame fatals the strict
    /// parse with `missing field `id``. Passes at RED; must keep passing at
    /// GREEN.
    #[test]
    fn ingress77_idless_custom_tool_call_strict_parse_fatals_missing_id() {
        let err = serde_json::from_str::<rs::ResponseStreamEvent>(
            INGRESS77_IDLESS_CUSTOM_TOOL_CALL_ADDED,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("missing field `id`"),
            "RED expectation drifted: {msg}"
        );
    }

    /// NF-1 (RED today → GREEN post-cut): an id-less custom_tool_call frame
    /// must ingest with the id filled from call_id (donor
    /// `fill_missing_custom_tool_call_id`, open-grok 049664b5 client.rs:678-695).
    #[test]
    fn ingress77_idless_custom_tool_call_ingests_with_id_filled_from_call_id() {
        let event = deserialize_response_event_for_dialect(
            INGRESS77_IDLESS_CUSTOM_TOOL_CALL_ADDED,
            ResponsesWireDialect::Xai,
            "grok-hermetic",
        )
        .expect("RED today: fatal-deser (missing field `id`); GREEN: filled parse");
        let Some(rs::ResponseStreamEvent::ResponseOutputItemAdded(added)) = event else {
            panic!("expected ResponseOutputItemAdded");
        };
        let rs::OutputItem::CustomToolCall(call) = added.item else {
            panic!("expected CustomToolCall output item");
        };
        assert_eq!(call.id, "call_custom_1");
        assert_eq!(call.call_id, "call_custom_1");
        assert_eq!(call.name, "code");
        assert_eq!(call.input, "");
    }

    /// Seam-level pin (donor client.rs:4655 pattern; our precedent is
    /// `idless_compaction_output_uses_typed_sentinel_only` at client.rs:5058):
    /// `repair_output_item` must make the action-less web_search_call item
    /// re-parse through the strict typed boundary. RED today: the re-parse
    /// fails; GREEN post-cut: it parses with the sentinel action.
    #[test]
    fn ingress77_repair_actionless_web_search_item() {
        let frame: serde_json::Value =
            serde_json::from_str(INGRESS77_ACTIONLESS_WEB_SEARCH_DONE).unwrap();
        let mut item = frame["item"].clone();
        repair_output_item(&mut item);
        let typed: rs::OutputItem = serde_json::from_value(item)
            .expect("RED today: missing field `action`; GREEN: sentinel-filled parse");
        let rs::OutputItem::WebSearchCall(call) = typed else {
            panic!("expected WebSearchCall");
        };
        let Some(rs::WebSearchToolCallAction::Search(search)) = call.action else {
            panic!("expected the sentinel search action");
        };
        assert!(search.query.as_deref().map_or(true, str::is_empty));
        assert!(search.sources.is_none_or(|sources| sources.is_empty()));
    }

    /// Seam-level pin: `repair_output_item` must normalize the native
    /// x_search_call item to the custom_tool_call carrier in place (the item's
    /// `type` is rewritten; the four carrier fields are donor-pinned).
    #[test]
    fn ingress77_repair_native_x_search_item() {
        let frame: serde_json::Value =
            serde_json::from_str(INGRESS77_NATIVE_X_SEARCH_ADDED).unwrap();
        let mut item = frame["item"].clone();
        repair_output_item(&mut item);
        assert_eq!(
            item["type"], "custom_tool_call",
            "the normalized item must ride the legacy carrier"
        );
        let typed: rs::OutputItem =
            serde_json::from_value(item).expect("RED today: unknown variant; GREEN: carrier parse");
        let rs::OutputItem::CustomToolCall(call) = typed else {
            panic!("expected CustomToolCall");
        };
        assert_eq!(call.id, "xs_123");
        assert_eq!(call.call_id, "xs_123");
        assert_eq!(call.name, "x_search");
        assert_eq!(call.input, "{\"query\":\"current xAI news\"}");
    }

    /// Seam-level pin: `repair_output_item` must fill the missing id on an
    /// id-less custom_tool_call item from its call_id.
    #[test]
    fn ingress77_repair_idless_custom_tool_call_item() {
        let frame: serde_json::Value =
            serde_json::from_str(INGRESS77_IDLESS_CUSTOM_TOOL_CALL_ADDED).unwrap();
        let mut item = frame["item"].clone();
        repair_output_item(&mut item);
        let typed: rs::OutputItem = serde_json::from_value(item)
            .expect("RED today: missing field `id`; GREEN: filled parse");
        let rs::OutputItem::CustomToolCall(call) = typed else {
            panic!("expected CustomToolCall");
        };
        assert_eq!(call.id, "call_custom_1");
    }

    /// T13 (SDD §4, plumbing): `SamplerConfig.ultra_wire_effort` flows into
    /// `ClientDefaults` — the value the three egress sites pass to
    /// `provider::patch_responses_request` (AXIS 1).
    #[test]
    fn ultra_wire_effort_flows_config_to_defaults() {
        let client = SamplingClient::new(SamplerConfig {
            model_family: Some("qwen".into()),
            ultra_wire_effort: Some(ReasoningEffort::Xhigh),
            ..SamplerConfig::default()
        })
        .expect("sampling client");
        assert_eq!(
            client.defaults.ultra_wire_effort,
            Some(ReasoningEffort::Xhigh)
        );
    }

    /// apex-ayl.69 (XW-EMPTYID-1) ordering pin (sdd-69 §3 case 4,
    /// already-GREEN pin): the first-send empty-id patch runs BEFORE the
    /// strict projector on every send path, so strict rows keep the
    /// REPLAY-1 behavior — the projector strips the (synthesized) id
    /// afterwards, exactly as it strips ids today.
    #[test]
    fn emptyid_patch_then_strict_projector_still_strips_id() {
        let mut body = serde_json::json!({
            "input": [
                {
                    "type": "reasoning",
                    "id": "",
                    "summary": [ { "type": "summary_text", "text": "t" } ]
                }
            ]
        });
        xai_grok_sampling_types::patch_reasoning_empty_ids(&mut body, "gpt-5.6-terra");
        assert!(
            body["input"][0]["id"]
                .as_str()
                .is_some_and(|s| s.starts_with("xw_")),
            "send-time patch must synthesize the xw_ id before the strict projector runs"
        );
        crate::provider::project_strict_responses_input(&mut body, true);
        assert!(
            body["input"][0].get("id").is_none(),
            "strict rows keep REPLAY-1: the projector strips the reasoning id afterwards"
        );
    }

    /// apex-6c6: a `tool_search_call` frame must not kill the turn.
    ///
    /// Every `data:` frame of the two real ratchet-live captures (wire2-live3) goes through the
    /// exact per-frame decode the production stream loop invokes (`decode_responses_sse_frame_for_model`,
    /// the `scan` arm at the Responses stream builder) with the capture's own dialect and model
    /// (`Codex` / `gpt-5.5`, per `req-00*.json`). The turn SURVIVES iff no frame returns `Err`:
    /// the stream loop turns a decode `Err` into `SamplingEvent::Failed` and ends the turn.
    /// Before the async-openai 0.42.1 bump the `tool_search_call` items die here with
    /// `unknown variant` and the turn is killed.
    ///
    /// The structural guard walks the PARSED frames (never substrings, FOOTGUNS C1) and asserts
    /// the captures still carry the discovery shapes this test claims to cover, so a stale or
    /// truncated capture fails the test instead of passing vacuously.
    ///
    /// Banked verbatim (X1): the in-tree fixtures are byte-identical copies of the
    /// plans-repo captures in ratchet-capture/captures/2026-09-25-ratchet-live/wire2-live3/ —
    ///   tool_search_call_frames_resp-003.sse  sha256 1a12a2bb34d80d2742834e7b4e49be246834025aebf63d357277532819b7eb5c
    ///   tool_search_call_frames_resp-004.sse  sha256 9be52e43326361b38a5a35d51e4bbee1d6185daf997fac1595b947c3c42acc03
    #[test]
    fn tool_search_call_frames_do_not_kill_the_turn() {
        const CAPTURES: &[&str] = &[
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/tool_search_call_frames_resp-003.sse"
            ),
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/tool_search_call_frames_resp-004.sse"
            ),
        ];
        let mut saw_discovery_item = false;
        let mut saw_tool_search_tool = false;
        let mut saw_namespace_tool = false;
        for path in CAPTURES {
            let sse = std::fs::read_to_string(path)
                .unwrap_or_else(|e| panic!("apex-6c6 capture missing at {path}: {e}"));
            let mut frame_no = 0usize;
            let mut fatal: Vec<(usize, String)> = Vec::new();
            for line in sse.lines() {
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    continue;
                }
                frame_no += 1;
                // Structural guard over the parsed frame.
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(data) {
                    let output_has_discovery = value
                        .pointer("/response/output")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|out| {
                            out.iter().any(|i| {
                                i.get("type").and_then(serde_json::Value::as_str)
                                    == Some("tool_search_call")
                            })
                        });
                    if value
                        .pointer("/item/type")
                        .and_then(serde_json::Value::as_str)
                        == Some("tool_search_call")
                        || output_has_discovery
                    {
                        saw_discovery_item = true;
                    }
                    if let Some(tools) = value
                        .pointer("/response/tools")
                        .and_then(serde_json::Value::as_array)
                    {
                        let kinds: Vec<&str> = tools
                            .iter()
                            .filter_map(|t| t.get("type").and_then(serde_json::Value::as_str))
                            .collect();
                        if kinds.iter().any(|&k| k == "tool_search") {
                            saw_tool_search_tool = true;
                        }
                        if kinds.iter().any(|&k| k == "namespace") {
                            saw_namespace_tool = true;
                        }
                    }
                }
                let decoded = decode_responses_sse_frame_for_model(
                    "",
                    data,
                    ResponsesWireDialect::Codex,
                    "gpt-5.5",
                );
                if let Err(error) = decoded {
                    fatal.push((frame_no, error.to_string()));
                }
            }
            assert!(frame_no > 0, "no data frames parsed from {path}");
            assert!(
                fatal.is_empty(),
                "turn dies in {path}: {frame_no} frames decoded, fatal: {fatal:?}"
            );
        }
        assert!(
            saw_discovery_item,
            "captures no longer carry a tool_search_call item; re-pin the capture"
        );
        assert!(
            saw_tool_search_tool,
            "captures no longer carry an echoed tool_search tool; re-pin the capture"
        );
        assert!(
            saw_namespace_tool,
            "captures no longer carry an echoed namespace tool; re-pin the capture"
        );
    }

    const MDS_SECRET: &str = "MSS_STOP_EXTENSION_SENTINEL";
    const MDS_ORDINARY: &str = "MSS_ORDINARY_DIAG_SENTINEL";

    struct MdsSuccessCase {
        name: &'static str,
        frames: Vec<(String, String)>,
    }

    fn mds_start(details: &str) -> String {
        format!(
            r#"{{"type":"message_start","message":{{"id":"mds-message","type":"message","role":"assistant","model":"mds-model","content":[],"usage":{{"input_tokens":17,"output_tokens":0}}{details}}}}}"#
        )
    }

    fn mds_terminal(details: &str, extra: &str) -> String {
        format!(
            r#"{{"type":"message_delta","delta":{{"stop_reason":"refusal","stop_sequence":"ordinary-end"{details}}},"usage":{{"input_tokens":19,"output_tokens":23,"cache_read_input_tokens":11,"cache_creation_input_tokens":13}}{extra}}}"#
        )
    }

    fn mds_success_cases() -> Vec<MdsSuccessCase> {
        const DETAILS: &str = r#","stop_details":{"type":"refusal","category":"ordinary-category","explanation":"MSS_ORDINARY_DIAG_SENTINEL","fallback_has_prefill_claim":true,"resumable":false}"#;
        const TOKEN: &str = r#","stop_details":{"type":"refusal","category":"ordinary-category","explanation":"MSS_ORDINARY_DIAG_SENTINEL","fallback_credit_token":"MSS_STOP_EXTENSION_SENTINEL","resumable":false}"#;
        const MASKED: &str = r#","stop_details":{"type":"refusal","category":"ordinary-category","explanation":"MSS_ORDINARY_DIAG_SENTINEL","fallback_credit_token":"[REDACTED_STOP_EXTENSION]","resumable":false}"#;
        const ESCAPED: &str = r#", "stop\u005fdetails" : {"fallback_credit_\u0074oken" : "MSS_STOP_EXTENSION_SEN\u0054INEL", "explanation":"MSS_ORDINARY_DIAG_SENTINEL"}"#;
        const ESCAPED_MASKED: &str = r#", "stop\u005fdetails" : {"fallback_credit_\u0074oken" : "[REDACTED_STOP_EXTENSION]", "explanation":"MSS_ORDINARY_DIAG_SENTINEL"}"#;
        const DUPLICATES: &str = r#","stop_details":{"fallback_credit_token":"MSS_STOP_EXTENSION_SENTINEL","n":1e+02,"n":-0,"fallback_credit_token":{"nested":["MSS_STOP_EXTENSION_SENTINEL",false]},"explanation":"MSS_ORDINARY_DIAG_SENTINEL"}"#;
        const DUPLICATES_MASKED: &str = r#","stop_details":{"fallback_credit_token":"[REDACTED_STOP_EXTENSION]","n":1e+02,"n":-0,"fallback_credit_token":"[REDACTED_STOP_EXTENSION]","explanation":"MSS_ORDINARY_DIAG_SENTINEL"}"#;
        const UNRELATED: &str = r#","tool_input":{"stop_details":{"fallback_credit_token":"MSS_ORDINARY_DIAG_SENTINEL"}},"text":"fallback_credit_token stop_details","number":1.2300e+02,"number":-0,"escaped":"\u0061\/b""#;
        let variants = [
            ("ordinary", "", "", DETAILS, DETAILS, UNRELATED, UNRELATED),
            (
                "null-details",
                ",\"stop_details\":null",
                ",\"stop_details\":null",
                ",\"stop_details\":null",
                ",\"stop_details\":null",
                "",
                "",
            ),
            (
                "null-token",
                "",
                "",
                r#","stop_details":{"fallback_credit_token":null}"#,
                r#","stop_details":{"fallback_credit_token":null}"#,
                "",
                "",
            ),
            ("start-token", TOKEN, MASKED, DETAILS, DETAILS, "", ""),
            (
                "terminal-token",
                "",
                "",
                TOKEN,
                MASKED,
                UNRELATED,
                UNRELATED,
            ),
            (
                "escaped-selected",
                ESCAPED,
                ESCAPED_MASKED,
                ESCAPED,
                ESCAPED_MASKED,
                "",
                "",
            ),
            (
                "duplicate-selected",
                "",
                "",
                DUPLICATES,
                DUPLICATES_MASKED,
                "",
                "",
            ),
            (
                "top-level-selected",
                "",
                "",
                DETAILS,
                DETAILS,
                TOKEN,
                MASKED,
            ),
            (
                "empty-token",
                "",
                "",
                r#","stop_details":{"fallback_credit_token":""}"#,
                r#","stop_details":{"fallback_credit_token":"[REDACTED_STOP_EXTENSION]"}"#,
                "",
                "",
            ),
            (
                "boolean-token",
                "",
                "",
                r#","stop_details":{"fallback_credit_token":false}"#,
                r#","stop_details":{"fallback_credit_token":"[REDACTED_STOP_EXTENSION]"}"#,
                "",
                "",
            ),
            (
                "numeric-token",
                "",
                "",
                r#","stop_details":{"fallback_credit_token":-0.00e+2}"#,
                r#","stop_details":{"fallback_credit_token":"[REDACTED_STOP_EXTENSION]"}"#,
                "",
                "",
            ),
        ];
        variants
            .into_iter()
            .map(|(name, start, start_view, terminal, terminal_view, extra, extra_view)| {
                let mut frames = vec![(mds_start(start), mds_start(start_view))];
                for raw in [
                    r#"{"type":"content_block_start","index":7,"content_block":{"type":"text","text":""}}"#,
                    r#"{ "type":"content_block_delta", "index":7, "delta":{"type":"text_delta","text":"MSS_ORDINARY_DIAG_SENTINEL"}, "ordinary":1e+02, "ordinary":-0 }"#,
                    r#"{"type":"content_block_stop","index":7}"#,
                ] {
                    frames.push((raw.to_owned(), raw.to_owned()));
                }
                frames.push((mds_terminal(terminal, extra), mds_terminal(terminal_view, extra_view)));
                frames.push((r#"{"type":"message_stop"}"#.to_owned(), r#"{"type":"message_stop"}"#.to_owned()));
                MdsSuccessCase { name, frames }
            })
            .collect()
    }

    #[derive(Clone, Default)]
    struct MdsLog(std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>);

    struct MdsRecordWriter {
        log: MdsLog,
        bytes: Vec<u8>,
    }

    impl std::io::Write for MdsRecordWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Drop for MdsRecordWriter {
        fn drop(&mut self) {
            self.log
                .0
                .lock()
                .unwrap()
                .push(std::mem::take(&mut self.bytes));
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for MdsLog {
        type Writer = MdsRecordWriter;

        fn make_writer(&'a self) -> Self::Writer {
            MdsRecordWriter {
                log: self.clone(),
                bytes: Vec::new(),
            }
        }
    }

    struct MdsOutput {
        text: String,
        records: Vec<String>,
    }

    impl MdsLog {
        fn output(&self, observations: &[MdsObservation]) -> MdsOutput {
            let records: Vec<_> = self
                .0
                .lock()
                .unwrap()
                .iter()
                .map(|bytes| {
                    let text = String::from_utf8(bytes.clone()).unwrap();
                    mds_normalize_endpoints(text, observations)
                })
                .collect();
            let text = records.concat();
            MdsOutput { text, records }
        }
    }

    struct MdsServer {
        base_url: String,
        shutdown: tokio::sync::oneshot::Sender<()>,
        task: tokio::task::JoinHandle<()>,
        requests: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    }

    impl MdsServer {
        async fn finish(mut self) -> Vec<serde_json::Value> {
            let _ = self.shutdown.send(());
            match tokio::time::timeout(std::time::Duration::from_secs(10), &mut self.task).await {
                Ok(result) => result.expect("MDS_HTTP_SERVER_COMPLETED"),
                Err(_) => {
                    self.task.abort();
                    let _ = self.task.await;
                    panic!("MDS_HTTP_SHUTDOWN_DEADLINE");
                }
            }
            self.requests.lock().unwrap().clone()
        }
    }

    async fn mds_server(body: Vec<u8>, content_type: &'static str) -> MdsServer {
        let marker = body
            .windows(18)
            .position(|w| w == &MDS_SECRET.as_bytes()[..18]);
        let cut = marker
            .map_or(body.len() / 2, |offset| offset + 9)
            .max(3)
            .min(body.len());
        let chunks = [body[..cut].to_vec(), body[cut..].to_vec()];
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = requests.clone();
        let app = axum::Router::new().route(
            "/v1/messages",
            axum::routing::post(move |request: axum::body::Bytes| {
                let chunks = chunks.clone();
                let captured = captured.clone();
                async move {
                    captured
                        .lock()
                        .unwrap()
                        .push(serde_json::from_slice(&request).unwrap());
                    let stream =
                        futures_util::stream::iter(chunks.into_iter().map(Ok::<_, std::io::Error>));
                    axum::response::Response::builder()
                        .status(200)
                        .header("content-type", content_type)
                        .body(axum::body::Body::from_stream(stream))
                        .unwrap()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        MdsServer {
            base_url,
            shutdown,
            task,
            requests,
        }
    }

    fn mds_sse(frames: &[(String, String)]) -> Vec<u8> {
        let mut wire = String::from("\u{feff}");
        for (raw, _) in frames {
            for line in raw.split('\n') {
                wire.push_str("data: ");
                wire.push_str(line);
                wire.push_str("\r\n");
            }
            wire.push_str("\r\n");
        }
        wire.push_str("data: [DONE]\r\n\r\n");
        wire.into_bytes()
    }

    fn mds_config(base_url: &str) -> SamplerConfig {
        SamplerConfig {
            api_key: Some("mds-synthetic-test-key".to_owned()),
            base_url: base_url.to_owned(),
            model: "mds-model".to_owned(),
            api_backend: ApiBackend::Messages,
            auth_scheme: AuthScheme::Bearer,
            max_completion_tokens: Some(128),
            max_retries: Some(0),
            ..SamplerConfig::default()
        }
    }

    struct MdsObservation {
        name: &'static str,
        base_url: String,
        outcome: serde_json::Value,
    }

    // Infer the public request type without a sampler-types dependency in telemetry.
    fn mds_default_request<T: Default, R>(_: impl FnOnce(T) -> R) -> T {
        T::default()
    }

    fn mds_success_observations(dispatch: &tracing::Dispatch) -> Vec<MdsObservation> {
        tracing::dispatcher::with_default(dispatch, || {
            tracing::callsite::rebuild_interest_cache();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut observations = Vec::new();
                for case in mds_success_cases() {
                    let span = tracing::info_span!(target: "sampling_log", "mds_diagnostic", case = case.name);
                    let observed = async {
                        let server = mds_server(mds_sse(&case.frames), "text/event-stream").await;
                        let base_url = server.base_url.clone();
                        let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                            let client = SamplingClient::new(mds_config(&base_url)).map_err(|e| e.to_string())?;
                            let mut request = mds_default_request(|r| client.conversation_messages(r));
                            request.items.push(serde_json::from_value(serde_json::json!({
                                "type": "user", "content": [{"type": "text", "text": "diagnostic request"}]
                            })).map_err(|e| e.to_string())?);
                            let response = client.conversation_collect_with_idle_timeout(
                                request, std::time::Duration::from_secs(5),
                            ).await.map_err(|e| e.to_string())?;
                            Ok::<_, String>(serde_json::json!({
                                "text": response.assistant().map(|a| a.content.as_ref()),
                                "stop_reason": response.stop_reason,
                                "usage": response.usage,
                                "raw_stop_reason": response.raw_stop_reason,
                                "stop_sequence": response.stop_sequence,
                                "message_id": response.message_id,
                                "stop_message": response.stop_message,
                            }))
                        }).await;
                        let requests = server.finish().await;
                        assert_eq!(requests.len(), 1, "MDS_HTTP_REQUEST_COUNT: {} result={result:?}", case.name);
                        assert_eq!(requests[0]["model"], "mds-model");
                        assert_eq!(requests[0]["stream"], true);
                        let outcome = result.expect("MDS_HTTP_DEADLINE").expect("MDS_STRICT_PARSER_SUCCESS");
                        let terminal: serde_json::Value = serde_json::from_str(&case.frames[4].0).unwrap();
                        assert_eq!(outcome, serde_json::json!({
                            "text": "",
                            "stop_reason": "content_filter",
                            "usage": {
                                "prompt_tokens": 43, "completion_tokens": 23, "total_tokens": 66,
                                "reasoning_tokens": 0, "cached_prompt_tokens": 11,
                                "cache_creation_prompt_tokens": 13, "cache_creation_5m_input_tokens": 0,
                                "cache_creation_1h_input_tokens": 0,
                            },
                            "raw_stop_reason": "refusal", "stop_sequence": "ordinary-end",
                            "message_id": "mds-message",
                            "stop_message": terminal.pointer("/delta/stop_details/explanation"),
                        }), "MDS_SUCCESS_OUTCOME: {}", case.name);
                        MdsObservation { name: case.name, base_url, outcome }
                    }.instrument(span).await;
                    observations.push(observed);
                }
                observations
            })
        })
    }

    fn mds_normalize_endpoints(mut output: String, observations: &[MdsObservation]) -> String {
        for observation in observations {
            output = output.replace(&observation.base_url, "http://127.0.0.1:PORT/v1");
        }
        output
    }

    fn mds_ordinary_success() -> (MdsOutput, Vec<MdsObservation>) {
        let buffer = MdsLog::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(buffer.clone())
            .finish();
        let observations = mds_success_observations(&tracing::Dispatch::new(subscriber));
        (buffer.output(&observations), observations)
    }
    fn mds_expected_ordinary_success() -> Vec<String> {
        let mut records = Vec::new();
        for case in mds_success_cases() {
            let prefix = format!(
                " INFO mds_diagnostic{{case=\"{}\"}}: sampling_log: ",
                case.name
            );
            records.push(format!("{prefix}event=\"client_new\" base_url=http://127.0.0.1:PORT/v1 model=mds-model api_backend=Messages auth_scheme={} request_compression=None reasoning_effort=\"unset\" has_api_key=true has_bearer_resolver=false has_authorization_header=true has_x_api_key_header=false\n", "Bearer"));
            for (_, view) in case.frames {
                records.push(format!(
                    "{prefix}event=\"sse_chunk\" backend=\"messages\" data={view}\n"
                ));
            }
        }
        records
    }

    fn mds_assert_ordinary_success(output: &MdsOutput, observations: &[MdsObservation]) {
        let records: Vec<_> = output
            .records
            .iter()
            .filter(|record| {
                record.contains("event=\"client_new\"") || record.contains("event=\"sse_chunk\"")
            })
            .cloned()
            .collect();
        println!(
            "MDS_SUCCESS_OBSERVATION {}",
            serde_json::json!({
                "mode": "ordinary", "records": records, "output": output.text,
                "cases": observations.iter().map(|o| serde_json::json!({
                    "name": o.name, "outcome": o.outcome, "status": 200,
                })).collect::<Vec<_>>(),
            })
        );
        let expected = mds_expected_ordinary_success();
        assert_eq!(
            records.len(),
            expected.len(),
            "MDS_ORDINARY_LIVE_RECORD_COUNT"
        );
        assert_eq!(
            &records[..21],
            &expected[..21],
            "MDS_ORDINARY_SSE_PRESERVATION"
        );
        println!("MDS_ORDINARY_PRESERVATION_PASSED cases=3 records=21");
        assert!(
            !output.text.contains("MSS_STOP_EXTENSION_"),
            "MDS_SSE_MARKER_ABSENCE ordinary output"
        );
        assert_eq!(records, expected, "MDS_SELECTIVE_SSE_PRESERVATION");
        println!(
            "MDS_SUCCESS_ASSERTIONS_PASSED mode=ordinary cases={}",
            observations.len()
        );
    }

    #[serial]
    #[test]
    fn mss_u4_stop_extension_not_in_success_sse_logs() {
        let (output, observations) = mds_ordinary_success();
        mds_assert_ordinary_success(&output, &observations);
    }

    const MDS_UNAVAILABLE: &str = "[UNAVAILABLE: unprojectable sensitive stop metadata]";

    struct MdsStreamErrorCase {
        name: &'static str,
        raw: String,
        view: String,
        required_error: &'static str,
        projection_reason: Option<&'static str>,
    }

    fn mds_error_delta(details: &str, usage: &str) -> String {
        format!(
            r#"{{"type":"message_delta","delta":{{"stop_reason":"refusal","stop_sequence":"ordinary-end"{details}}},"usage":{usage},"ordinary":1e+02,"ordinary":-0}}"#
        )
    }

    fn mds_stream_error_cases() -> Vec<MdsStreamErrorCase> {
        const ORDINARY: &str = r#","stop_details":{"type":"refusal","category":"ordinary-category","explanation":"MSS_ORDINARY_DIAG_SENTINEL","resumable":false}"#;
        const SECRET: &str = r#","stop_details":{"type":"refusal","category":"ordinary-category","explanation":"MSS_ORDINARY_DIAG_SENTINEL","fallback_credit_token":"MSS_STOP_EXTENSION_SENTINEL","resumable":false}"#;
        const MASKED: &str = r#","stop_details":{"type":"refusal","category":"ordinary-category","explanation":"MSS_ORDINARY_DIAG_SENTINEL","fallback_credit_token":"[REDACTED_STOP_EXTENSION]","resumable":false}"#;
        const ESCAPED: &str = r#", "stop\u005fdetails" : {"explanation":"MSS_ORDINARY_DIAG_SENTINEL", "fallback_credit_\u0074oken":"MSS_STOP_EXTENSION_SEN\u0054INEL"}"#;
        const ESCAPED_VIEW: &str = r#", "stop\u005fdetails" : {"explanation":"MSS_ORDINARY_DIAG_SENTINEL", "fallback_credit_\u0074oken":"[REDACTED_STOP_EXTENSION]"}"#;
        const WRONG: &str = r#"{"output_tokens":"MSS_ORDINARY_DIAG_SENTINEL"}"#;
        const MISSING: &str = "missing field `output_tokens`";
        const WRONG_REASON: &str =
            "invalid type: string \"MSS_ORDINARY_DIAG_SENTINEL\", expected u32";
        let ordinary_cases = [
            ("stream-ordinary-missing", ORDINARY, ORDINARY, "{}", MISSING),
            (
                "stream-ordinary-wrong-type",
                ORDINARY,
                ORDINARY,
                WRONG,
                WRONG_REASON,
            ),
            ("stream-mixed-missing", SECRET, MASKED, "{}", MISSING),
            (
                "stream-mixed-wrong-type",
                SECRET,
                MASKED,
                WRONG,
                WRONG_REASON,
            ),
            (
                "stream-escaped-selected",
                ESCAPED,
                ESCAPED_VIEW,
                "{}",
                MISSING,
            ),
            (
                "stream-null-selected",
                r#","stop_details":{"fallback_credit_token":null}"#,
                r#","stop_details":{"fallback_credit_token":null}"#,
                "{}",
                MISSING,
            ),
            (
                "stream-structured-selected",
                r#","stop_details":{"fallback_credit_token":{"nested":["MSS_STOP_EXTENSION_SENTINEL",false]},"explanation":"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                r#","stop_details":{"fallback_credit_token":"[REDACTED_STOP_EXTENSION]","explanation":"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                "{}",
                MISSING,
            ),
            (
                "stream-selected-number-error",
                r#","stop_details":{"fallback_credit_token":1e99999,"explanation":"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                r#","stop_details":{"fallback_credit_token":"[REDACTED_STOP_EXTENSION]","explanation":"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                r#"{"output_tokens":2}"#,
                "number out of range",
            ),
        ];
        let mut cases: Vec<_> = ordinary_cases
            .into_iter()
            .map(
                |(name, raw, view, usage, required_error)| MdsStreamErrorCase {
                    name,
                    raw: mds_error_delta(raw, usage),
                    view: mds_error_delta(view, usage),
                    required_error,
                    projection_reason: None,
                },
            )
            .collect();
        for (name, raw, view, required_error, projection_reason) in [
            (
                "stream-ordinary-truncated",
                r#"{"type":"message_delta","ordinary":"MSS_ORDINARY_DIAG_SENTINEL"#,
                r#"{"type":"message_delta","ordinary":"MSS_ORDINARY_DIAG_SENTINEL"#,
                "EOF while parsing a string",
                None,
            ),
            (
                "stream-sensitive-truncated",
                r#"{"type":"message_delta","delta":{"stop_details":{"fallback_credit_token":"MSS_STOP_EXTENSION_SENTINEL"#,
                MDS_UNAVAILABLE,
                "EOF while parsing a string",
                Some("truncated_selected_value"),
            ),
            (
                "stream-ordinary-invalid-key",
                r#"{"type":"message_delta","delta":{"stop_details":{"ordinary_\uZZZZ":"MSS_ORDINARY_DIAG_SENTINEL"}},"usage":{}}"#,
                r#"{"type":"message_delta","delta":{"stop_details":{"ordinary_\uZZZZ":"MSS_ORDINARY_DIAG_SENTINEL"}},"usage":{}}"#,
                "invalid escape",
                None,
            ),
            (
                "stream-sensitive-invalid-key",
                r#"{"type":"message_delta","delta":{"stop_details":{"fallback_credit_\uZZZZ":"MSS_STOP_EXTENSION_SENTINEL"}},"usage":{}}"#,
                MDS_UNAVAILABLE,
                "invalid escape",
                Some("ambiguous_relevant_key"),
            ),
        ] {
            cases.push(MdsStreamErrorCase {
                name,
                raw: raw.to_owned(),
                view: view.to_owned(),
                required_error,
                projection_reason,
            });
        }
        cases.push(MdsStreamErrorCase {
            name: "stream-mixed-trailing-malformed",
            raw: format!(r#"{{"type":"message_delta","delta":{{"stop_reason":"refusal"{SECRET}}},"usage":{{}},"ordinary":"#),
            view: format!(r#"{{"type":"message_delta","delta":{{"stop_reason":"refusal"{MASKED}}},"usage":{{}},"ordinary":"#),
            required_error: "EOF while parsing a value",
            projection_reason: None,
        });
        cases.push(MdsStreamErrorCase {
            name: "stream-multiline-mixed",
            raw: format!("{{\n\"type\":\"message_delta\",\n\"delta\":{{\"stop_reason\":\"refusal\"{SECRET}}},\n\"usage\":{{}}\n}}"),
            view: format!("{{\n\"type\":\"message_delta\",\n\"delta\":{{\"stop_reason\":\"refusal\"{MASKED}}},\n\"usage\":{{}}\n}}"),
            required_error: MISSING,
            projection_reason: None,
        });
        cases.extend(mds_stream_structural_error_cases());
        cases.extend(mds_stream_split_scalar_cases());
        cases
    }

    fn mds_stream_error_observations(dispatch: &tracing::Dispatch) -> Vec<MdsObservation> {
        tracing::dispatcher::with_default(dispatch, || {
            tracing::callsite::rebuild_interest_cache();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut observations = Vec::new();
                for case in mds_stream_error_cases() {
                    let span = tracing::info_span!(target: "sampling_log", "mds_diagnostic", case = case.name);
                    let observed = async {
                        let start = mds_start("");
                        let frames = vec![(start.clone(), start), (case.raw.clone(), case.view.clone())];
                        let server = mds_server(mds_sse(&frames), "text/event-stream").await;
                        let base_url = server.base_url.clone();
                        let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                            let client = SamplingClient::new(mds_config(&base_url)).map_err(|e| e.to_string())?;
                            let mut request = mds_default_request(|r| client.conversation_messages(r));
                            request.items.push(serde_json::from_value(serde_json::json!({
                                "type": "user", "content": [{"type": "text", "text": "diagnostic request"}]
                            })).map_err(|e| e.to_string())?);
                            let (mut events, _) = client.conversation_stream_messages(request)
                                .await.map_err(|e| e.to_string())?;
                            let first = std::future::poll_fn(|cx| events.as_mut().poll_next(cx)).await
                                .ok_or("MDS_STREAM_START_ABSENT")?.map_err(|e| e.to_string())?;
                            let first = serde_json::to_value(first).map_err(|e| e.to_string())?;
                            let error = match std::future::poll_fn(|cx| events.as_mut().poll_next(cx)).await {
                                Some(Err(error)) => error,
                                other => return Err(format!("MDS_EXPECTED_STREAM_SERIALIZATION: {other:?}")),
                            };
                            let info = crate::SamplingErrorInfo::from(&error);
                            if info.kind != crate::SamplingErrorKind::Serialization {
                                return Err(format!("MDS_WRONG_STREAM_ERROR: {:?}", info.kind));
                            }
                            Ok::<_, String>(serde_json::json!({
                                "kind": "serialization", "error": info.message,
                                "retryable": info.is_retryable, "first_event": first,
                            }))
                        }).await;
                        let requests = server.finish().await;
                        assert_eq!(requests.len(), 1, "MDS_STREAM_HTTP_REQUEST_COUNT: {} result={result:?}", case.name);
                        assert_eq!(requests[0]["stream"], true);
                        assert_eq!(requests[0]["model"], "mds-model");
                        let outcome = result.expect("MDS_STREAM_HTTP_DEADLINE").expect("MDS_STREAM_PRIMARY_SERIALIZATION");
                        assert_eq!(outcome["first_event"]["type"], "message_start");
                        assert_eq!(outcome["first_event"]["message"]["id"], "mds-message");
                        assert_eq!(outcome["retryable"], false);
                        assert!(outcome["error"].as_str().unwrap().contains(case.required_error), "MDS_STREAM_PRIMARY_REASON: {} {outcome}", case.name);
                        MdsObservation { name: case.name, base_url, outcome }
                    }.instrument(span).await;
                    observations.push(observed);
                }
                observations
            })
        })
    }

    fn mds_ordinary_stream_errors() -> (MdsOutput, Vec<MdsObservation>) {
        let buffer = MdsLog::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(buffer.clone())
            .finish();
        let observations = mds_stream_error_observations(&tracing::Dispatch::new(subscriber));
        (buffer.output(&observations), observations)
    }

    fn mds_stream_error_fields<'a>(record: &'a str, name: &str) -> (&'a str, &'a str) {
        let prefix = format!(
            "ERROR mds_diagnostic{{case=\"{name}\"}}: xai_grok_sampler::client: Failed to deserialize MessageStreamEvent from stream error="
        );
        let fields = record
            .trim_start()
            .strip_prefix(&prefix)
            .expect("MDS_STREAM_EVENT_IDENTITY");
        let fields = fields
            .strip_suffix('\n')
            .expect("MDS_STREAM_RECORD_BOUNDARY");
        fields
            .split_once(" raw_data=")
            .expect("MDS_STREAM_RAW_PRESERVATION")
    }

    fn mds_assert_stream_errors(output: &MdsOutput, observations: &[MdsObservation]) {
        let cases = mds_stream_error_cases();
        let errors: Vec<_> = output
            .records
            .iter()
            .filter(|record| {
                record.contains("Failed to deserialize MessageStreamEvent from stream")
            })
            .collect();
        let sse: Vec<_> = output
            .records
            .iter()
            .filter(|record| record.contains("event=\"sse_chunk\""))
            .collect();
        let clients: Vec<_> = output
            .records
            .iter()
            .filter(|record| record.contains("event=\"client_new\""))
            .collect();
        println!(
            "MDS_STREAM_ERROR_OBSERVATION {}",
            serde_json::json!({
                "mode": "ordinary_stream_error", "records": errors, "sse_records": sse,
                "client_records": clients, "output": output.text,
                "cases": cases.iter().zip(observations).map(|(case, observed)| serde_json::json!({
                    "name": case.name, "raw": case.raw, "view": case.view,
                    "projection_reason": case.projection_reason, "outcome": observed.outcome,
                    "status": 200,
                })).collect::<Vec<_>>(),
            })
        );
        assert_eq!(observations.len(), cases.len(), "MDS_STREAM_CASE_COUNT");
        assert_eq!(clients.len(), cases.len(), "MDS_STREAM_CLIENT_NEW_LIVENESS");
        assert_eq!(errors.len(), cases.len(), "MDS_STREAM_ERROR_CARDINALITY");
        assert_eq!(sse.len(), cases.len() * 2, "MDS_STREAM_PREDECODE_LIVENESS");
        for index in 0..2 {
            let (error, raw) = mds_stream_error_fields(errors[index], cases[index].name);
            let primary = observations[index].outcome["error"]
                .as_str()
                .unwrap()
                .strip_prefix("serialization error: ")
                .unwrap();
            assert_eq!(
                error, primary,
                "MDS_STREAM_ERROR_PRESERVATION: {}",
                cases[index].name
            );
            assert_eq!(
                raw, cases[index].raw,
                "MDS_STREAM_RAW_PRESERVATION: {}",
                cases[index].name
            );
        }
        println!("MDS_STREAM_ORDINARY_PRESERVATION_PASSED cases=2");
        assert!(
            !sse[5].contains("MSS_STOP_EXTENSION_"),
            "MDS_STREAM_D1_PREDECODE_PROTECTED"
        );
        assert!(
            !output.text.contains("MSS_STOP_EXTENSION_"),
            "MDS_STREAM_MARKER_ABSENCE raw_data/error output"
        );
        for (index, (case, observed)) in cases.iter().zip(observations).enumerate() {
            let (error, raw) = mds_stream_error_fields(errors[index], case.name);
            let primary = observed.outcome["error"]
                .as_str()
                .unwrap()
                .strip_prefix("serialization error: ")
                .unwrap();
            let status = case
                .projection_reason
                .map(|reason| format!(" stop_metadata_projection=\"{reason}\""))
                .unwrap_or_default();
            assert_eq!(
                error, primary,
                "MDS_STREAM_DETAILED_ERROR_PRESERVATION: {}",
                case.name
            );
            assert_eq!(
                raw,
                format!("{}{status}", case.view),
                "MDS_STREAM_SELECTIVE_RAW_PRESERVATION: {}",
                case.name
            );
            let prefix = format!(
                " INFO mds_diagnostic{{case=\"{}\"}}: sampling_log: ",
                case.name
            );
            assert_eq!(
                *sse[index * 2],
                format!(
                    "{prefix}event=\"sse_chunk\" backend=\"messages\" data={}\n",
                    mds_start("")
                ),
                "MDS_STREAM_START_DATA_PRESERVATION"
            );
            assert_eq!(
                *sse[index * 2 + 1],
                format!(
                    "{prefix}event=\"sse_chunk\" backend=\"messages\" data={}{status}\n",
                    case.view
                ),
                "MDS_STREAM_PREDECODE_DATA_PRESERVATION: {}",
                case.name
            );
            assert_eq!(
                *clients[index],
                format!(
                    "{prefix}event=\"client_new\" base_url=http://127.0.0.1:PORT/v1 model=mds-model api_backend=Messages auth_scheme={} request_compression=None reasoning_effort=\"unset\" has_api_key=true has_bearer_resolver=false has_authorization_header=true has_x_api_key_header=false\n", "Bearer"
                ),
                "MDS_STREAM_CLIENT_NEW_PRESERVATION"
            );
        }
        println!("MDS_STREAM_ERROR_ASSERTIONS_PASSED cases={}", cases.len());
    }

    #[serial]
    #[test]
    fn mss_diag_stream_parse_error_is_safe() {
        let (output, observations) = mds_ordinary_stream_errors();
        mds_assert_stream_errors(&output, &observations);
    }

    fn mds_stream_structural_error_cases() -> Vec<MdsStreamErrorCase> {
        let mut cases = Vec::new();
        let pairs = [
            (
                "stream-ordinary-unbalanced",
                r#","stop_details":{"ordinary":["MSS_ORDINARY_DIAG_SENTINEL"}"#,
                r#","stop_details":{"ordinary":["MSS_ORDINARY_DIAG_SENTINEL"}"#,
                "expected `,` or `]`",
                None,
            ),
            (
                "stream-selected-unbalanced",
                r#","stop_details":{"fallback_credit_token":["MSS_STOP_EXTENSION_SENTINEL"}"#,
                MDS_UNAVAILABLE,
                "expected `,` or `]`",
                Some("unbalanced_selected_value"),
            ),
            (
                "stream-ordinary-value-boundary",
                r#","stop_details":{"ordinary":oops"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                r#","stop_details":{"ordinary":oops"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                "expected value",
                None,
            ),
            (
                "stream-selected-value-boundary",
                r#","stop_details":{"fallback_credit_token":oops"MSS_STOP_EXTENSION_SENTINEL"}"#,
                MDS_UNAVAILABLE,
                "expected value",
                Some("ambiguous_selected_value"),
            ),
            (
                "stream-ordinary-missing-colon",
                r#","stop_details":{"ordinary" "MSS_ORDINARY_DIAG_SENTINEL"}"#,
                r#","stop_details":{"ordinary" "MSS_ORDINARY_DIAG_SENTINEL"}"#,
                "expected `:`",
                None,
            ),
            (
                "stream-selected-missing-colon",
                r#","stop_details":{"fallback_credit_token" "MSS_STOP_EXTENSION_SENTINEL"}"#,
                MDS_UNAVAILABLE,
                "expected `:`",
                Some("ambiguous_selected_member_separator"),
            ),
            (
                "stream-ordinary-unquoted-key",
                r#","stop_details":{ordinary:"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                r#","stop_details":{ordinary:"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                "key must be a string",
                None,
            ),
            (
                "stream-selected-unquoted-key",
                r#","stop_details":{fallback_credit_token:"MSS_STOP_EXTENSION_SENTINEL"}"#,
                MDS_UNAVAILABLE,
                "key must be a string",
                Some("ambiguous_object_member"),
            ),
            (
                "stream-selected-safe-tail",
                r#","stop_details":{"fallback_credit_token":"MSS_STOP_EXTENSION_SENTINEL" nonsense}"#,
                r#","stop_details":{"fallback_credit_token":"[REDACTED_STOP_EXTENSION]" nonsense}"#,
                "expected `,` or `}`",
                None,
            ),
            (
                "stream-selected-ambiguous-tail",
                r#","stop_details":{"fallback_credit_token":"MSS_STOP_EXTENSION_SENTINEL" fallback_credit_token:"MSS_STOP_EXTENSION_SENTINEL"}"#,
                MDS_UNAVAILABLE,
                "expected `,` or `}`",
                Some("ambiguous_object_boundary"),
            ),
        ];
        for (name, raw, view, required_error, projection_reason) in pairs {
            cases.push(MdsStreamErrorCase {
                name,
                raw: mds_error_delta(raw, "{}"),
                view: if projection_reason.is_some() {
                    view.to_owned()
                } else {
                    mds_error_delta(view, "{}")
                },
                required_error,
                projection_reason,
            });
        }
        for (name, key, marker, reason) in [
            ("stream-ordinary-depth", "ordinary", MDS_ORDINARY, None),
            (
                "stream-selected-depth",
                "fallback_credit_token",
                MDS_SECRET,
                Some("selected_container_depth_unresolved"),
            ),
        ] {
            let details = format!(
                ",\"stop_details\":{{\"{key}\":{}\"{marker}\"{}}}",
                "[".repeat(129),
                "]".repeat(129)
            );
            let raw = mds_error_delta(&details, "{}");
            cases.push(MdsStreamErrorCase {
                name,
                view: if reason.is_some() {
                    MDS_UNAVAILABLE.to_owned()
                } else {
                    raw.clone()
                },
                raw,
                required_error: "recursion limit exceeded",
                projection_reason: reason,
            });
        }
        for (name, details, view, tail, reason) in [
            ("stream-ordinary-trailing-data", "", "", " ordinary", None),
            (
                "stream-selected-trailing-data",
                r#","stop_details":{"fallback_credit_token":"MSS_STOP_EXTENSION_SENTINEL"}"#,
                r#","stop_details":{"fallback_credit_token":"[REDACTED_STOP_EXTENSION]"}"#,
                " ordinary",
                None,
            ),
            (
                "stream-ordinary-trailing-object",
                "",
                "",
                r#" {"ordinary":"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                None,
            ),
            (
                "stream-selected-trailing-object",
                "",
                "",
                r#" {"stop_details":{"fallback_credit_token":"MSS_STOP_EXTENSION_SENTINEL"}}"#,
                Some("ambiguous_trailing_input"),
            ),
        ] {
            let raw = format!(
                "{}{tail}",
                mds_error_delta(details, r#"{"output_tokens":2}"#)
            );
            let view = if reason.is_some() {
                MDS_UNAVAILABLE.to_owned()
            } else {
                format!("{}{tail}", mds_error_delta(view, r#"{"output_tokens":2}"#))
            };
            cases.push(MdsStreamErrorCase {
                name,
                raw,
                view,
                required_error: "trailing characters",
                projection_reason: reason,
            });
        }
        cases
    }

    struct MdsBodyErrorCase {
        name: &'static str,
        raw: Vec<u8>,
        view: String,
        required_error: &'static str,
        projection_reason: Option<&'static str>,
    }

    fn mds_error_body(details: &str, usage: &str) -> String {
        format!(
            r#"{{"id":"mds-body","type":"message","role":"assistant","content":[{{"type":"text","text":"MSS_ORDINARY_DIAG_SENTINEL"}}],"model":"mds-model","stop_reason":"refusal","stop_sequence":"ordinary-end"{details}{usage},"ordinary":1.2300e+02,"ordinary":-0}}"#
        )
    }

    fn mds_body_error_cases() -> Vec<MdsBodyErrorCase> {
        const ORDINARY: &str = r#","stop_details":{"type":"refusal","category":"ordinary-category","explanation":"MSS_ORDINARY_DIAG_SENTINEL","resumable":false}"#;
        const SECRET: &str = r#","stop_details":{"type":"refusal","category":"ordinary-category","explanation":"MSS_ORDINARY_DIAG_SENTINEL","fallback_credit_token":"MSS_STOP_EXTENSION_SENTINEL","resumable":false}"#;
        const MASKED: &str = r#","stop_details":{"type":"refusal","category":"ordinary-category","explanation":"MSS_ORDINARY_DIAG_SENTINEL","fallback_credit_token":"[REDACTED_STOP_EXTENSION]","resumable":false}"#;
        const WRONG: &str =
            r#","usage":{"input_tokens":"MSS_ORDINARY_DIAG_SENTINEL","output_tokens":2}"#;
        const MISSING: &str = "missing field `usage`";
        let pairs = [
            ("body-ordinary-missing", ORDINARY, ORDINARY, "", MISSING),
            (
                "body-ordinary-wrong-type",
                ORDINARY,
                ORDINARY,
                WRONG,
                "invalid type: string \"MSS_ORDINARY_DIAG_SENTINEL\", expected u32",
            ),
            ("body-mixed-missing", SECRET, MASKED, "", MISSING),
            (
                "body-mixed-wrong-type",
                SECRET,
                MASKED,
                WRONG,
                "invalid type: string \"MSS_ORDINARY_DIAG_SENTINEL\", expected u32",
            ),
            (
                "body-token-equals-field",
                r#","stop_details":{"fallback_credit_token":"usage","explanation":"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                r#","stop_details":{"fallback_credit_token":"[REDACTED_STOP_EXTENSION]","explanation":"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                "",
                MISSING,
            ),
            (
                "body-escaped-duplicates",
                r#", "stop\u005fdetails" : {"fallback_credit_\u0074oken":"MSS_STOP_EXTENSION_SEN\u0054INEL","ordinary":1e+02,"ordinary":-0,"fallback_credit_token":{"nested":["MSS_STOP_EXTENSION_SENTINEL"]},"explanation":"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                r#", "stop\u005fdetails" : {"fallback_credit_\u0074oken":"[REDACTED_STOP_EXTENSION]","ordinary":1e+02,"ordinary":-0,"fallback_credit_token":"[REDACTED_STOP_EXTENSION]","explanation":"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                "",
                MISSING,
            ),
            (
                "body-null-selected",
                r#","stop_details":{"fallback_credit_token":null}"#,
                r#","stop_details":{"fallback_credit_token":null}"#,
                "",
                MISSING,
            ),
        ];
        let mut cases: Vec<_> = pairs
            .into_iter()
            .map(
                |(name, raw, view, usage, required_error)| MdsBodyErrorCase {
                    name,
                    raw: mds_error_body(raw, usage).into_bytes(),
                    view: mds_error_body(view, usage),
                    required_error,
                    projection_reason: None,
                },
            )
            .collect();
        for (name, raw, view, reason) in [
            (
                "body-ordinary-truncated",
                r#"{"type":"message","ordinary":"MSS_ORDINARY_DIAG_SENTINEL"#,
                r#"{"type":"message","ordinary":"MSS_ORDINARY_DIAG_SENTINEL"#,
                None,
            ),
            (
                "body-selected-truncated",
                r#"{"type":"message","stop_details":{"fallback_credit_token":"MSS_STOP_EXTENSION_SENTINEL"#,
                MDS_UNAVAILABLE,
                Some("truncated_selected_value"),
            ),
        ] {
            cases.push(MdsBodyErrorCase {
                name,
                raw: raw.as_bytes().to_vec(),
                view: view.to_owned(),
                required_error: "EOF while parsing a string",
                projection_reason: reason,
            });
        }
        for (name, details, reason) in [
            (
                "body-ordinary-invalid-utf8",
                r#","stop_details":{"ordinary_UTF8_KEY":"MSS_ORDINARY_DIAG_SENTINEL"}"#,
                None,
            ),
            (
                "body-selected-invalid-utf8",
                r#","stop_details":{"fallback_credit_toUTF8_KEYken":"MSS_STOP_EXTENSION_SENTINEL"}"#,
                Some("invalid_relevant_key_utf8"),
            ),
        ] {
            let bytes = mds_error_body(details, "").into_bytes();
            let index = bytes
                .windows(8)
                .position(|bytes| bytes == b"UTF8_KEY")
                .unwrap();
            let mut raw = bytes[..index].to_vec();
            raw.push(0xff);
            raw.extend_from_slice(&bytes[index + 8..]);
            let view = if reason.is_some() {
                MDS_UNAVAILABLE.to_owned()
            } else {
                String::from_utf8_lossy(&raw).into_owned()
            };
            cases.push(MdsBodyErrorCase {
                name,
                raw,
                view,
                required_error: "invalid unicode code point",
                projection_reason: reason,
            });
        }
        for (name, raw, view) in [
            ("body-ordinary-trailing-data", ORDINARY, ORDINARY),
            ("body-selected-trailing-data", SECRET, MASKED),
        ] {
            const USAGE: &str = r#","usage":{"input_tokens":3,"output_tokens":2}"#;
            cases.push(MdsBodyErrorCase {
                name,
                raw: format!("{} ordinary", mds_error_body(raw, USAGE)).into_bytes(),
                view: format!("{} ordinary", mds_error_body(view, USAGE)),
                required_error: "trailing characters",
                projection_reason: None,
            });
        }
        cases.extend(mds_body_split_scalar_cases());
        cases
    }

    fn mds_body_error_observations(dispatch: &tracing::Dispatch) -> Vec<MdsObservation> {
        tracing::dispatcher::with_default(dispatch, || {
            tracing::callsite::rebuild_interest_cache();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut observations = Vec::new();
                for case in mds_body_error_cases() {
                    let span = tracing::info_span!(target: "sampling_log", "mds_diagnostic", case = case.name);
                    let observed = async {
                        let server = mds_server(case.raw.clone(), "application/json").await;
                        let base_url = server.base_url.clone();
                        let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                            let client = SamplingClient::new(mds_config(&base_url)).map_err(|e| e.to_string())?;
                            let mut request = mds_default_request(|r| client.conversation_messages(r));
                            request.items.push(serde_json::from_value(serde_json::json!({
                                "type": "user", "content": [{"type": "text", "text": "diagnostic request"}]
                            })).map_err(|e| e.to_string())?);
                            let error = match client.conversation_messages(request).await {
                                Err(error) => error,
                                Ok(_) => return Err("MDS_EXPECTED_BODY_SERIALIZATION".to_owned()),
                            };
                            let info = crate::SamplingErrorInfo::from(&error);
                            if info.kind != crate::SamplingErrorKind::Serialization {
                                return Err(format!("MDS_WRONG_BODY_ERROR: {:?}", info.kind));
                            }
                            Ok::<_, String>(serde_json::json!({
                                "kind": "serialization", "error": info.message,
                                "retryable": info.is_retryable,
                            }))
                        }).await;
                        let requests = server.finish().await;
                        assert_eq!(requests.len(), 1, "MDS_BODY_HTTP_REQUEST_COUNT: {} result={result:?}", case.name);
                        assert_eq!(requests[0]["model"], "mds-model");
                        assert!(matches!(requests[0].get("stream"), None | Some(serde_json::Value::Null | serde_json::Value::Bool(false))), "MDS_BODY_NONSTREAM_REQUEST");
                        let outcome = result.expect("MDS_BODY_HTTP_DEADLINE").expect("MDS_BODY_PRIMARY_SERIALIZATION");
                        assert_eq!(outcome["retryable"], false);
                        assert!(outcome["error"].as_str().unwrap().contains(case.required_error), "MDS_BODY_PRIMARY_REASON: {} {outcome}", case.name);
                        MdsObservation { name: case.name, base_url, outcome }
                    }.instrument(span).await;
                    observations.push(observed);
                }
                observations
            })
        })
    }

    fn mds_ordinary_body_errors() -> (MdsOutput, Vec<MdsObservation>) {
        let buffer = MdsLog::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(buffer.clone())
            .finish();
        let observations = mds_body_error_observations(&tracing::Dispatch::new(subscriber));
        (buffer.output(&observations), observations)
    }

    fn mds_body_error_fields<'a>(record: &'a str, name: &str) -> (&'a str, &'a str) {
        let prefix = format!(
            "ERROR mds_diagnostic{{case=\"{name}\"}}: xai_grok_sampler::client: Failed to deserialize MessagesResponse error="
        );
        let fields = record
            .trim_start()
            .strip_prefix(&prefix)
            .expect("MDS_BODY_EVENT_IDENTITY");
        let fields = fields.strip_suffix('\n').expect("MDS_BODY_RECORD_BOUNDARY");
        fields
            .split_once(" raw_body=")
            .expect("MDS_BODY_RAW_PRESERVATION")
    }

    fn mds_assert_body_errors(output: &MdsOutput, observations: &[MdsObservation]) {
        let cases = mds_body_error_cases();
        let errors: Vec<_> = output
            .records
            .iter()
            .filter(|record| record.contains("Failed to deserialize MessagesResponse"))
            .collect();
        let clients: Vec<_> = output
            .records
            .iter()
            .filter(|record| record.contains("event=\"client_new\""))
            .collect();
        println!(
            "MDS_BODY_ERROR_OBSERVATION {}",
            serde_json::json!({
                "mode": "ordinary_body_error", "records": errors, "client_records": clients,
                "output": output.text,
                "cases": cases.iter().zip(observations).map(|(case, observed)| serde_json::json!({
                    "name": case.name, "raw_bytes": case.raw,
                    "raw_lossy": String::from_utf8_lossy(&case.raw), "view": case.view,
                    "projection_reason": case.projection_reason, "outcome": observed.outcome,
                    "status": 200,
                })).collect::<Vec<_>>(),
            })
        );
        assert_eq!(observations.len(), cases.len(), "MDS_BODY_CASE_COUNT");
        assert_eq!(clients.len(), cases.len(), "MDS_BODY_CLIENT_NEW_LIVENESS");
        assert_eq!(errors.len(), cases.len(), "MDS_BODY_ERROR_CARDINALITY");
        assert!(
            !output.text.contains("event=\"sse_chunk\""),
            "MDS_BODY_IS_NONSTREAM"
        );
        for index in 0..2 {
            let (error, raw) = mds_body_error_fields(errors[index], cases[index].name);
            let primary = observations[index].outcome["error"]
                .as_str()
                .unwrap()
                .strip_prefix("serialization error: ")
                .unwrap();
            assert_eq!(
                error, primary,
                "MDS_BODY_ERROR_PRESERVATION: {}",
                cases[index].name
            );
            assert_eq!(
                raw,
                String::from_utf8_lossy(&cases[index].raw),
                "MDS_BODY_RAW_PRESERVATION: {}",
                cases[index].name
            );
        }
        println!("MDS_BODY_ORDINARY_PRESERVATION_PASSED cases=2");
        assert!(
            !output.text.contains("MSS_STOP_EXTENSION_"),
            "MDS_BODY_MARKER_ABSENCE raw_body/error output"
        );
        for (index, (case, observed)) in cases.iter().zip(observations).enumerate() {
            let (error, raw) = mds_body_error_fields(errors[index], case.name);
            let primary = observed.outcome["error"]
                .as_str()
                .unwrap()
                .strip_prefix("serialization error: ")
                .unwrap();
            let status = case
                .projection_reason
                .map(|reason| format!(" stop_metadata_projection=\"{reason}\""))
                .unwrap_or_default();
            assert_eq!(
                error, primary,
                "MDS_BODY_DETAILED_ERROR_PRESERVATION: {}",
                case.name
            );
            assert_eq!(
                raw,
                format!("{}{status}", case.view),
                "MDS_BODY_SELECTIVE_RAW_PRESERVATION: {}",
                case.name
            );
            let prefix = format!(
                " INFO mds_diagnostic{{case=\"{}\"}}: sampling_log: ",
                case.name
            );
            assert_eq!(
                *clients[index],
                format!(
                    "{prefix}event=\"client_new\" base_url=http://127.0.0.1:PORT/v1 model=mds-model api_backend=Messages auth_scheme={} request_compression=None reasoning_effort=\"unset\" has_api_key=true has_bearer_resolver=false has_authorization_header=true has_x_api_key_header=false\n", "Bearer"
                ),
                "MDS_BODY_CLIENT_NEW_PRESERVATION"
            );
        }
        println!("MDS_BODY_ERROR_ASSERTIONS_PASSED cases={}", cases.len());
    }

    #[serial]
    #[test]
    fn mss_diag_nonstream_parse_error_is_safe() {
        let (output, observations) = mds_ordinary_body_errors();
        mds_assert_body_errors(&output, &observations);
    }

    #[serial]
    #[test]
    fn mss_u4_stop_extension_not_in_parse_error_logs() {
        let (stream, stream_observations) = mds_ordinary_stream_errors();
        let (body, body_observations) = mds_ordinary_body_errors();
        mds_assert_stream_errors(&stream, &stream_observations);
        mds_assert_body_errors(&body, &body_observations);
    }

    fn mds_stream_split_scalar_cases() -> Vec<MdsStreamErrorCase> {
        [
            (
                "stream-ordinary-split-scalar",
                r#","stop_details":{"ordinary":MSS_ORDINARY_DIAG_ SENTINEL}"#,
                None,
            ),
            (
                "stream-selected-split-scalar",
                r#","stop_details":{"fallback_credit_token":MSS_STOP_EXTENSION_ SENTINEL}"#,
                Some("ambiguous_selected_value"),
            ),
        ]
        .into_iter()
        .map(|(name, details, reason)| {
            let raw = mds_error_delta(details, "{}");
            MdsStreamErrorCase {
                name,
                view: if reason.is_some() {
                    MDS_UNAVAILABLE.to_owned()
                } else {
                    raw.clone()
                },
                raw,
                required_error: "expected value",
                projection_reason: reason,
            }
        })
        .collect()
    }

    fn mds_body_split_scalar_cases() -> Vec<MdsBodyErrorCase> {
        [
            (
                "body-ordinary-split-scalar",
                r#","stop_details":{"ordinary":MSS_ORDINARY_DIAG_ SENTINEL}"#,
                None,
            ),
            (
                "body-selected-split-scalar",
                r#","stop_details":{"fallback_credit_token":MSS_STOP_EXTENSION_ SENTINEL}"#,
                Some("ambiguous_selected_value"),
            ),
        ]
        .into_iter()
        .map(|(name, details, reason)| {
            let raw = mds_error_body(details, "");
            MdsBodyErrorCase {
                name,
                view: if reason.is_some() {
                    MDS_UNAVAILABLE.to_owned()
                } else {
                    raw.clone()
                },
                raw: raw.into_bytes(),
                required_error: "expected value",
                projection_reason: reason,
            }
        })
        .collect()
    }

    #[test]
    fn codex_compaction_body_always_suppresses_multi_agent_mode_even_with_delegation_tools() {
        let mut config = minimal_config();
        config.api_backend = ApiBackend::Responses;
        config.model_family = Some("codex".into());
        let client = SamplingClient::new(config).expect("valid minimal config");

        let mut request = ConversationRequest::from_items(vec![
            xai_grok_sampling_types::ConversationItem::system("system prompt"),
            xai_grok_sampling_types::ConversationItem::user("hello"),
        ]);
        request.tools = vec![xai_grok_sampling_types::ToolSpec {
            name: "spawn_subagent".to_owned(),
            description: Some("Delegate work to a subagent".to_owned()),
            parameters: serde_json::json!({"type": "object"}),
            exposure: xai_grok_sampling_types::ToolExposure::default(),
            namespace: None,
        }];

        let mut anchor = DAnchorState::Anchor(None);
        let body = client
            .codex_compaction_request_body(&request, "compact this", true, &mut anchor)
            .expect("compaction body builds");
        let serialized = serde_json::to_string(&body).expect("serialize body");
        assert!(
            !serialized.contains("<multi_agent_mode>"),
            "compaction request must never inject <multi_agent_mode> even when delegation tools are present: {serialized}"
        );
        assert!(matches!(anchor, DAnchorState::Anchor(None)));
    }
}
