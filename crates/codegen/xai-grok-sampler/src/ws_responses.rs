//! OpenAI Responses WebSocket v2 persistent transport.
//!
//! Ephemeral session-scoped continuation state lives exclusively in memory on
//! `SamplerActor`'s `ActorState` and is never persisted in `SessionJournal` v2.
//! Both HTTP SSE and WebSocket v2 share `SamplingClient::prepare_responses_attempt`
//! and `decode_responses_sse_frame_for_model` + `Attempt::normalize_event`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_stream::stream;
use futures_util::stream::BoxStream;
use futures_util::{SinkExt, StreamExt};
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, oneshot};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message, Utf8Bytes};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config};
use tokio_util::sync::CancellationToken;
use url::Url;
use xai_grok_sampling_types::{
    ApiBackend, ApiErrorCode, SamplingError, error::Result, is_check_event,
};
use xai_grok_shell_base::provider::{AuthMethod, RouteProfile};

use crate::client::{
    GrokRequestHeaders, PreparedResponsesStream, SamplingClient, auth_rejected,
    decode_responses_sse_frame_for_model, responses_wire_attempt,
};
use crate::config::ResponsesWsConfig;
use crate::doom_loop::DoomLoopSignalCollector;
use crate::provider::responses_wire_dialect_for_model_family;
use crate::types::ResponsesStreamItem;

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Ephemeral session-scoped fallback latch for Responses WebSocket v2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsFallbackState {
    Active,
    DisabledForSession { reason: String },
}

/// Connection-scoping key for an open Responses WebSocket v2 socket.
/// Any route, model, credential, connection-header, or child-identity change
/// immediately drops the cached socket and clears continuation state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsConnectionKey {
    pub ws_url: String,
    pub profile: RouteProfile,
    pub model: String,
    pub credential_digest: [u8; 32],
    pub header_digest: [u8; 32],
    pub codex_child_digest: Option<[u8; 32]>,
}

/// Result of `prewarm_responses_ws`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrewarmWsOutcome {
    Warmed { response_id: String },
    Skipped { reason: &'static str },
    FallbackToHttp { reason: String },
}

/// Explicit per-turn WebSocket `response.create` budget including warmup and
/// pre-output reconnect/resend frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsTurnBudget {
    pub max_ws_creates: u32,
    pub ws_creates_used: u32,
}

impl WsTurnBudget {
    pub fn new(max_ws_creates: u32) -> Self {
        Self {
            max_ws_creates,
            ws_creates_used: 0,
        }
    }

    pub fn try_consume(&mut self) -> bool {
        if self.ws_creates_used >= self.max_ws_creates {
            return false;
        }
        self.ws_creates_used += 1;
        true
    }

    pub fn remaining(&self) -> u32 {
        self.max_ws_creates.saturating_sub(self.ws_creates_used)
    }
}

/// Why a turn could not send an incremental `previous_response_id` delta and
/// fell back to a full `input` WebSocket `response.create` frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NonIncrementalReason {
    NoPriorTurn,
    EmptyResponseId,
    NonArrayInput,
    UnknownExtraField(String),
    NonInputFieldChanged(&'static str),
    InputShorterThanExpected {
        expected_prefix_len: usize,
        actual_len: usize,
    },
    InputPrefixMismatch {
        index: usize,
    },
}

/// Exhaustive typed view of every top-level Responses request field so adding a
/// new field is a compile error until classified in `compare_non_input`.
#[derive(Debug, Clone, PartialEq)]
pub struct WsRequestEnvelope {
    pub model: Option<Value>,
    pub instructions: Option<Value>,
    pub tools: Option<Value>,
    pub tool_choice: Option<Value>,
    pub parallel_tool_calls: Option<Value>,
    pub reasoning: Option<Value>,
    pub store: Option<Value>,
    pub include: Option<Value>,
    pub service_tier: Option<Value>,
    pub prompt_cache_key: Option<Value>,
    pub prompt_cache_options: Option<Value>,
    pub prompt_cache_retention: Option<Value>,
    pub text: Option<Value>,
    pub truncation: Option<Value>,
    pub max_output_tokens: Option<Value>,
    pub temperature: Option<Value>,
    pub top_p: Option<Value>,
    pub metadata: Option<Value>,
    pub stream_tool_calls: Option<Value>,
    pub input: Vec<Value>,
    pub unknown_extra_keys: BTreeMap<String, Value>,
}

impl WsRequestEnvelope {
    /// Parse a framed outbound Responses request JSON object into a typed
    /// envelope, capturing any unrecognized top-level keys for fail-closed
    /// `NonIncrementalReason::UnknownExtraField` handling.
    pub fn parse(body: &Value) -> std::result::Result<Self, NonIncrementalReason> {
        let Some(obj) = body.as_object() else {
            return Err(NonIncrementalReason::NonArrayInput);
        };
        let input = match obj.get("input") {
            Some(Value::Array(items)) => items.clone(),
            None => Vec::new(),
            Some(_) => return Err(NonIncrementalReason::NonArrayInput),
        };
        let mut envelope = Self {
            model: None,
            instructions: None,
            tools: None,
            tool_choice: None,
            parallel_tool_calls: None,
            reasoning: None,
            store: None,
            include: None,
            service_tier: None,
            prompt_cache_key: None,
            prompt_cache_options: None,
            prompt_cache_retention: None,
            text: None,
            truncation: None,
            max_output_tokens: None,
            temperature: None,
            top_p: None,
            metadata: None,
            stream_tool_calls: None,
            input,
            unknown_extra_keys: BTreeMap::new(),
        };
        for (key, value) in obj {
            match key.as_str() {
                "input" | "stream" | "generate" | "previous_response_id" | "type" => {}
                "model" => envelope.model = Some(value.clone()),
                "instructions" => envelope.instructions = Some(value.clone()),
                "tools" => envelope.tools = Some(value.clone()),
                "tool_choice" => envelope.tool_choice = Some(value.clone()),
                "parallel_tool_calls" => envelope.parallel_tool_calls = Some(value.clone()),
                "reasoning" => envelope.reasoning = Some(value.clone()),
                "store" => envelope.store = Some(value.clone()),
                "include" => envelope.include = Some(value.clone()),
                "service_tier" => envelope.service_tier = Some(value.clone()),
                "prompt_cache_key" => envelope.prompt_cache_key = Some(value.clone()),
                "prompt_cache_options" => envelope.prompt_cache_options = Some(value.clone()),
                "prompt_cache_retention" => envelope.prompt_cache_retention = Some(value.clone()),
                "text" => envelope.text = Some(value.clone()),
                "truncation" => envelope.truncation = Some(value.clone()),
                "max_output_tokens" => envelope.max_output_tokens = Some(value.clone()),
                "temperature" => envelope.temperature = Some(value.clone()),
                "top_p" => envelope.top_p = Some(value.clone()),
                "metadata" => envelope.metadata = Some(value.clone()),
                "stream_tool_calls" => envelope.stream_tool_calls = Some(value.clone()),
                other => {
                    envelope
                        .unknown_extra_keys
                        .insert(other.to_owned(), value.clone());
                }
            }
        }
        Ok(envelope)
    }

    /// Exhaustively compare every non-`input` field against a prior request
    /// envelope. Any unknown extra key fails closed immediately.
    pub fn compare_non_input(&self, prev: &Self) -> std::result::Result<(), NonIncrementalReason> {
        if let Some(key) = self.unknown_extra_keys.keys().next() {
            return Err(NonIncrementalReason::UnknownExtraField(key.clone()));
        }
        if let Some(key) = prev.unknown_extra_keys.keys().next() {
            return Err(NonIncrementalReason::UnknownExtraField(key.clone()));
        }
        // Exhaustive destructure: adding a field to `WsRequestEnvelope` causes
        // a compile error here until classified.
        let Self {
            model,
            instructions,
            tools,
            tool_choice,
            parallel_tool_calls,
            reasoning,
            store,
            include,
            service_tier,
            prompt_cache_key,
            prompt_cache_options,
            prompt_cache_retention,
            text,
            truncation,
            max_output_tokens,
            temperature,
            top_p,
            metadata,
            stream_tool_calls,
            input: _,
            unknown_extra_keys: _,
        } = self;

        macro_rules! check_field {
            ($name:ident) => {
                if *$name != prev.$name {
                    return Err(NonIncrementalReason::NonInputFieldChanged(stringify!($name)));
                }
            };
        }

        check_field!(model);
        check_field!(instructions);
        check_field!(tools);
        check_field!(tool_choice);
        check_field!(parallel_tool_calls);
        check_field!(reasoning);
        check_field!(store);
        check_field!(include);
        check_field!(service_tier);
        check_field!(prompt_cache_key);
        check_field!(prompt_cache_options);
        check_field!(prompt_cache_retention);
        check_field!(text);
        check_field!(truncation);
        check_field!(max_output_tokens);
        check_field!(temperature);
        check_field!(top_p);
        check_field!(metadata);
        check_field!(stream_tool_calls);
        Ok(())
    }
}

/// Completed response state cached ONLY after a valid `response.completed` terminal event.
#[derive(Debug, Clone)]
pub struct WsLastResponse {
    pub response_id: String,
    pub emitted_items: Vec<Value>,
    pub from_warmup: bool,
}

/// Planning decision for a WebSocket `response.create` frame.
#[derive(Debug, Clone, PartialEq)]
pub enum WsSendPlan {
    Incremental {
        previous_response_id: String,
        suffix_items: Vec<Value>,
    },
    Full {
        reason: NonIncrementalReason,
    },
}

/// Decide whether `current` may send an incremental delta carrying
/// `previous_response_id` or must emit the full `input` array.
pub fn plan_ws_send(
    current: &WsRequestEnvelope,
    last_request: Option<&WsRequestEnvelope>,
    last_response: Option<&WsLastResponse>,
) -> WsSendPlan {
    plan_ws_send_with_mode(current, last_request, last_response, false)
}

pub(crate) fn plan_ws_send_with_mode(
    current: &WsRequestEnvelope,
    last_request: Option<&WsRequestEnvelope>,
    last_response: Option<&WsLastResponse>,
    strip_reasoning_content: bool,
) -> WsSendPlan {
    let (Some(prev_req), Some(prev_resp)) = (last_request, last_response) else {
        return WsSendPlan::Full {
            reason: NonIncrementalReason::NoPriorTurn,
        };
    };
    if prev_resp.response_id.trim().is_empty() {
        return WsSendPlan::Full {
            reason: NonIncrementalReason::EmptyResponseId,
        };
    }
    if let Err(reason) = current.compare_non_input(prev_req) {
        return WsSendPlan::Full { reason };
    }
    let expected_prefix_len = prev_req.input.len() + prev_resp.emitted_items.len();
    if current.input.len() < expected_prefix_len {
        return WsSendPlan::Full {
            reason: NonIncrementalReason::InputShorterThanExpected {
                expected_prefix_len,
                actual_len: current.input.len(),
            },
        };
    }
    for (index, (expected, actual)) in prev_req
        .input
        .iter()
        .chain(prev_resp.emitted_items.iter())
        .zip(current.input.iter())
        .enumerate()
    {
        if !items_semantically_equal_with_mode(expected, actual, strip_reasoning_content) {
            return WsSendPlan::Full {
                reason: NonIncrementalReason::InputPrefixMismatch { index },
            };
        }
    }
    let suffix_items = current
        .input
        .get(expected_prefix_len..)
        .map(<[Value]>::to_vec)
        .unwrap_or_default();
    WsSendPlan::Incremental {
        previous_response_id: prev_resp.response_id.clone(),
        suffix_items,
    }
}

/// Element-by-element semantic equality for prior input + emitted items vs
/// current input items. Ignores ONLY volatile transport-owned metadata (`id`,
/// `status`, empty `annotations`, `logprobs`, `parsed`, explicit `null` optional
/// metadata fields, and empty or strict-projected `reasoning.content`) while
/// strictly verifying item type, role, text, tool name, arguments, and call IDs.
pub fn items_semantically_equal(expected: &Value, actual: &Value) -> bool {
    items_semantically_equal_with_mode(expected, actual, false)
}

pub(crate) fn items_semantically_equal_with_mode(
    expected: &Value,
    actual: &Value,
    strip_reasoning_content: bool,
) -> bool {
    normalize_item_for_comparison(expected, strip_reasoning_content)
        == normalize_item_for_comparison(actual, strip_reasoning_content)
}

fn normalize_item_for_comparison(item: &Value, strip_reasoning_content: bool) -> Value {
    let Some(obj) = item.as_object() else {
        return item.clone();
    };
    let explicit_type = obj.get("type").and_then(Value::as_str);
    let item_type = explicit_type.unwrap_or_else(|| {
        if obj.contains_key("role") {
            "message"
        } else {
            ""
        }
    });
    let mut out = Map::new();
    if item_type == "message" && explicit_type.is_none() {
        out.insert("type".to_owned(), Value::String("message".to_owned()));
    }
    for (key, value) in obj {
        match key.as_str() {
            // Volatile transport-owned metadata ignored across emitted -> replayed items.
            "id" | "status" => continue,
            "phase" if item_type == "message" && value.is_null() => continue,
            "content" if item_type == "message" => {
                out.insert(key.clone(), normalize_message_content(value));
            }
            "content" if item_type == "reasoning" => {
                // `project_strict_responses_input` strips `reasoning.content` on strict
                // targets; on lenient targets only empty/null `content` is normalized away.
                if strip_reasoning_content {
                    continue;
                }
                let is_empty_array = value.as_array().is_some_and(Vec::is_empty);
                if !is_empty_array && !value.is_null() {
                    out.insert(key.clone(), value.clone());
                }
            }
            "encrypted_content" if item_type == "reasoning" && value.is_null() => continue,
            "namespace" | "caller" | "async"
                if matches!(item_type, "function_call" | "custom_tool_call") && value.is_null() =>
            {
                continue;
            }
            _ => {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Object(out)
}

fn normalize_message_content(content: &Value) -> Value {
    match content {
        Value::String(text) => Value::Array(vec![serde_json::json!({
            "type": "text",
            "text": text,
        })]),
        Value::Array(parts) => Value::Array(
            parts
                .iter()
                .map(|part| {
                    let Some(obj) = part.as_object() else {
                        return part.clone();
                    };
                    let mut normalized = Map::new();
                    for (key, value) in obj {
                        match key.as_str() {
                            "type"
                                if matches!(
                                    value.as_str(),
                                    Some("input_text" | "output_text" | "text")
                                ) =>
                            {
                                normalized.insert(key.clone(), Value::String("text".to_owned()));
                            }
                            "annotations" if value.as_array().is_some_and(Vec::is_empty) => {
                                continue;
                            }
                            "logprobs"
                                if value.is_null()
                                    || value.as_array().is_some_and(Vec::is_empty) =>
                            {
                                continue;
                            }
                            "parsed" if value.is_null() => continue,
                            _ => {
                                normalized.insert(key.clone(), value.clone());
                            }
                        }
                    }
                    Value::Object(normalized)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Build the wire JSON payload for a WebSocket `response.create` event.
pub fn build_ws_create_frame(
    base_body: &Value,
    plan: &WsSendPlan,
    generate: Option<bool>,
) -> Value {
    let mut obj = base_body.as_object().cloned().unwrap_or_default();
    obj.remove("stream");
    obj.remove("generate");
    obj.remove("previous_response_id");
    obj.insert("type".to_owned(), Value::String("response.create".to_owned()));
    if let Some(generate_flag) = generate {
        obj.insert("generate".to_owned(), Value::Bool(generate_flag));
    }
    match plan {
        WsSendPlan::Incremental {
            previous_response_id,
            suffix_items,
        } => {
            obj.insert(
                "previous_response_id".to_owned(),
                Value::String(previous_response_id.clone()),
            );
            obj.insert("input".to_owned(), Value::Array(suffix_items.clone()));
        }
        WsSendPlan::Full { .. } => {
            // Keep full `input` from `base_body`; `previous_response_id` remains omitted.
        }
    }
    Value::Object(obj)
}

/// Holds an idle WebSocket in a tiny background task so:
/// - `idle_close_ms` / `tool_wait_idle_close_ms` proactively close idle sockets,
/// - `ping_interval_ms` pings are sent ONLY while awaiting local tool outputs
///   (never during ordinary idle between turns), and
/// - dropping `IdleSocketHolder` immediately cancels the task and closes the socket.
struct IdleSocketHolder {
    checkout_tx: oneshot::Sender<oneshot::Sender<Option<WsStream>>>,
}

impl IdleSocketHolder {
    fn park(
        mut ws: WsStream,
        awaiting_tool_output: bool,
        cfg: &ResponsesWsConfig,
    ) -> Self {
        let (checkout_tx, mut checkout_rx) =
            oneshot::channel::<oneshot::Sender<Option<WsStream>>>();
        let idle_ms = if awaiting_tool_output {
            cfg.tool_wait_idle_close_ms
        } else {
            cfg.idle_close_ms
        };
        let idle_deadline = Instant::now() + Duration::from_millis(idle_ms.max(1));
        let ping_ms = cfg.ping_interval_ms.max(1);

        tokio::spawn(async move {
            let sleep = tokio::time::sleep_until(idle_deadline);
            tokio::pin!(sleep);
            let mut ping_interval = if awaiting_tool_output {
                let period = Duration::from_millis(ping_ms);
                let mut iv = tokio::time::interval_at(Instant::now() + period, period);
                iv.set_missed_tick_behavior(MissedTickBehavior::Delay);
                Some(iv)
            } else {
                None
            };

            loop {
                tokio::select! {
                    biased;
                    reply = &mut checkout_rx => {
                        if let Ok(reply_tx) = reply {
                            let _ = reply_tx.send(Some(ws));
                        } else {
                            let _ = ws.close(None).await;
                        }
                        return;
                    }
                    _ = &mut sleep => {
                        let _ = ws.close(None).await;
                        return;
                    }
                    _ = async {
                        if let Some(iv) = ping_interval.as_mut() {
                            iv.tick().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                            return;
                        }
                    }
                    incoming = ws.next() => {
                        match incoming {
                            Some(Ok(Message::Ping(payload))) => {
                                if ws.send(Message::Pong(payload)).await.is_err() {
                                    return;
                                }
                            }
                            Some(Ok(Message::Pong(_))) => {}
                            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                                return;
                            }
                            Some(Ok(_)) => {
                                // Unexpected stray data while idle; drop socket so next turn starts clean.
                                let _ = ws.close(None).await;
                                return;
                            }
                        }
                    }
                }
            }
        });

        Self { checkout_tx }
    }

    async fn checkout(self) -> Option<WsStream> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self.checkout_tx.send(reply_tx).is_err() {
            return None;
        }
        reply_rx.await.ok().flatten()
    }
}

struct WsSessionState {
    key: Option<WsConnectionKey>,
    last_request: Option<WsRequestEnvelope>,
    last_response: Option<WsLastResponse>,
    cached_socket: Option<IdleSocketHolder>,
    transport_failures: u32,
    warmup_creates_for_next_turn: u32,
}

impl Default for WsSessionState {
    fn default() -> Self {
        Self {
            key: None,
            last_request: None,
            last_response: None,
            cached_socket: None,
            transport_failures: 0,
            warmup_creates_for_next_turn: 0,
        }
    }
}

/// Shared session-scoped fallback latch so concurrent requests on one
/// `SamplerActor` never lose a `DisabledForSession` transition.
pub(crate) type SharedWsFallback = Arc<std::sync::Mutex<WsFallbackState>>;

/// Ephemeral session-scoped WebSocket v2 state hosted exclusively in memory on
/// `ActorState`. Never serialized or persisted in `SessionJournal` v2.
#[derive(Clone)]
pub struct WsResponsesSession {
    inner: Arc<Mutex<WsSessionState>>,
    fallback: SharedWsFallback,
    #[cfg(test)]
    allow_test_loopback: bool,
}

impl Default for WsResponsesSession {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(WsSessionState::default())),
            fallback: Self::new_shared_fallback(),
            #[cfg(test)]
            allow_test_loopback: false,
        }
    }
}

impl std::fmt::Debug for WsResponsesSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsResponsesSession")
            .finish_non_exhaustive()
    }
}

impl WsResponsesSession {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn new_shared_fallback() -> SharedWsFallback {
        Arc::new(std::sync::Mutex::new(WsFallbackState::Active))
    }

    pub(crate) fn with_shared_fallback(fallback: SharedWsFallback) -> Self {
        Self {
            inner: Arc::new(Mutex::new(WsSessionState::default())),
            fallback,
            #[cfg(test)]
            allow_test_loopback: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_loopback_test() -> Self {
        Self {
            inner: Arc::new(Mutex::new(WsSessionState::default())),
            fallback: Self::new_shared_fallback(),
            allow_test_loopback: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_loopback_test_with_fallback(fallback: SharedWsFallback) -> Self {
        Self {
            inner: Arc::new(Mutex::new(WsSessionState::default())),
            fallback,
            allow_test_loopback: true,
        }
    }

    pub async fn fallback_state(&self) -> WsFallbackState {
        self.fallback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub async fn is_active(&self) -> bool {
        matches!(
            *self
                .fallback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            WsFallbackState::Active
        )
    }

    pub async fn disable_for_session(&self, reason: impl Into<String>) {
        {
            let mut fb = self
                .fallback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *fb = WsFallbackState::DisabledForSession {
                reason: reason.into(),
            };
        }
        let mut state = self.inner.lock().await;
        state.cached_socket = None;
        state.last_request = None;
        state.last_response = None;
    }

    pub async fn clear_continuation(&self) {
        let mut state = self.inner.lock().await;
        state.last_request = None;
        state.last_response = None;
    }

    pub async fn last_response_id(&self) -> Option<String> {
        self.inner
            .lock()
            .await
            .last_response
            .as_ref()
            .map(|r| r.response_id.clone())
    }

    pub async fn take_warmup_creates_for_turn(&self) -> u32 {
        let mut state = self.inner.lock().await;
        std::mem::take(&mut state.warmup_creates_for_next_turn)
    }

    async fn record_warmup_create(&self) {
        let mut state = self.inner.lock().await;
        state.warmup_creates_for_next_turn =
            state.warmup_creates_for_next_turn.saturating_add(1);
    }

    async fn record_transport_failure(&self, max_failures: u32, reason: &str) {
        let disable_reason = {
            let mut state = self.inner.lock().await;
            state.cached_socket = None;
            state.last_request = None;
            state.last_response = None;
            state.transport_failures = state.transport_failures.saturating_add(1);
            (state.transport_failures >= max_failures).then(|| {
                format!(
                    "transport_failures_exceeded({}/{}): {reason}",
                    state.transport_failures, max_failures
                )
            })
        };
        if let Some(disable_reason) = disable_reason {
            let mut fb = self
                .fallback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *fb = WsFallbackState::DisabledForSession {
                reason: disable_reason,
            };
        }
    }

    /// Ensure the cached socket and continuation state match `key`. Any
    /// mismatch drops the old socket and clears `last_request`/`last_response`.
    async fn invalidate_if_key_changed(&self, key: &WsConnectionKey) {
        let mut state = self.inner.lock().await;
        if state.key.as_ref() != Some(key) {
            state.cached_socket = None;
            state.last_request = None;
            state.last_response = None;
            state.key = Some(key.clone());
        }
    }

    async fn checkout_socket(&self, key: &WsConnectionKey) -> Option<WsStream> {
        let holder = {
            let mut state = self.inner.lock().await;
            if state.key.as_ref() != Some(key) {
                state.cached_socket = None;
                state.last_request = None;
                state.last_response = None;
                state.key = Some(key.clone());
                None
            } else {
                state.cached_socket.take()
            }
        };
        let checked_out = match holder {
            Some(holder) => holder.checkout().await,
            None => None,
        };
        if checked_out.is_none() {
            // Continuation state is strictly connection-scoped: if the parked
            // socket closed while idle or never existed, drop stale prior-turn
            // response IDs so the fresh connection starts with `ws_full`.
            let mut state = self.inner.lock().await;
            if state.key.as_ref() == Some(key) && state.cached_socket.is_none() {
                state.last_request = None;
                state.last_response = None;
            }
        }
        checked_out
    }

    async fn commit_completed_turn(
        &self,
        key: WsConnectionKey,
        envelope: WsRequestEnvelope,
        response: WsLastResponse,
        ws: WsStream,
        cfg: &ResponsesWsConfig,
    ) {
        if !self.is_active().await {
            return;
        }
        let awaiting_tool_output = response.emitted_items.iter().any(|item| {
            matches!(
                item.get("type").and_then(Value::as_str),
                Some("function_call" | "custom_tool_call")
            )
        });
        let holder = IdleSocketHolder::park(ws, awaiting_tool_output, cfg);
        let mut state = self.inner.lock().await;
        if self.is_active().await {
            state.key = Some(key);
            state.last_request = Some(envelope);
            state.last_response = Some(response);
            state.cached_socket = Some(holder);
        }
    }
}

/// Result of attempting a live turn over Responses WebSocket v2.
pub(crate) enum WsTurnDispatch {
    Streamed {
        stream: BoxStream<'static, Result<ResponsesStreamItem>>,
        doom_loop: Option<DoomLoopSignalCollector>,
    },
    FallbackToHttp,
}

/// Derive the WebSocket endpoint URL (`wss://.../responses`) from the client's
/// bound base URL and Responses endpoint.
pub(crate) fn derive_responses_ws_url(
    base_url: &str,
    responses_endpoint: &str,
    profile: RouteProfile,
    allow_insecure_loopback: bool,
) -> Result<String> {
    if profile == RouteProfile::OpenAiPublicApi && !allow_insecure_loopback {
        let parsed = Url::parse(base_url)
            .map_err(|_| SamplingError::InvalidConfiguration("invalid OpenAI base URL"))?;
        if parsed.scheme() != "https"
            || parsed.host_str() != Some("api.openai.com")
            || parsed.port().is_some()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || parsed.path() != "/v1"
        {
            return Err(SamplingError::InvalidConfiguration(
                "OpenAI public WS requires exact https://api.openai.com/v1",
            ));
        }
        return Ok("wss://api.openai.com/v1/responses".to_owned());
    }

    let mut url = Url::parse(responses_endpoint)
        .map_err(|_| SamplingError::InvalidConfiguration("invalid Responses WS endpoint URL"))?;
    if !allow_insecure_loopback
        && (!url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
            || url.query().is_some()
            || url.fragment().is_some())
    {
        return Err(SamplingError::InvalidConfiguration(
            "Responses WebSocket endpoint must not contain userinfo, explicit port, query, or fragment",
        ));
    }
    match url.scheme() {
        "https" => {
            url.set_scheme("wss").map_err(|()| {
                SamplingError::InvalidConfiguration("failed to set wss scheme")
            })?;
        }
        "http" if allow_insecure_loopback && is_loopback_url(&url) => {
            url.set_scheme("ws").map_err(|()| {
                SamplingError::InvalidConfiguration("failed to set ws scheme")
            })?;
        }
        _ => {
            return Err(SamplingError::InvalidConfiguration(
                "Responses WebSocket transport requires HTTPS",
            ));
        }
    }
    Ok(url.into())
}

fn is_loopback_url(url: &Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "::1"))
}

/// Strip xAI/proxy-internal headers before opening direct
/// `wss://api.openai.com/v1/responses`.
pub(crate) fn sanitize_ws_handshake_headers(
    profile: RouteProfile,
    headers: &mut HeaderMap,
) {
    if profile == RouteProfile::OpenAiPublicApi {
        let forbidden: Vec<HeaderName> = headers
            .keys()
            .filter(|name| {
                let lower = name.as_str().to_ascii_lowercase();
                lower.starts_with("x-grok-")
                    || lower.starts_with("x-xai-")
                    || lower.starts_with("x-compaction-")
                    || lower == "x-compactions-remaining"
                    || lower.starts_with("x-litellm-")
                    || lower.starts_with("x-codex-")
                    || matches!(
                        lower.as_str(),
                        "x-authenticateresponse"
                            | "x-openai-internal-codex-responses-lite"
                            | "x-openai-subagent"
                            | "copilot-integration-id"
                            | "anthropic-beta"
                    )
            })
            .cloned()
            .collect();
        for key in forbidden {
            headers.remove(key);
        }
    }
}

pub(crate) fn compute_ws_header_digests(
    headers: &HeaderMap,
    auth_method: AuthMethod,
    auth_scheme: xai_grok_sampling_types::AuthScheme,
    codex_child: Option<&crate::config::CodexChild>,
) -> ([u8; 32], [u8; 32], Option<[u8; 32]>) {
    let mut cred_hasher = blake3::Hasher::new();
    cred_hasher.update(format!("{auth_method:?}|{auth_scheme:?}|").as_bytes());
    for auth_name in ["authorization", "x-api-key", "x-goog-api-key"] {
        if let Some(val) = headers.get(auth_name) {
            cred_hasher.update(auth_name.as_bytes());
            cred_hasher.update(b"=");
            cred_hasher.update(val.as_bytes());
            cred_hasher.update(b"\n");
        }
    }
    let credential_digest = *cred_hasher.finalize().as_bytes();

    let mut pairs: Vec<(String, Vec<u8>)> = headers
        .iter()
        .filter(|(name, _)| {
            let lower = name.as_str().to_ascii_lowercase();
            !matches!(
                lower.as_str(),
                "authorization" | "x-api-key" | "x-goog-api-key"
            )
        })
        .map(|(name, value)| (name.as_str().to_ascii_lowercase(), value.as_bytes().to_vec()))
        .collect();
    pairs.sort();
    let mut header_hasher = blake3::Hasher::new();
    for (name, value) in pairs {
        header_hasher.update(name.as_bytes());
        header_hasher.update(b":");
        header_hasher.update(&value);
        header_hasher.update(b"\n");
    }
    let header_digest = *header_hasher.finalize().as_bytes();

    let codex_child_digest = codex_child.map(|child| {
        let mut h = blake3::Hasher::new();
        h.update(child.parent_thread_id.as_bytes());
        h.update(b"|");
        h.update(child.window_id.as_bytes());
        *h.finalize().as_bytes()
    });

    (credential_digest, header_digest, codex_child_digest)
}

enum ConnectOutcome {
    Connected(Box<WsStream>),
    Cancelled,
    Http426,
    Http401(String),
    Http400InputFile(String),
    TransportError(String),
    TimedOut,
}

fn is_reserved_ws_handshake_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "connection"
            | "upgrade"
            | "sec-websocket-key"
            | "sec-websocket-version"
            | "sec-websocket-extensions"
            | "content-length"
            | "content-type"
            | "content-encoding"
            | "accept"
    )
}

async fn connect_ws_socket(
    ws_url: &str,
    headers: &HeaderMap,
    timeout: Duration,
    cancel_token: &CancellationToken,
) -> ConnectOutcome {
    let mut request = match ws_url.into_client_request() {
        Ok(req) => req,
        Err(e) => return ConnectOutcome::TransportError(format!("invalid ws request: {e}")),
    };
    for (name, value) in headers {
        if is_reserved_ws_handshake_header(name.as_str()) {
            continue;
        }
        if let (Ok(hname), Ok(hval)) = (
            tokio_tungstenite::tungstenite::http::header::HeaderName::from_bytes(
                name.as_str().as_bytes(),
            ),
            tokio_tungstenite::tungstenite::http::header::HeaderValue::from_bytes(value.as_bytes()),
        ) {
            request.headers_mut().insert(hname, hval);
        }
    }

    let connector = if ws_url.starts_with("wss://") {
        Some(Connector::Rustls(xai_grok_extra_ca::rustls_client_config()))
    } else {
        None
    };

    let connect_fut = connect_async_tls_with_config(request, None, false, connector);
    let timed = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => {
            return ConnectOutcome::Cancelled;
        }
        res = tokio::time::timeout(timeout, connect_fut) => res,
    };

    match timed {
        Err(_) => ConnectOutcome::TimedOut,
        Ok(Ok((ws, _resp))) => ConnectOutcome::Connected(Box::new(ws)),
        Ok(Err(WsError::Http(resp))) => {
            let status = resp.status().as_u16();
            let body_text = resp
                .body()
                .as_deref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            if status == 426 {
                ConnectOutcome::Http426
            } else if status == 401 {
                ConnectOutcome::Http401(body_text)
            } else if status == 400 && body_text.contains("input_file") {
                ConnectOutcome::Http400InputFile(body_text)
            } else {
                ConnectOutcome::TransportError(format!("ws handshake HTTP {status}: {body_text}"))
            }
        }
        Ok(Err(err)) => ConnectOutcome::TransportError(err.to_string()),
    }
}

#[derive(Debug)]
struct ParsedWsError {
    code: Option<String>,
    error_type: Option<String>,
    message: String,
    status: u16,
    nested_error: Option<Value>,
}

fn infer_ws_error_status(code: Option<&str>, error_type: Option<&str>) -> u16 {
    for candidate in [code, error_type].into_iter().flatten() {
        match candidate.to_ascii_lowercase().as_str() {
            "rate_limit_exceeded" | "rate_limit_error" | "resource_exhausted" | "429" => {
                return 429;
            }
            "overloaded_error" | "529" => return 529,
            "service_unavailable_error" | "unavailable" | "transient" | "503" => return 503,
            "502" => return 502,
            "deadline_exceeded" | "timeout" | "request_timeout" | "504" => return 504,
            "server_error" | "internal_server_error" | "internal_error" | "internal" | "500" => {
                return 500;
            }
            "payload_too_large" | "413" => return 413,
            _ => {}
        }
    }
    400
}

fn parse_valid_http_status(value: &Value) -> Option<u16> {
    value
        .as_u64()
        .and_then(|s| u16::try_from(s).ok())
        .filter(|s| StatusCode::from_u16(*s).is_ok())
}

fn parse_ws_error_payload(raw: &Value) -> Option<ParsedWsError> {
    let event_type = raw.get("type").and_then(Value::as_str).unwrap_or("");
    let nested_err = if event_type == "error" {
        raw.get("error").filter(|v| !v.is_null())
    } else if event_type == "response.failed" {
        raw.get("response")
            .and_then(|r| r.get("error"))
            .filter(|v| !v.is_null())
            .or_else(|| raw.get("error").filter(|v| !v.is_null()))
    } else {
        return None;
    };
    let err_obj = nested_err.unwrap_or(raw);
    let code = err_obj
        .get("code")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let error_type = nested_err
        .and_then(|obj| obj.get("type").or_else(|| obj.get("status")))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let message = err_obj
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| raw.to_string());
    let status = raw
        .get("status")
        .and_then(parse_valid_http_status)
        .or_else(|| err_obj.get("status").and_then(parse_valid_http_status))
        .unwrap_or_else(|| infer_ws_error_status(code.as_deref(), error_type.as_deref()));
    Some(ParsedWsError {
        code,
        error_type,
        message,
        status,
        nested_error: nested_err.cloned(),
    })
}

fn is_previous_response_not_found(err: &ParsedWsError) -> bool {
    err.code.as_deref() == Some("previous_response_not_found")
}

fn is_connection_limit_or_pinned_input_file(err: &ParsedWsError) -> bool {
    err.code.as_deref() == Some("websocket_connection_limit_reached")
        || (err.status == 400
            && (err.code.as_deref().is_some_and(|c| c.contains("input_file"))
                || err.message.contains("input_file")))
}

fn is_pre_output_preamble_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "response.created" | "response.in_progress" | "response.queued" | ""
    )
}

fn extract_completed_response(raw: &Value) -> Option<(String, Vec<Value>)> {
    if raw.get("type").and_then(Value::as_str) != Some("response.completed") {
        return None;
    }
    let response = raw.get("response")?;
    let id = response
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())?
        .to_owned();
    let output = response
        .get("output")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Some((id, output))
}

fn ws_replay_rejection(
    err: &ParsedWsError,
    raw_text: &str,
    request_body: Option<&Value>,
) -> Option<SamplingError> {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let replay_err = crate::replay::rejection(status.as_u16(), raw_text.as_bytes()).or_else(|| {
        let nested = err.nested_error.as_ref()?;
        let wrapped = serde_json::to_vec(&serde_json::json!({ "error": nested })).ok()?;
        crate::replay::rejection(status.as_u16(), &wrapped)
    })?;
    Some(match request_body {
        Some(body) => crate::replay::with_responses_coordinate(replay_err, body),
        None => replay_err,
    })
}

fn ws_error_to_sampling_error(
    err: &ParsedWsError,
    raw_text: &str,
    request_body: Option<&Value>,
) -> SamplingError {
    if let Some(replay_err) = ws_replay_rejection(err, raw_text, request_body) {
        return replay_err;
    }
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let parsed_code = err.code.as_deref().map(ApiErrorCode::parse);
    let parsed_policy_type = err
        .error_type
        .as_deref()
        .map(ApiErrorCode::parse)
        .filter(ApiErrorCode::is_policy_refusal);
    let error_code = match (parsed_code, parsed_policy_type) {
        (Some(code), _) if code.is_policy_refusal() => Some(code),
        (_, Some(policy)) => Some(policy),
        (Some(code), None) => Some(code),
        (None, None) => None,
    };
    SamplingError::Api {
        status,
        message: err.message.clone(),
        model_metadata: None,
        retry_after_secs: None,
        should_retry: None,
        error_code,
    }
}

fn is_ws_close_1009(frame: &Option<CloseFrame>) -> bool {
    frame
        .as_ref()
        .is_some_and(|f| f.code == CloseCode::Size || u16::from(f.code) == 1009)
}

impl SamplingClient {
    fn ws_route_admitted(&self, session: &WsResponsesSession) -> bool {
        if !self.ws_config().enabled || self.api_backend() != ApiBackend::Responses {
            return false;
        }
        #[cfg(test)]
        if session.allow_test_loopback {
            return true;
        }
        #[cfg(not(test))]
        let _ = session;
        self.provider_config().admits_responses_ws(
            self.base_url_str(),
            self.provider_config().auth_method,
            self.api_backend(),
        )
    }

    /// Authenticated `generate=false` WebSocket v2 prewarm.
    /// Opens the WS socket bounded by `connect_timeout_ms`, sends a
    /// `response.create` frame with `"generate": false`, and awaits
    /// `response.completed` before returning so Turn 1 chains incrementally.
    pub async fn prewarm_responses_ws(
        &self,
        prepared: &PreparedResponsesStream,
        session: &WsResponsesSession,
        budget: &mut WsTurnBudget,
        cancel_token: &CancellationToken,
    ) -> Result<PrewarmWsOutcome> {
        let cfg = self.ws_config().clone();
        if !cfg.enabled || !cfg.prewarm_enabled {
            return Ok(PrewarmWsOutcome::Skipped {
                reason: "prewarm_disabled",
            });
        }
        if !self.ws_route_admitted(session) {
            return Ok(PrewarmWsOutcome::Skipped {
                reason: "route_not_admitted",
            });
        }
        if !session.is_active().await {
            return Ok(PrewarmWsOutcome::FallbackToHttp {
                reason: "disabled_for_session".to_owned(),
            });
        }
        if !budget.try_consume() {
            return Ok(PrewarmWsOutcome::Skipped {
                reason: "ws_create_budget_exhausted",
            });
        }

        let headers_view = prepared.grok_headers();
        let (framed_body, _attempt) = self.prepare_responses_attempt(
            prepared.body.clone(),
            &headers_view,
            &prepared.deferred_seeds,
            self.patch_mode(),
            true,
        )?;
        let envelope = match WsRequestEnvelope::parse(&framed_body) {
            Ok(env) => env,
            Err(_) => {
                return Ok(PrewarmWsOutcome::Skipped {
                    reason: "non_array_input",
                });
            }
        };

        #[cfg(test)]
        let allow_loopback = session.allow_test_loopback;
        #[cfg(not(test))]
        let allow_loopback = false;

        let ws_url = derive_responses_ws_url(
            self.base_url_str(),
            &self.responses_endpoint_url(),
            self.provider_config().profile,
            allow_loopback,
        )?;
        let (ws_headers, key) = self
            .prepare_ws_handshake_headers(&headers_view, &ws_url, &prepared.model_id)
            .await?;
        session.invalidate_if_key_changed(&key).await;

        let timeout = Duration::from_millis(cfg.connect_timeout_ms.max(1));
        let mut ws = match session.checkout_socket(&key).await {
            Some(existing) => existing,
            None => match connect_ws_socket(&ws_url, &ws_headers, timeout, cancel_token).await {
                ConnectOutcome::Connected(ws) => *ws,
                ConnectOutcome::Cancelled => {
                    return Ok(PrewarmWsOutcome::Skipped { reason: "cancelled" });
                }
                ConnectOutcome::Http426 => {
                    session
                        .disable_for_session("http_426_upgrade_required")
                        .await;
                    return Ok(PrewarmWsOutcome::FallbackToHttp {
                        reason: "http_426_upgrade_required".to_owned(),
                    });
                }
                ConnectOutcome::Http401(msg) => {
                    let sent_bearer = ws_headers
                        .get(AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.strip_prefix("Bearer "))
                        .map(|b| xai_grok_auth::bearer_suffix(b).to_owned());
                    self.record_ws_401(sent_bearer.as_deref());
                    return Err(auth_rejected(
                        format!("Unauthorized (401) from {ws_url}: {msg}"),
                        sent_bearer.as_deref(),
                    ));
                }
                ConnectOutcome::Http400InputFile(msg) => {
                    session
                        .record_transport_failure(cfg.max_transport_failures, &msg)
                        .await;
                    return Ok(PrewarmWsOutcome::FallbackToHttp { reason: msg });
                }
                ConnectOutcome::TimedOut => {
                    session
                        .record_transport_failure(cfg.max_transport_failures, "prewarm_connect_timeout")
                        .await;
                    return Ok(PrewarmWsOutcome::FallbackToHttp {
                        reason: "prewarm_connect_timeout".to_owned(),
                    });
                }
                ConnectOutcome::TransportError(msg) => {
                    session
                        .record_transport_failure(cfg.max_transport_failures, &msg)
                        .await;
                    return Ok(PrewarmWsOutcome::FallbackToHttp { reason: msg });
                }
            },
        };

        let mut frame = build_ws_create_frame(
            &framed_body,
            &WsSendPlan::Full {
                reason: NonIncrementalReason::NoPriorTurn,
            },
            Some(false),
        );
        self.attach_ws_subagent_client_metadata(&mut frame);
        let payload = serde_json::to_string(&frame).map_err(SamplingError::Serialization)?;
        self.check_ws_input_bytes(payload.len())?;
        if let Err(err) = ws.send(Message::Text(Utf8Bytes::from(payload))).await {
            session
                .record_transport_failure(cfg.max_transport_failures, &err.to_string())
                .await;
            return Ok(PrewarmWsOutcome::FallbackToHttp {
                reason: err.to_string(),
            });
        }
        session.record_warmup_create().await;

        let deadline = Instant::now() + timeout;
        let mut ping_iv = tokio::time::interval(Duration::from_millis(cfg.ping_interval_ms.max(1)));
        ping_iv.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ping_iv.tick().await;

        loop {
            let next_msg = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    let _ = ws.close(None).await;
                    return Ok(PrewarmWsOutcome::Skipped { reason: "cancelled" });
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = ws.close(None).await;
                    session
                        .record_transport_failure(cfg.max_transport_failures, "prewarm_response_timeout")
                        .await;
                    return Ok(PrewarmWsOutcome::FallbackToHttp {
                        reason: "prewarm_response_timeout".to_owned(),
                    });
                }
                _ = ping_iv.tick() => {
                    if let Err(err) = ws.send(Message::Ping(Vec::new().into())).await {
                        session
                            .record_transport_failure(cfg.max_transport_failures, &err.to_string())
                            .await;
                        return Ok(PrewarmWsOutcome::FallbackToHttp {
                            reason: err.to_string(),
                        });
                    }
                    continue;
                }
                msg = ws.next() => msg,
            };

            match next_msg {
                Some(Ok(Message::Ping(p))) => {
                    if ws.send(Message::Pong(p)).await.is_err() {
                        session
                            .record_transport_failure(cfg.max_transport_failures, "prewarm_pong_failed")
                            .await;
                        return Ok(PrewarmWsOutcome::FallbackToHttp {
                            reason: "prewarm_pong_failed".to_owned(),
                        });
                    }
                }
                Some(Ok(Message::Pong(_))) => {}
                Some(Ok(Message::Text(text))) => {
                    let Ok(raw) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    if let Some((response_id, _output)) = extract_completed_response(&raw) {
                        session
                            .commit_completed_turn(
                                key,
                                envelope,
                                WsLastResponse {
                                    response_id: response_id.clone(),
                                    emitted_items: Vec::new(),
                                    from_warmup: true,
                                },
                                ws,
                                &cfg,
                            )
                            .await;
                        return Ok(PrewarmWsOutcome::Warmed { response_id });
                    }
                    if let Some(err) = parse_ws_error_payload(&raw) {
                        let _ = ws.close(None).await;
                        return Ok(PrewarmWsOutcome::FallbackToHttp {
                            reason: err.message,
                        });
                    }
                    if raw.get("type").and_then(Value::as_str) == Some("response.incomplete") {
                        let _ = ws.close(None).await;
                        return Ok(PrewarmWsOutcome::FallbackToHttp {
                            reason: "prewarm_incomplete".to_owned(),
                        });
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    if is_ws_close_1009(&frame) {
                        session
                            .disable_for_session("ws_close_1009_message_too_big")
                            .await;
                        return Ok(PrewarmWsOutcome::FallbackToHttp {
                            reason: "ws_close_1009_message_too_big".to_owned(),
                        });
                    }
                    session
                        .record_transport_failure(cfg.max_transport_failures, "prewarm_closed")
                        .await;
                    return Ok(PrewarmWsOutcome::FallbackToHttp {
                        reason: "prewarm_closed".to_owned(),
                    });
                }
                Some(Err(err)) => {
                    session
                        .record_transport_failure(cfg.max_transport_failures, &err.to_string())
                        .await;
                    return Ok(PrewarmWsOutcome::FallbackToHttp {
                        reason: err.to_string(),
                    });
                }
                None => {
                    session
                        .record_transport_failure(cfg.max_transport_failures, "prewarm_eof")
                        .await;
                    return Ok(PrewarmWsOutcome::FallbackToHttp {
                        reason: "prewarm_eof".to_owned(),
                    });
                }
                Some(Ok(_)) => {}
            }
        }
    }

    /// Attempt to stream a prepared Responses turn over WebSocket v2.
    /// Returns `WsTurnDispatch::FallbackToHttp` ONLY before any model output
    /// has been observed (`!output_observed.load(Ordering::Acquire)`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn try_stream_responses_ws(
        &self,
        prepared: &PreparedResponsesStream,
        session: &WsResponsesSession,
        budget: &mut WsTurnBudget,
        output_observed: Arc<AtomicBool>,
        cancel_token: CancellationToken,
        idle_timeout: Duration,
    ) -> Result<WsTurnDispatch> {
        let cfg = self.ws_config().clone();
        if !self.ws_route_admitted(session) || !session.is_active().await {
            return Ok(WsTurnDispatch::FallbackToHttp);
        }
        // Account for any standalone prewarm frame that primed this turn.
        let prior_warmup = session.take_warmup_creates_for_turn().await;
        if prior_warmup > 0 && budget.ws_creates_used == 0 {
            budget.ws_creates_used = budget.ws_creates_used.saturating_add(prior_warmup);
        }
        if budget.remaining() == 0 {
            if !output_observed.load(Ordering::Acquire) {
                return Ok(WsTurnDispatch::FallbackToHttp);
            }
            return Err(SamplingError::EventStreamError(format!(
                "websocket create budget exhausted ({}/{})",
                budget.ws_creates_used, budget.max_ws_creates
            )));
        }

        let headers_view = prepared.grok_headers();
        let (framed_body, mut attempt) = self.prepare_responses_attempt(
            prepared.body.clone(),
            &headers_view,
            &prepared.deferred_seeds,
            self.patch_mode(),
            true,
        )?;
        let envelope = match WsRequestEnvelope::parse(&framed_body) {
            Ok(env) => env,
            Err(_) => return Ok(WsTurnDispatch::FallbackToHttp),
        };

        #[cfg(test)]
        let allow_loopback = session.allow_test_loopback;
        #[cfg(not(test))]
        let allow_loopback = false;

        let ws_url = derive_responses_ws_url(
            self.base_url_str(),
            &self.responses_endpoint_url(),
            self.provider_config().profile,
            allow_loopback,
        )?;
        let (ws_headers, key) = self
            .prepare_ws_handshake_headers(&headers_view, &ws_url, &prepared.model_id)
            .await?;

        let mut ws = match session.checkout_socket(&key).await {
            Some(existing) => existing,
            None => {
                // Cold connect on Turn 1 is bounded by `turn_connect_wait_ms`.
                let wait_ms = cfg
                    .turn_connect_wait_ms
                    .min(cfg.connect_timeout_ms)
                    .max(1);
                match connect_ws_socket(
                    &ws_url,
                    &ws_headers,
                    Duration::from_millis(wait_ms),
                    &cancel_token,
                )
                .await
                {
                    ConnectOutcome::Connected(ws) => *ws,
                    ConnectOutcome::Cancelled => {
                        return Err(SamplingError::EventStreamError("cancelled".to_owned()));
                    }
                    ConnectOutcome::Http426 => {
                        session
                            .disable_for_session("http_426_upgrade_required")
                            .await;
                        return Ok(WsTurnDispatch::FallbackToHttp);
                    }
                    ConnectOutcome::Http401(msg) => {
                        let sent_bearer = ws_headers
                            .get(AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.strip_prefix("Bearer "))
                            .map(|b| xai_grok_auth::bearer_suffix(b).to_owned());
                        self.record_ws_401(sent_bearer.as_deref());
                        return Err(auth_rejected(
                            format!("Unauthorized (401) from {ws_url}: {msg}"),
                            sent_bearer.as_deref(),
                        ));
                    }
                    ConnectOutcome::Http400InputFile(_) | ConnectOutcome::TimedOut => {
                        return Ok(WsTurnDispatch::FallbackToHttp);
                    }
                    ConnectOutcome::TransportError(msg) => {
                        session
                            .record_transport_failure(cfg.max_transport_failures, &msg)
                            .await;
                        return Ok(WsTurnDispatch::FallbackToHttp);
                    }
                }
            }
        };

        let mut plan = {
            let state = session.inner.lock().await;
            plan_ws_send_with_mode(
                &envelope,
                state.last_request.as_ref(),
                state.last_response.as_ref(),
                self.strict_responses_input(),
            )
        };

        if !budget.try_consume() {
            let _ = ws.close(None).await;
            return Err(SamplingError::EventStreamError(format!(
                "websocket create budget exhausted ({}/{})",
                budget.ws_creates_used, budget.max_ws_creates
            )));
        }

        let send_frame = |plan: &WsSendPlan| -> Result<(Value, String)> {
            let mut frame = build_ws_create_frame(&framed_body, plan, None);
            self.attach_ws_subagent_client_metadata(&mut frame);
            let serialized = serde_json::to_string(&frame).map_err(SamplingError::Serialization)?;
            self.check_ws_input_bytes(serialized.len())?;
            Ok((frame, serialized))
        };

        let (mut last_sent_frame, first_payload) = send_frame(&plan)?;
        if let Err(err) = ws
            .send(Message::Text(Utf8Bytes::from(first_payload)))
            .await
        {
            if output_observed.load(Ordering::Acquire) {
                return Err(SamplingError::EventStreamError(err.to_string()));
            }
            session
                .record_transport_failure(cfg.max_transport_failures, &err.to_string())
                .await;
            return Ok(WsTurnDispatch::FallbackToHttp);
        }

        let doom_loop = prepared.doom_loop.clone();
        let dialect = responses_wire_dialect_for_model_family(self.model_family());
        let requested_model = prepared.model_id.clone();

        // Pre-output preamble loop: recover from `previous_response_not_found`,
        // `websocket_connection_limit_reached`, pinned `input_file` HTTP-400,
        // close `1009`, or transport drops ONLY before any output item/delta is observed.
        let mut buffered_items: Vec<Result<ResponsesStreamItem>> = Vec::new();
        let mut resent_full_same_socket = false;
        let mut reconnected_full = false;
        let mut ping_iv =
            tokio::time::interval(Duration::from_millis(cfg.ping_interval_ms.max(1)));
        ping_iv.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ping_iv.tick().await;
        let mut idle_deadline = Instant::now() + idle_timeout;

        loop {
            let next_msg = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    let _ = ws.close(None).await;
                    return Err(SamplingError::EventStreamError("cancelled".to_owned()));
                }
                _ = tokio::time::sleep_until(idle_deadline) => {
                    let _ = ws.close(None).await;
                    return Err(SamplingError::EventStreamError("websocket idle timeout".to_owned()));
                }
                _ = ping_iv.tick() => {
                    if let Err(err) = ws.send(Message::Ping(Vec::new().into())).await {
                        if !output_observed.load(Ordering::Acquire) {
                            session
                                .record_transport_failure(cfg.max_transport_failures, &err.to_string())
                                .await;
                            return Ok(WsTurnDispatch::FallbackToHttp);
                        }
                        return Err(SamplingError::EventStreamError(err.to_string()));
                    }
                    continue;
                }
                msg = ws.next() => msg,
            };

            match next_msg {
                Some(Ok(Message::Ping(p))) => {
                    if let Err(err) = ws.send(Message::Pong(p)).await {
                        if !output_observed.load(Ordering::Acquire) {
                            session
                                .record_transport_failure(cfg.max_transport_failures, &err.to_string())
                                .await;
                            return Ok(WsTurnDispatch::FallbackToHttp);
                        }
                        return Err(SamplingError::EventStreamError(err.to_string()));
                    }
                }
                Some(Ok(Message::Pong(_))) => {}
                Some(Ok(Message::Text(text))) => {
                    idle_deadline = Instant::now() + idle_timeout;
                    let raw: Value = match serde_json::from_str(text.as_str()) {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = ws.close(None).await;
                            return Err(SamplingError::Serialization(err));
                        }
                    };
                    let event_type = raw.get("type").and_then(Value::as_str).unwrap_or("");
                    if let Some(parsed_err) = parse_ws_error_payload(&raw) {
                        if !output_observed.load(Ordering::Acquire) {
                            if is_previous_response_not_found(&parsed_err)
                                && !resent_full_same_socket
                            {
                                session.clear_continuation().await;
                                if !budget.try_consume() {
                                    let _ = ws.close(None).await;
                                    return Err(SamplingError::EventStreamError(format!(
                                        "websocket create budget exhausted ({}/{}) on previous_response_not_found resend",
                                        budget.ws_creates_used, budget.max_ws_creates
                                    )));
                                }
                                resent_full_same_socket = true;
                                plan = WsSendPlan::Full {
                                    reason: NonIncrementalReason::NoPriorTurn,
                                };
                                let (frame, payload) = send_frame(&plan)?;
                                last_sent_frame = frame;
                                if let Err(err) =
                                    ws.send(Message::Text(Utf8Bytes::from(payload))).await
                                {
                                    session
                                        .record_transport_failure(
                                            cfg.max_transport_failures,
                                            &err.to_string(),
                                        )
                                        .await;
                                    return Ok(WsTurnDispatch::FallbackToHttp);
                                }
                                buffered_items.clear();
                                continue;
                            }
                            if is_connection_limit_or_pinned_input_file(&parsed_err)
                                && !reconnected_full
                            {
                                let _ = ws.close(None).await;
                                session.clear_continuation().await;
                                if !budget.try_consume() {
                                    return Err(SamplingError::EventStreamError(format!(
                                        "websocket create budget exhausted ({}/{}) on reconnect",
                                        budget.ws_creates_used, budget.max_ws_creates
                                    )));
                                }
                                reconnected_full = true;
                                let reconnect_timeout =
                                    Duration::from_millis(cfg.connect_timeout_ms.max(1));
                                ws = match connect_ws_socket(
                                    &ws_url,
                                    &ws_headers,
                                    reconnect_timeout,
                                    &cancel_token,
                                )
                                .await
                                {
                                    ConnectOutcome::Connected(fresh) => *fresh,
                                    ConnectOutcome::Cancelled => {
                                        return Err(SamplingError::EventStreamError(
                                            "cancelled".to_owned(),
                                        ));
                                    }
                                    ConnectOutcome::Http426 => {
                                        session
                                            .disable_for_session("http_426_upgrade_required")
                                            .await;
                                        return Ok(WsTurnDispatch::FallbackToHttp);
                                    }
                                    ConnectOutcome::Http401(msg) => {
                                        let sent_bearer = ws_headers
                                            .get(AUTHORIZATION)
                                            .and_then(|v| v.to_str().ok())
                                            .and_then(|s| s.strip_prefix("Bearer "))
                                            .map(|b| xai_grok_auth::bearer_suffix(b).to_owned());
                                        self.record_ws_401(sent_bearer.as_deref());
                                        return Err(auth_rejected(
                                            format!("Unauthorized (401) from {ws_url}: {msg}"),
                                            sent_bearer.as_deref(),
                                        ));
                                    }
                                    ConnectOutcome::Http400InputFile(msg)
                                    | ConnectOutcome::TransportError(msg) => {
                                        session
                                            .record_transport_failure(
                                                cfg.max_transport_failures,
                                                &msg,
                                            )
                                            .await;
                                        return Ok(WsTurnDispatch::FallbackToHttp);
                                    }
                                    ConnectOutcome::TimedOut => {
                                        session
                                            .record_transport_failure(
                                                cfg.max_transport_failures,
                                                "reconnect_timeout",
                                            )
                                            .await;
                                        return Ok(WsTurnDispatch::FallbackToHttp);
                                    }
                                };
                                plan = WsSendPlan::Full {
                                    reason: NonIncrementalReason::NoPriorTurn,
                                };
                                let (frame, payload) = send_frame(&plan)?;
                                last_sent_frame = frame;
                                if let Err(err) =
                                    ws.send(Message::Text(Utf8Bytes::from(payload))).await
                                {
                                    session
                                        .record_transport_failure(
                                            cfg.max_transport_failures,
                                            &err.to_string(),
                                        )
                                        .await;
                                    return Ok(WsTurnDispatch::FallbackToHttp);
                                }
                                buffered_items.clear();
                                continue;
                            }
                        }
                        if event_type == "error" {
                            let _ = ws.close(None).await;
                            return Err(ws_error_to_sampling_error(
                                &parsed_err,
                                text.as_str(),
                                Some(&last_sent_frame),
                            ));
                        }
                        if event_type == "response.failed"
                            && !output_observed.load(Ordering::Acquire)
                            && let Some(replay_err) = ws_replay_rejection(
                                &parsed_err,
                                text.as_str(),
                                Some(&last_sent_frame),
                            )
                        {
                            let _ = ws.close(None).await;
                            return Err(replay_err);
                        }
                    }

                    let decoded = decode_ws_text_frame(
                        event_type,
                        text.as_str(),
                        dialect,
                        &requested_model,
                        doom_loop.as_ref(),
                        &mut attempt,
                    );
                    if event_type == "response.failed" {
                        let _ = ws.close(None).await;
                        match decoded {
                            Ok(item) => {
                                buffered_items.push(Ok(item));
                                let finished_stream =
                                    futures_util::stream::iter(buffered_items).boxed();
                                return Ok(WsTurnDispatch::Streamed {
                                    stream: finished_stream,
                                    doom_loop,
                                });
                            }
                            Err(decode_err) => {
                                if matches!(decode_err, SamplingError::Serialization(_))
                                    && let Some(parsed_err) = parse_ws_error_payload(&raw)
                                {
                                    return Err(ws_error_to_sampling_error(
                                        &parsed_err,
                                        text.as_str(),
                                        Some(&last_sent_frame),
                                    ));
                                }
                                return Err(decode_err);
                            }
                        }
                    }
                    if let Some((resp_id, emitted_items)) = extract_completed_response(&raw) {
                        if decoded.is_ok() {
                            session
                                .commit_completed_turn(
                                    key.clone(),
                                    envelope.clone(),
                                    WsLastResponse {
                                        response_id: resp_id,
                                        emitted_items,
                                        from_warmup: false,
                                    },
                                    ws,
                                    &cfg,
                                )
                                .await;
                            buffered_items.push(decoded);
                            let finished_stream = futures_util::stream::iter(buffered_items).boxed();
                            return Ok(WsTurnDispatch::Streamed {
                                stream: finished_stream,
                                doom_loop,
                            });
                        }
                        let _ = ws.close(None).await;
                        return Err(decoded.expect_err("checked is_ok"));
                    }
                    if event_type == "response.incomplete" {
                        let _ = ws.close(None).await;
                        buffered_items.push(decoded);
                        let finished_stream = futures_util::stream::iter(buffered_items).boxed();
                        return Ok(WsTurnDispatch::Streamed {
                            stream: finished_stream,
                            doom_loop,
                        });
                    }
                    let is_err = decoded.is_err();
                    let is_heartbeat = matches!(decoded, Ok(ResponsesStreamItem::Heartbeat));
                    buffered_items.push(decoded);
                    if is_err || (!is_heartbeat && !is_pre_output_preamble_event(event_type)) {
                        break;
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    if is_ws_close_1009(&frame) {
                        session
                            .disable_for_session("ws_close_1009_message_too_big")
                            .await;
                        if !output_observed.load(Ordering::Acquire) {
                            return Ok(WsTurnDispatch::FallbackToHttp);
                        }
                        return Err(SamplingError::EventStreamError(
                            "websocket closed 1009 MessageTooBig".to_owned(),
                        ));
                    }
                    if !output_observed.load(Ordering::Acquire) {
                        session
                            .record_transport_failure(
                                cfg.max_transport_failures,
                                "websocket_closed_before_output",
                            )
                            .await;
                        return Ok(WsTurnDispatch::FallbackToHttp);
                    }
                    return Err(SamplingError::EventStreamError(
                        "websocket closed unexpectedly".to_owned(),
                    ));
                }
                Some(Err(err)) => {
                    if !output_observed.load(Ordering::Acquire) {
                        session
                            .record_transport_failure(cfg.max_transport_failures, &err.to_string())
                            .await;
                        return Ok(WsTurnDispatch::FallbackToHttp);
                    }
                    return Err(SamplingError::EventStreamError(err.to_string()));
                }
                None => {
                    if !output_observed.load(Ordering::Acquire) {
                        session
                            .record_transport_failure(
                                cfg.max_transport_failures,
                                "websocket_eof_before_output",
                            )
                            .await;
                        return Ok(WsTurnDispatch::FallbackToHttp);
                    }
                    return Err(SamplingError::EventStreamError(
                        "websocket closed before response.completed".to_owned(),
                    ));
                }
                Some(Ok(_)) => {}
            }
        }

        // Post-output streaming phase: output has now been observed (or is being
        // delivered immediately). NEVER resend and NEVER fall back to HTTP from here.
        let session_handle = session.clone();
        let doom_loop_for_stream = doom_loop.clone();
        let ws_stream = stream! {
            for item in buffered_items {
                let stop = item.is_err();
                yield item;
                if stop {
                    return;
                }
            }

            let mut ping_iv =
                tokio::time::interval(Duration::from_millis(cfg.ping_interval_ms.max(1)));
            ping_iv.set_missed_tick_behavior(MissedTickBehavior::Delay);
            ping_iv.tick().await;

            loop {
                let next_msg = tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        let _ = ws.close(None).await;
                        return;
                    }
                    _ = ping_iv.tick() => {
                        if let Err(err) = ws.send(Message::Ping(Vec::new().into())).await {
                            yield Err(SamplingError::EventStreamError(err.to_string()));
                            return;
                        }
                        continue;
                    }
                    msg = ws.next() => msg,
                };

                match next_msg {
                    Some(Ok(Message::Ping(p))) => {
                        if let Err(err) = ws.send(Message::Pong(p)).await {
                            yield Err(SamplingError::EventStreamError(err.to_string()));
                            return;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Text(text))) => {
                        let raw: Value = match serde_json::from_str(text.as_str()) {
                            Ok(v) => v,
                            Err(err) => {
                                let _ = ws.close(None).await;
                                yield Err(SamplingError::Serialization(err));
                                return;
                            }
                        };
                        let event_type = raw.get("type").and_then(Value::as_str).unwrap_or("");
                        if event_type == "error"
                            && let Some(parsed_err) = parse_ws_error_payload(&raw)
                        {
                            // Post-output error: NEVER resend or fall back to HTTP!
                            // Drop the socket without updating continuation state.
                            let _ = ws.close(None).await;
                            yield Err(ws_error_to_sampling_error(
                                &parsed_err,
                                text.as_str(),
                                Some(&last_sent_frame),
                            ));
                            return;
                        }
                        let decoded = decode_ws_text_frame(
                            event_type,
                            text.as_str(),
                            dialect,
                            &requested_model,
                            doom_loop_for_stream.as_ref(),
                            &mut attempt,
                        );
                        if event_type == "response.failed" {
                            let _ = ws.close(None).await;
                            match decoded {
                                Ok(item) => yield Ok(item),
                                Err(decode_err) => {
                                    if matches!(decode_err, SamplingError::Serialization(_))
                                        && let Some(parsed_err) = parse_ws_error_payload(&raw)
                                    {
                                        yield Err(ws_error_to_sampling_error(
                                            &parsed_err,
                                            text.as_str(),
                                            Some(&last_sent_frame),
                                        ));
                                    } else {
                                        yield Err(decode_err);
                                    }
                                }
                            }
                            return;
                        }
                        if let Some((resp_id, emitted_items)) = extract_completed_response(&raw) {
                            if decoded.is_ok() {
                                session_handle
                                    .commit_completed_turn(
                                        key,
                                        envelope,
                                        WsLastResponse {
                                            response_id: resp_id,
                                            emitted_items,
                                            from_warmup: false,
                                        },
                                        ws,
                                        &cfg,
                                    )
                                    .await;
                            } else {
                                let _ = ws.close(None).await;
                            }
                            yield decoded;
                            return;
                        }
                        let is_terminal =
                            matches!(event_type, "response.incomplete" | "response.failed");
                        let is_err = decoded.is_err();
                        yield decoded;
                        if is_err || is_terminal {
                            let _ = ws.close(None).await;
                            return;
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        if is_ws_close_1009(&frame) {
                            session_handle
                                .disable_for_session("ws_close_1009_message_too_big")
                                .await;
                        }
                        yield Err(SamplingError::EventStreamError(
                            "websocket closed before response.completed".to_owned(),
                        ));
                        return;
                    }
                    Some(Err(err)) => {
                        yield Err(SamplingError::EventStreamError(err.to_string()));
                        return;
                    }
                    None => {
                        yield Err(SamplingError::EventStreamError(
                            "websocket closed unexpectedly before response.completed".to_owned(),
                        ));
                        return;
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
        .boxed();

        Ok(WsTurnDispatch::Streamed {
            stream: ws_stream,
            doom_loop,
        })
    }

    fn attach_ws_subagent_client_metadata(&self, frame: &mut Value) {
        let Some(child) = self.codex_child() else {
            return;
        };
        if !self.supports_subagent_headers() {
            return;
        }
        let profile = self.provider_config().profile;
        let is_proxy_session =
            profile == RouteProfile::OpenAiProxy && self.provider_config().auth_method == AuthMethod::SessionToken;
        let is_public_api = profile == RouteProfile::OpenAiPublicApi;
        if !is_proxy_session && !is_public_api {
            return;
        }
        let Some(obj) = frame.as_object_mut() else {
            return;
        };
        let meta = obj
            .entry("client_metadata".to_owned())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(map) = meta.as_object_mut() {
            map.insert(
                "x-openai-subagent".to_owned(),
                Value::String(
                    crate::client::responses_wire::OPENAI_SUBAGENT_HEADER_VALUE.to_owned(),
                ),
            );
            if is_proxy_session {
                map.insert(
                    "thread_id".to_owned(),
                    Value::String(child.window_id.clone()),
                );
                map.insert(
                    "parent_thread_id".to_owned(),
                    Value::String(child.parent_thread_id.clone()),
                );
            }
        }
    }

    async fn prepare_ws_handshake_headers(
        &self,
        grok_headers: &GrokRequestHeaders<'_>,
        ws_url: &str,
        model_id: &str,
    ) -> Result<(HeaderMap, WsConnectionKey)> {
        let mut headers = self.build_ws_base_headers(grok_headers).await?;
        sanitize_ws_handshake_headers(self.provider_config().profile, &mut headers);
        if self.codex_child().is_some()
            && self.supports_subagent_headers()
            && self.provider_config().profile == RouteProfile::OpenAiPublicApi
        {
            headers.insert(
                HeaderName::from_static("x-openai-subagent"),
                HeaderValue::from_static(
                    crate::client::responses_wire::OPENAI_SUBAGENT_HEADER_VALUE,
                ),
            );
        }
        let lint_pairs: Vec<_> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.to_str().unwrap_or_default()))
            .collect();
        let violations =
            xai_grok_sampling_types::conversation::outbound_lint::lint_outbound_headers(
                &lint_pairs,
            );
        if let Some(first) = violations.first() {
            let rules: Vec<_> = violations.iter().map(|v| v.rule).collect();
            tracing::warn!(
                target: crate::sampling_log::TARGET,
                rules = %rules.join(","),
                n = rules.len(),
                "shell.request.outbound_lint_violations"
            );
            return Err(
                xai_grok_sampling_types::request_validation::RequestValidationError::WirePolicyMismatch {
                    field: first.rule,
                }
                .into(),
            );
        }
        let (credential_digest, header_digest, codex_child_digest) = compute_ws_header_digests(
            &headers,
            self.provider_config().auth_method,
            self.auth_scheme(),
            self.codex_child(),
        );
        let key = WsConnectionKey {
            ws_url: ws_url.to_owned(),
            profile: self.provider_config().profile,
            model: model_id.to_owned(),
            credential_digest,
            header_digest,
            codex_child_digest,
        };
        Ok((headers, key))
    }
}

fn decode_ws_text_frame(
    event_type: &str,
    data: &str,
    dialect: crate::provider::ResponsesWireDialect,
    requested_model: &str,
    doom_loop: Option<&DoomLoopSignalCollector>,
    attempt: &mut responses_wire_attempt::Attempt,
) -> Result<ResponsesStreamItem> {
    let swallow = match doom_loop {
        Some(collector) => collector.absorb(event_type, data),
        None => is_check_event(event_type, data),
    };
    if swallow {
        Ok(ResponsesStreamItem::Heartbeat)
    } else {
        decode_responses_sse_frame_for_model(event_type, data, dialect, requested_model)
            .and_then(|item| attempt.normalize_event(item))
    }
}

/// Insert a sanitized `HeaderValue` into a `HeaderMap` if non-empty.
pub(crate) fn insert_nonempty_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if !value.is_empty()
        && let Ok(val) = HeaderValue::from_str(value)
    {
        headers.insert(HeaderName::from_static(name), val);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use xai_grok_sampling_types::{
        AuthScheme, ConversationItem, ConversationRequest, ModelFamily, WireCapabilities,
    };
    use xai_grok_shell_base::provider::{
        AuthMethod, ModelBinding, ProviderConfig, ProviderSelection, RouteProfile,
    };

    use crate::config::SamplerConfig;
    use crate::stream::responses::stream_responses_tracked;
    use crate::types::RequestId;

    fn sample_envelope() -> Value {
        serde_json::json!({
            "model": "gpt-5.4",
            "instructions": "Be concise",
            "tools": [{"type": "function", "name": "read_file", "parameters": {"type": "object"}}],
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "reasoning": {"effort": "medium"},
            "store": false,
            "include": ["reasoning.encrypted_content"],
            "service_tier": "default",
            "prompt_cache_key": "cache-k1",
            "prompt_cache_options": {"retention": "in_memory"},
            "prompt_cache_retention": "in_memory",
            "text": {"verbosity": "low"},
            "truncation": "disabled",
            "max_output_tokens": 2048,
            "temperature": 0.2,
            "top_p": 0.9,
            "metadata": {"k": "v"},
            "stream_tool_calls": false,
            "stream": true,
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "sys"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "turn 1"}]}
            ]
        })
    }

    fn completed_event_json(response_id: &str, assistant_text: &str) -> String {
        serde_json::json!({
            "type": "response.completed",
            "sequence_number": 3,
            "response": {
                "id": response_id,
                "object": "response",
                "created_at": 1_700_000_000,
                "status": "completed",
                "model": "gpt-5.4",
                "output": [{
                    "type": "message",
                    "id": format!("msg_{response_id}"),
                    "status": "completed",
                    "role": "assistant",
                    "content": [{
                        "type": "output_text",
                        "text": assistant_text,
                        "annotations": []
                    }]
                }],
                "usage": {
                    "input_tokens": 10,
                    "input_tokens_details": {"cached_tokens": 0},
                    "output_tokens": 5,
                    "output_tokens_details": {"reasoning_tokens": 0},
                    "total_tokens": 15
                }
            }
        })
        .to_string()
    }

    fn completed_empty_warmup_json(response_id: &str) -> String {
        serde_json::json!({
            "type": "response.completed",
            "sequence_number": 1,
            "response": {
                "id": response_id,
                "object": "response",
                "created_at": 1_700_000_000,
                "status": "completed",
                "model": "gpt-5.4",
                "output": []
            }
        })
        .to_string()
    }

    fn created_event_json(response_id: &str) -> String {
        serde_json::json!({
            "type": "response.created",
            "sequence_number": 0,
            "response": {
                "id": response_id,
                "object": "response",
                "created_at": 1_700_000_000,
                "status": "in_progress",
                "model": "gpt-5.4",
                "output": []
            }
        })
        .to_string()
    }

    fn text_delta_event_json(item_id: &str, delta: &str) -> String {
        serde_json::json!({
            "type": "response.output_text.delta",
            "sequence_number": 1,
            "item_id": item_id,
            "output_index": 0,
            "content_index": 0,
            "delta": delta,
            "logprobs": []
        })
        .to_string()
    }

    fn sse_response_bytes(response_id: &str, text: &str) -> String {
        let body = format!(
            "event: response.created\ndata: {}\n\nevent: response.output_text.delta\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
            created_event_json(response_id),
            text_delta_event_json("msg_http", text),
            completed_event_json(response_id, text),
        );
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    fn make_loopback_client(
        base_url: &str,
        api_key: &str,
        ws_config: ResponsesWsConfig,
        extra_headers: indexmap::IndexMap<String, String>,
        model: &str,
    ) -> SamplingClient {
        let cfg = SamplerConfig {
            base_url: base_url.to_owned(),
            api_key: Some(api_key.to_owned()),
            model: model.to_owned(),
            api_backend: ApiBackend::Responses,
            auth_scheme: AuthScheme::Bearer,
            extra_headers,
            ws_config,
            context_window: 128_000,
            ..Default::default()
        };
        SamplingClient::new(cfg).expect("build loopback SamplingClient")
    }

    fn conv_request(model: &str, items: Vec<ConversationItem>) -> ConversationRequest {
        ConversationRequest {
            model: Some(model.to_owned()),
            items,
            ..Default::default()
        }
    }

    async fn collect_stream_text_and_error(
        client: &SamplingClient,
        request: ConversationRequest,
        session: &WsResponsesSession,
        budget: &mut WsTurnBudget,
    ) -> std::result::Result<(String, bool), (String, SamplingError, bool)> {
        let mut d_anchor = None;
        let output_observed = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let (raw, meta, doom) = match client
            .conversation_stream_responses_with_ws(
                request,
                &mut d_anchor,
                Some(session),
                Some(budget),
                Arc::clone(&output_observed),
                cancel,
                Duration::from_secs(5),
            )
            .await
        {
            Ok(parts) => parts,
            Err(err) => {
                return Err((
                    String::new(),
                    err,
                    output_observed.load(Ordering::Acquire),
                ));
            }
        };
        let l2 = stream_responses_tracked(
            raw,
            meta,
            RequestId::from("ws-test"),
            Duration::from_secs(5),
            doom,
            Arc::clone(&output_observed),
            Default::default(),
        );
        tokio::pin!(l2);
        let mut text = String::new();
        let mut failed_msg = None;
        while let Some(ev) = l2.next().await {
            match ev {
                crate::events::SamplingEvent::ChannelToken {
                    channel: crate::events::SamplingChannel::Text,
                    text: delta,
                    ..
                } => text.push_str(&delta),
                crate::events::SamplingEvent::Completed { response, .. } => {
                    if text.is_empty() {
                        for item in response.items {
                            if let ConversationItem::Assistant(a) = item {
                                text.push_str(&a.content);
                            }
                        }
                    }
                    return Ok((text, output_observed.load(Ordering::Acquire)));
                }
                crate::events::SamplingEvent::Failed { error, .. } => {
                    failed_msg = Some(error.message);
                }
                _ => {}
            }
        }
        Err((
            text,
            SamplingError::EventStreamError(
                failed_msg.unwrap_or_else(|| "stream ended without completion".to_owned()),
            ),
            output_observed.load(Ordering::Acquire),
        ))
    }

    #[test]
    fn non_input_field_mutation_and_unknown_extra_key_force_ws_full() {
        let base_val = sample_envelope();
        let prev = WsRequestEnvelope::parse(&base_val).expect("parse base");
        let prev_resp = WsLastResponse {
            response_id: "resp_1".to_owned(),
            emitted_items: vec![serde_json::json!({
                "type": "message",
                "id": "msg_srv_1",
                "status": "completed",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "ok", "annotations": []}]
            })],
            from_warmup: false,
        };

        // Matching non-input fields + extending input by one user message -> Incremental.
        let mut next_val = base_val.clone();
        next_val
            .get_mut("input")
            .and_then(Value::as_array_mut)
            .expect("input array")
            .extend([
                serde_json::json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "ok"}]
                }),
                serde_json::json!({
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "turn 2"}]
                }),
            ]);
        let next_env = WsRequestEnvelope::parse(&next_val).expect("parse next");
        let plan = plan_ws_send(&next_env, Some(&prev), Some(&prev_resp));
        match plan {
            WsSendPlan::Incremental {
                previous_response_id,
                suffix_items,
            } => {
                assert_eq!(previous_response_id, "resp_1");
                assert_eq!(suffix_items.len(), 1);
            }
            other => panic!("expected incremental plan, got {other:?}"),
        }

        // Mutating any single non-input field must force `ws_full`.
        let mutations: Vec<(&str, Value)> = vec![
            ("model", serde_json::json!("gpt-5.4-mini")),
            ("instructions", serde_json::json!("Be verbose")),
            ("tools", serde_json::json!([])),
            ("tool_choice", serde_json::json!("none")),
            ("parallel_tool_calls", serde_json::json!(false)),
            ("reasoning", serde_json::json!({"effort": "high"})),
            ("store", serde_json::json!(true)),
            ("include", serde_json::json!([])),
            ("service_tier", serde_json::json!("flex")),
            ("prompt_cache_key", serde_json::json!("cache-k2")),
            (
                "prompt_cache_options",
                serde_json::json!({"retention": "24h"}),
            ),
            ("prompt_cache_retention", serde_json::json!("24h")),
            ("text", serde_json::json!({"verbosity": "high"})),
            ("truncation", serde_json::json!("auto")),
            ("max_output_tokens", serde_json::json!(4096)),
            ("temperature", serde_json::json!(0.8)),
            ("top_p", serde_json::json!(0.5)),
            ("metadata", serde_json::json!({"k": "v2"})),
            ("stream_tool_calls", serde_json::json!(true)),
        ];
        for (field, new_val) in mutations {
            let mut mutated = next_val.clone();
            mutated
                .as_object_mut()
                .expect("object")
                .insert(field.to_owned(), new_val);
            let env = WsRequestEnvelope::parse(&mutated).expect("parse mutated");
            let plan = plan_ws_send(&env, Some(&prev), Some(&prev_resp));
            assert_eq!(
                plan,
                WsSendPlan::Full {
                    reason: NonIncrementalReason::NonInputFieldChanged(field),
                },
                "mutating {field} must force ws_full"
            );
            let frame = build_ws_create_frame(&mutated, &plan, None);
            assert!(
                frame.get("previous_response_id").is_none(),
                "ws_full frame must omit previous_response_id for {field}"
            );
        }

        // Unknown extra top-level key fails closed to `UnknownExtraField`.
        let mut with_unknown = next_val.clone();
        with_unknown
            .as_object_mut()
            .expect("object")
            .insert("unrecognized_future_knob".to_owned(), serde_json::json!(1));
        let unknown_env = WsRequestEnvelope::parse(&with_unknown).expect("parse unknown");
        assert_eq!(
            plan_ws_send(&unknown_env, Some(&prev), Some(&prev_resp)),
            WsSendPlan::Full {
                reason: NonIncrementalReason::UnknownExtraField(
                    "unrecognized_future_knob".to_owned()
                ),
            }
        );
    }

    #[test]
    fn truncated_or_mutated_prior_input_or_emitted_item_prefix_forces_ws_full() {
        let base_val = sample_envelope();
        let prev = WsRequestEnvelope::parse(&base_val).expect("parse base");
        let prev_resp = WsLastResponse {
            response_id: "resp_1".to_owned(),
            emitted_items: vec![serde_json::json!({
                "type": "function_call",
                "id": "fc_srv_1",
                "status": "completed",
                "call_id": "call_1",
                "name": "read_file",
                "arguments": "{\"path\":\"a.rs\"}"
            })],
            from_warmup: false,
        };

        // 1. Truncated input (shorter than previous_input + emitted_items) -> ws_full.
        let mut truncated = base_val.clone();
        truncated
            .get_mut("input")
            .and_then(Value::as_array_mut)
            .expect("input")
            .pop();
        let trunc_env = WsRequestEnvelope::parse(&truncated).expect("parse truncated");
        assert_eq!(
            plan_ws_send(&trunc_env, Some(&prev), Some(&prev_resp)),
            WsSendPlan::Full {
                reason: NonIncrementalReason::InputShorterThanExpected {
                    expected_prefix_len: 3,
                    actual_len: 1,
                },
            }
        );

        // 2. Mutated prior input text -> ws_full at index 1.
        let mut mutated_prior = base_val.clone();
        let items = mutated_prior
            .get_mut("input")
            .and_then(Value::as_array_mut)
            .expect("input");
        if let Some(second) = items.get_mut(1) {
            *second = serde_json::json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "turn 1 EDITED"}]
            });
        }
        items.push(serde_json::json!({
            "type": "function_call",
            "call_id": "call_1",
            "name": "read_file",
            "arguments": "{\"path\":\"a.rs\"}"
        }));
        let mutated_prior_env = WsRequestEnvelope::parse(&mutated_prior).expect("parse");
        assert_eq!(
            plan_ws_send(&mutated_prior_env, Some(&prev), Some(&prev_resp)),
            WsSendPlan::Full {
                reason: NonIncrementalReason::InputPrefixMismatch { index: 1 },
            }
        );

        // 3. Mutated emitted tool call arguments -> ws_full at index 2.
        let mut mutated_emitted = base_val.clone();
        mutated_emitted
            .get_mut("input")
            .and_then(Value::as_array_mut)
            .expect("input")
            .push(serde_json::json!({
                "type": "function_call",
                "call_id": "call_1",
                "name": "read_file",
                "arguments": "{\"path\":\"b.rs\"}"
            }));
        let mutated_emitted_env = WsRequestEnvelope::parse(&mutated_emitted).expect("parse");
        assert_eq!(
            plan_ws_send(&mutated_emitted_env, Some(&prev), Some(&prev_resp)),
            WsSendPlan::Full {
                reason: NonIncrementalReason::InputPrefixMismatch { index: 2 },
            }
        );

        // 4. Empty response_id -> ws_full.
        let empty_id_resp = WsLastResponse {
            response_id: String::new(),
            emitted_items: Vec::new(),
            from_warmup: false,
        };
        assert_eq!(
            plan_ws_send(&prev, Some(&prev), Some(&empty_id_resp)),
            WsSendPlan::Full {
                reason: NonIncrementalReason::EmptyResponseId,
            }
        );
    }

    #[test]
    fn leased_exec_and_custom_routes_are_rejected_by_admits_responses_ws() {
        for (selection, url, auth) in [
            (
                ProviderSelection {
                    profile: Some(RouteProfile::ChatGptPlan),
                    ..Default::default()
                },
                "https://api.openai.com/v1",
                AuthMethod::LeasedCredential,
            ),
            (
                ProviderSelection {
                    profile: Some(RouteProfile::CopilotPlan),
                    ..Default::default()
                },
                "https://api.githubcopilot.com",
                AuthMethod::LeasedCredential,
            ),
            (
                ProviderSelection::default(),
                "https://api.openai.com/v1",
                AuthMethod::ExecCommand,
            ),
            (
                ProviderSelection {
                    profile: Some(RouteProfile::Custom),
                    ..Default::default()
                },
                "https://api.openai.com/v1",
                AuthMethod::ApiKey,
            ),
        ] {
            let provider = ProviderConfig::resolve(
                &selection,
                url,
                Some(ModelFamily::OpenAi),
                auth,
                AuthScheme::Bearer,
            );
            assert!(
                !provider.admits_responses_ws(url, auth, ApiBackend::Responses),
                "admits_responses_ws must reject {selection:?} auth={auth:?}"
            );
            let client = SamplingClient::new(SamplerConfig {
                base_url: url.to_owned(),
                api_key: Some("k".to_owned()),
                model: "gpt-5.4".to_owned(),
                api_backend: ApiBackend::Responses,
                auth_scheme: AuthScheme::Bearer,
                route: Some(Arc::new(ModelBinding {
                    provider,
                    helper_scope: None,
                    wire_capabilities: WireCapabilities::default(),
                    model_family: Some(ModelFamily::OpenAi),
                    compression: None,
                    strict_responses_input: false,
                    normalize_content_types: false,
                })),
                ws_config: ResponsesWsConfig {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            })
            .expect("client");
            let session = WsResponsesSession::new();
            assert!(!client.ws_route_admitted(&session));
        }
    }

    #[test]
    fn sanitize_ws_handshake_headers_strips_xai_and_proxy_headers_on_direct_openai() {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer sk-openai"));
        headers.insert(
            HeaderName::from_static("x-grok-session-id"),
            HeaderValue::from_static("sess-1"),
        );
        headers.insert(
            HeaderName::from_static("x-xai-token-auth"),
            HeaderValue::from_static("secret"),
        );
        headers.insert(
            HeaderName::from_static("x-authenticateresponse"),
            HeaderValue::from_static("secret"),
        );
        headers.insert(
            HeaderName::from_static("x-openai-internal-codex-responses-lite"),
            HeaderValue::from_static("true"),
        );
        headers.insert(
            HeaderName::from_static("x-codex-window-id"),
            HeaderValue::from_static("win-1"),
        );
        headers.insert(
            HeaderName::from_static("x-compaction-at"),
            HeaderValue::from_static("1000"),
        );
        headers.insert(
            HeaderName::from_static("x-compactions-remaining"),
            HeaderValue::from_static("3"),
        );
        headers.insert(
            HeaderName::from_static("copilot-integration-id"),
            HeaderValue::from_static("copilot-developer-cli"),
        );
        headers.insert(
            HeaderName::from_static("user-agent"),
            HeaderValue::from_static("grok-test/1.0"),
        );

        sanitize_ws_handshake_headers(RouteProfile::OpenAiPublicApi, &mut headers);

        assert!(headers.contains_key(AUTHORIZATION));
        assert!(headers.contains_key("user-agent"));
        for forbidden in [
            "x-grok-session-id",
            "x-xai-token-auth",
            "x-authenticateresponse",
            "x-openai-internal-codex-responses-lite",
            "x-codex-window-id",
            "x-compaction-at",
            "x-compactions-remaining",
            "copilot-integration-id",
        ] {
            assert!(
                !headers.contains_key(forbidden),
                "header {forbidden} must be stripped on direct OpenAI WS"
            );
        }
    }

    #[tokio::test]
    async fn prewarm_generate_false_completes_before_turn1_sends_incremental_delta() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let received_frames = Arc::new(Mutex::new(Vec::<Value>::new()));
        let ws_connections = Arc::new(AtomicUsize::new(0));
        let frames_srv = Arc::clone(&received_frames);
        let conns_srv = Arc::clone(&ws_connections);

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            conns_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("accept ws");
            let mut turn_idx = 0usize;
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(txt) = msg {
                    let frame: Value = serde_json::from_str(txt.as_str()).expect("json frame");
                    frames_srv.lock().await.push(frame.clone());
                    turn_idx += 1;
                    if frame.get("generate").and_then(Value::as_bool) == Some(false) {
                        // Delay slightly to prove prewarm awaits `response.completed`.
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        ws.send(Message::Text(Utf8Bytes::from(completed_empty_warmup_json(
                            "resp_warmup_1",
                        ))))
                        .await
                        .expect("send warmup completed");
                    } else if turn_idx == 2 {
                        ws.send(Message::Text(Utf8Bytes::from(created_event_json(
                            "resp_turn_1",
                        ))))
                        .await
                        .expect("created");
                        ws.send(Message::Text(Utf8Bytes::from(text_delta_event_json(
                            "msg_resp_turn_1",
                            "Hello from Turn 1",
                        ))))
                        .await
                        .expect("delta");
                        ws.send(Message::Text(Utf8Bytes::from(completed_event_json(
                            "resp_turn_1",
                            "Hello from Turn 1",
                        ))))
                        .await
                        .expect("completed");
                    } else {
                        ws.send(Message::Text(Utf8Bytes::from(completed_event_json(
                            "resp_turn_2",
                            "Hello from Turn 2",
                        ))))
                        .await
                        .expect("completed 2");
                        break;
                    }
                }
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                prewarm_enabled: true,
                max_ws_creates_per_turn: 2,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();
        let mut budget = WsTurnBudget::new(2);
        let mut d_anchor = None;
        let cancel = CancellationToken::new();

        // Prewarm with system prefix only.
        let warmup_req = conv_request(
            "gpt-5.4",
            vec![ConversationItem::system("You are a helpful assistant.")],
        );
        let outcome = client
            .prewarm_conversation_responses_ws(
                warmup_req,
                &mut d_anchor,
                &session,
                &mut budget,
                &cancel,
            )
            .await
            .expect("prewarm ok");
        assert_eq!(
            outcome,
            PrewarmWsOutcome::Warmed {
                response_id: "resp_warmup_1".to_owned()
            }
        );
        assert_eq!(budget.ws_creates_used, 1);
        assert_eq!(
            session.last_response_id().await.as_deref(),
            Some("resp_warmup_1")
        );

        // Turn 1 extends the warmup prefix with a user turn -> incremental delta!
        let turn1_req = conv_request(
            "gpt-5.4",
            vec![
                ConversationItem::system("You are a helpful assistant."),
                ConversationItem::user("Hi Turn 1"),
            ],
        );
        let (text1, _) = collect_stream_text_and_error(&client, turn1_req, &session, &mut budget)
            .await
            .expect("turn 1 succeeds");
        assert_eq!(text1, "Hello from Turn 1");
        assert_eq!(budget.ws_creates_used, 2);

        // Turn 2 extends Turn 1 + emitted assistant message -> incremental delta!
        let mut budget2 = WsTurnBudget::new(2);
        let turn2_req = conv_request(
            "gpt-5.4",
            vec![
                ConversationItem::system("You are a helpful assistant."),
                ConversationItem::user("Hi Turn 1"),
                ConversationItem::assistant("Hello from Turn 1"),
                ConversationItem::user("Hi Turn 2"),
            ],
        );
        let (text2, _) = collect_stream_text_and_error(&client, turn2_req, &session, &mut budget2)
            .await
            .expect("turn 2 succeeds");
        assert_eq!(text2, "Hello from Turn 2");

        server.await.expect("server join");
        assert_eq!(ws_connections.load(Ordering::SeqCst), 1);

        let frames = received_frames.lock().await;
        assert_eq!(frames.len(), 3);
        let f0 = frames.first().expect("warmup frame");
        assert_eq!(f0.get("type").and_then(Value::as_str), Some("response.create"));
        assert_eq!(f0.get("generate").and_then(Value::as_bool), Some(false));
        assert!(f0.get("previous_response_id").is_none());

        let f1 = frames.get(1).expect("turn 1 frame");
        assert_eq!(
            f1.get("previous_response_id").and_then(Value::as_str),
            Some("resp_warmup_1")
        );
        assert_eq!(
            f1.get("input").and_then(Value::as_array).map(Vec::len),
            Some(1),
            "Turn 1 must send only the 1 new user suffix item"
        );

        let f2 = frames.get(2).expect("turn 2 frame");
        assert_eq!(
            f2.get("previous_response_id").and_then(Value::as_str),
            Some("resp_turn_1")
        );
        assert_eq!(
            f2.get("input").and_then(Value::as_array).map(Vec::len),
            Some(1),
            "Turn 2 must send only the 1 new user suffix item"
        );
    }

    #[tokio::test]
    async fn previous_response_not_found_recovers_before_output_but_never_after_first_delta() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let received_frames = Arc::new(Mutex::new(Vec::<Value>::new()));
        let ws_connections = Arc::new(AtomicUsize::new(0));
        let http_requests = Arc::new(AtomicUsize::new(0));
        let frames_srv = Arc::clone(&received_frames);
        let conns_srv = Arc::clone(&ws_connections);
        let http_srv = Arc::clone(&http_requests);

        let server = tokio::spawn(async move {
            // Serve the single WS connection handling Turns 1, 2 (recovery), and 3 (post-output error).
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut peek = [0u8; 512];
                let n = stream.peek(&mut peek).await.unwrap_or(0);
                let head = String::from_utf8_lossy(peek.get(..n).unwrap_or(&[]));
                if head.to_ascii_lowercase().contains("upgrade: websocket") {
                    conns_srv.fetch_add(1, Ordering::SeqCst);
                    let mut ws = tokio_tungstenite::accept_async(stream)
                        .await
                        .expect("accept ws");
                    let mut seq = 0usize;
                    while let Some(Ok(Message::Text(txt))) = ws.next().await {
                        let frame: Value = serde_json::from_str(txt.as_str()).expect("json");
                        frames_srv.lock().await.push(frame);
                        seq += 1;
                        match seq {
                            // Turn 1 succeeds and establishes resp_t1.
                            1 => {
                                ws.send(Message::Text(Utf8Bytes::from(completed_event_json(
                                    "resp_t1", "ok1",
                                ))))
                                .await
                                .expect("t1");
                            }
                            // Turn 2 incremental attempt fails BEFORE output with previous_response_not_found.
                            2 => {
                                ws.send(Message::Text(Utf8Bytes::from(
                                    serde_json::json!({
                                        "type": "error",
                                        "status": 400,
                                        "error": {
                                            "code": "previous_response_not_found",
                                            "message": "previous response expired"
                                        }
                                    })
                                    .to_string(),
                                )))
                                .await
                                .expect("err pre-output");
                            }
                            // Turn 2 full resend on the SAME socket succeeds and establishes resp_t2.
                            3 => {
                                ws.send(Message::Text(Utf8Bytes::from(completed_event_json(
                                    "resp_t2", "recovered2",
                                ))))
                                .await
                                .expect("t2");
                            }
                            // Turn 3 emits a delta FIRST, THEN fails with previous_response_not_found!
                            4 => {
                                ws.send(Message::Text(Utf8Bytes::from(created_event_json(
                                    "resp_t3",
                                ))))
                                .await
                                .expect("t3 created");
                                ws.send(Message::Text(Utf8Bytes::from(text_delta_event_json(
                                    "msg_t3", "partial-",
                                ))))
                                .await
                                .expect("t3 delta");
                                ws.send(Message::Text(Utf8Bytes::from(
                                    serde_json::json!({
                                        "type": "error",
                                        "status": 400,
                                        "error": {
                                            "code": "previous_response_not_found",
                                            "message": "late error after delta"
                                        }
                                    })
                                    .to_string(),
                                )))
                                .await
                                .expect("t3 late err");
                                break;
                            }
                            _ => break,
                        }
                    }
                } else {
                    http_srv.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(sse_response_bytes("resp_http", "should-not-happen").as_bytes())
                        .await;
                }
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                max_ws_creates_per_turn: 2,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();

        // Turn 1
        let mut b1 = WsTurnBudget::new(2);
        let (t1, _) = collect_stream_text_and_error(
            &client,
            conv_request("gpt-5.4", vec![ConversationItem::user("u1")]),
            &session,
            &mut b1,
        )
        .await
        .expect("turn 1");
        assert_eq!(t1, "ok1");

        // Turn 2: pre-output previous_response_not_found clears continuation and resends full on SAME socket.
        let mut b2 = WsTurnBudget::new(2);
        let (t2, _) = collect_stream_text_and_error(
            &client,
            conv_request(
                "gpt-5.4",
                vec![
                    ConversationItem::user("u1"),
                    ConversationItem::assistant("ok1"),
                    ConversationItem::user("u2"),
                ],
            ),
            &session,
            &mut b2,
        )
        .await
        .expect("turn 2 recovers via single ws_full resend");
        assert_eq!(t2, "recovered2");
        assert_eq!(b2.ws_creates_used, 2);

        // Turn 3: error AFTER first emitted delta MUST surface error with ZERO resend and ZERO HTTP fallback.
        let mut b3 = WsTurnBudget::new(2);
        let err_res = collect_stream_text_and_error(
            &client,
            conv_request(
                "gpt-5.4",
                vec![
                    ConversationItem::user("u1"),
                    ConversationItem::assistant("ok1"),
                    ConversationItem::user("u2"),
                    ConversationItem::assistant("recovered2"),
                    ConversationItem::user("u3"),
                ],
            ),
            &session,
            &mut b3,
        )
        .await;
        let (partial, err, observed) = err_res.expect_err("must fail after partial delta");
        assert_eq!(partial, "partial-");
        assert!(observed, "output_observed must be true after partial delta");
        assert!(
            err.to_string().contains("late error after delta"),
            "unexpected error: {err}"
        );
        assert_eq!(
            b3.ws_creates_used, 1,
            "must NOT resend after output was observed"
        );

        server.await.expect("server join");
        assert_eq!(ws_connections.load(Ordering::SeqCst), 1);
        assert_eq!(
            http_requests.load(Ordering::SeqCst),
            0,
            "must NOT fall back to HTTP after output was observed"
        );

        let frames = received_frames.lock().await;
        assert_eq!(frames.len(), 4);
        assert_eq!(
            frames
                .get(1)
                .and_then(|f| f.get("previous_response_id"))
                .and_then(Value::as_str),
            Some("resp_t1")
        );
        assert!(
            frames
                .get(2)
                .and_then(|f| f.get("previous_response_id"))
                .is_none(),
            "Turn 2 recovery resend must omit previous_response_id"
        );
        assert_eq!(
            frames
                .get(2)
                .and_then(|f| f.get("input"))
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(3),
            "Turn 2 recovery resend must send full input"
        );
    }

    #[tokio::test]
    async fn http_426_upgrade_required_disables_ws_for_session_and_routes_turns_to_http_sse() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let ws_attempts = Arc::new(AtomicUsize::new(0));
        let http_attempts = Arc::new(AtomicUsize::new(0));
        let ws_srv = Arc::clone(&ws_attempts);
        let http_srv = Arc::clone(&http_attempts);

        let server = tokio::spawn(async move {
            // Expect 1 WS 426 rejection + 2 HTTP SSE requests (Turn 1 fallback + Turn 2 direct HTTP).
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(buf.get(..n).unwrap_or(&[]));
                if req.to_ascii_lowercase().contains("upgrade: websocket") {
                    ws_srv.fetch_add(1, Ordering::SeqCst);
                    let resp = "HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    stream.write_all(resp.as_bytes()).await.expect("write 426");
                } else {
                    let count = http_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    let resp = sse_response_bytes(
                        &format!("resp_http_{count}"),
                        &format!("http-turn-{count}"),
                    );
                    stream.write_all(resp.as_bytes()).await.expect("write sse");
                }
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();

        let mut b1 = WsTurnBudget::new(2);
        let (t1, _) = collect_stream_text_and_error(
            &client,
            conv_request("gpt-5.4", vec![ConversationItem::user("u1")]),
            &session,
            &mut b1,
        )
        .await
        .expect("turn 1 falls back to HTTP SSE");
        assert_eq!(t1, "http-turn-1");
        assert!(matches!(
            session.fallback_state().await,
            WsFallbackState::DisabledForSession { .. }
        ));

        let mut b2 = WsTurnBudget::new(2);
        let (t2, _) = collect_stream_text_and_error(
            &client,
            conv_request("gpt-5.4", vec![ConversationItem::user("u2")]),
            &session,
            &mut b2,
        )
        .await
        .expect("turn 2 routes straight to HTTP SSE");
        assert_eq!(t2, "http-turn-2");

        server.await.expect("server join");
        assert_eq!(ws_attempts.load(Ordering::SeqCst), 1);
        assert_eq!(http_attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn credential_and_header_changes_invalidate_cached_socket_and_never_leak() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen_auth = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_frames = Arc::new(Mutex::new(Vec::<Value>::new()));
        let auth_srv = Arc::clone(&seen_auth);
        let frames_srv = Arc::clone(&seen_frames);

        let server = tokio::spawn(async move {
            for idx in 1..=2usize {
                let (stream, _) = listener.accept().await.expect("accept");
                let auth_cap = Arc::clone(&auth_srv);
                let mut ws = tokio_tungstenite::accept_hdr_async(
                    stream,
                    move |req: &Request, resp: Response| -> std::result::Result<Response, ErrorResponse> {
                        let auth = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        if let Ok(mut guard) = auth_cap.try_lock() {
                            guard.push(auth);
                        }
                        Ok(resp)
                    },
                )
                .await
                .expect("accept hdr");
                if let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let frame: Value = serde_json::from_str(txt.as_str()).expect("json");
                    frames_srv.lock().await.push(frame);
                    ws.send(Message::Text(Utf8Bytes::from(completed_event_json(
                        &format!("resp_c{idx}"),
                        &format!("ok-{idx}"),
                    ))))
                    .await
                    .expect("send completed");
                }
            }
        });

        let ws_cfg = ResponsesWsConfig {
            enabled: true,
            ..Default::default()
        };
        let session = WsResponsesSession::for_loopback_test();

        let client1 = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-cred-A",
            ws_cfg.clone(),
            [("x-custom-routing".to_owned(), "v1".to_owned())].into(),
            "gpt-5.4",
        );
        let mut b1 = WsTurnBudget::new(2);
        let (t1, _) = collect_stream_text_and_error(
            &client1,
            conv_request("gpt-5.4", vec![ConversationItem::user("hello")]),
            &session,
            &mut b1,
        )
        .await
        .expect("turn 1");
        assert_eq!(t1, "ok-1");

        // Rotate credential on Turn 2: MUST drop cached socket, open new socket with sk-cred-B,
        // and omit previous_response_id.
        let client2 = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-cred-B",
            ws_cfg,
            [("x-custom-routing".to_owned(), "v1".to_owned())].into(),
            "gpt-5.4",
        );
        let mut b2 = WsTurnBudget::new(2);
        let (t2, _) = collect_stream_text_and_error(
            &client2,
            conv_request(
                "gpt-5.4",
                vec![
                    ConversationItem::user("hello"),
                    ConversationItem::assistant("ok-1"),
                    ConversationItem::user("next"),
                ],
            ),
            &session,
            &mut b2,
        )
        .await
        .expect("turn 2");
        assert_eq!(t2, "ok-2");

        server.await.expect("server join");
        let auths = seen_auth.lock().await;
        assert_eq!(auths.as_slice(), &["Bearer sk-cred-A", "Bearer sk-cred-B"]);
        let frames = seen_frames.lock().await;
        assert_eq!(frames.len(), 2);
        assert!(
            frames
                .get(1)
                .and_then(|f| f.get("previous_response_id"))
                .is_none(),
            "credential change must clear continuation state"
        );
    }

    #[tokio::test]
    async fn max_ws_creates_per_turn_counts_warmup_plus_live_and_rejects_over_budget_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let frames_count = Arc::new(AtomicUsize::new(0));
        let conns_count = Arc::new(AtomicUsize::new(0));
        let fc_srv = Arc::clone(&frames_count);
        let cc_srv = Arc::clone(&conns_count);

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            cc_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("accept ws");
            let mut step = 0usize;
            while let Some(Ok(Message::Text(_))) = ws.next().await {
                fc_srv.fetch_add(1, Ordering::SeqCst);
                step += 1;
                if step == 1 {
                    ws.send(Message::Text(Utf8Bytes::from(completed_empty_warmup_json(
                        "resp_warm",
                    ))))
                    .await
                    .expect("warmup");
                } else {
                    // Return connection limit reached on Turn 1 create; client has 0 remaining budget (2/2 used).
                    ws.send(Message::Text(Utf8Bytes::from(
                        serde_json::json!({
                            "type": "error",
                            "status": 429,
                            "error": {
                                "code": "websocket_connection_limit_reached",
                                "message": "connection limit reached"
                            }
                        })
                        .to_string(),
                    )))
                    .await
                    .expect("limit err");
                    break;
                }
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                prewarm_enabled: true,
                max_ws_creates_per_turn: 2,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();
        let mut budget = WsTurnBudget::new(2);
        let mut d_anchor = None;
        let cancel = CancellationToken::new();

        let warmup = client
            .prewarm_conversation_responses_ws(
                conv_request("gpt-5.4", vec![ConversationItem::system("sys")]),
                &mut d_anchor,
                &session,
                &mut budget,
                &cancel,
            )
            .await
            .expect("warmup");
        assert!(matches!(warmup, PrewarmWsOutcome::Warmed { .. }));
        assert_eq!(budget.ws_creates_used, 1);

        let res = collect_stream_text_and_error(
            &client,
            conv_request(
                "gpt-5.4",
                vec![
                    ConversationItem::system("sys"),
                    ConversationItem::user("hello"),
                ],
            ),
            &session,
            &mut budget,
        )
        .await;
        let (_text, err, _obs) = res.expect_err("over-budget reconnect must be rejected");
        assert!(
            err.to_string().contains("websocket create budget exhausted"),
            "expected budget exhaustion error, got: {err}"
        );
        assert_eq!(budget.ws_creates_used, 2);

        server.await.expect("server join");
        assert_eq!(conns_count.load(Ordering::SeqCst), 1);
        assert_eq!(
            frames_count.load(Ordering::SeqCst),
            2,
            "server must receive only warmup + live create (never an over-budget 3rd create)"
        );
    }

    #[tokio::test]
    async fn ws_close_1009_and_max_transport_failures_disable_ws_cleanly_before_output() {
        // Case A: WS Close 1009 (MessageTooBig) disables WS immediately for the session.
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let ws_attempts = Arc::new(AtomicUsize::new(0));
            let http_attempts = Arc::new(AtomicUsize::new(0));
            let ws_srv = Arc::clone(&ws_attempts);
            let http_srv = Arc::clone(&http_attempts);

            let server = tokio::spawn(async move {
                for _ in 0..3 {
                    let (mut stream, _) = listener.accept().await.expect("accept");
                    let mut peek = [0u8; 512];
                    let n = stream.peek(&mut peek).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(peek.get(..n).unwrap_or(&[]));
                    if head.to_ascii_lowercase().contains("upgrade: websocket") {
                        ws_srv.fetch_add(1, Ordering::SeqCst);
                        let mut ws = tokio_tungstenite::accept_async(stream)
                            .await
                            .expect("accept ws");
                        let _ = ws.next().await;
                        let _ = ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Size,
                                reason: Utf8Bytes::from_static("message too big"),
                            }))
                            .await;
                    } else {
                        let count = http_srv.fetch_add(1, Ordering::SeqCst) + 1;
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf).await;
                        stream
                            .write_all(
                                sse_response_bytes(
                                    &format!("resp_1009_{count}"),
                                    &format!("http-1009-{count}"),
                                )
                                .as_bytes(),
                            )
                            .await
                            .expect("write sse");
                    }
                }
            });

            let client = make_loopback_client(
                &format!("http://{addr}/v1"),
                "sk-test",
                ResponsesWsConfig {
                    enabled: true,
                    ..Default::default()
                },
                Default::default(),
                "gpt-5.4",
            );
            let session = WsResponsesSession::for_loopback_test();

            let mut b1 = WsTurnBudget::new(2);
            let (t1, _) = collect_stream_text_and_error(
                &client,
                conv_request("gpt-5.4", vec![ConversationItem::user("big")]),
                &session,
                &mut b1,
            )
            .await
            .expect("turn 1 falls back to HTTP SSE after 1009");
            assert_eq!(t1, "http-1009-1");
            assert!(matches!(
                session.fallback_state().await,
                WsFallbackState::DisabledForSession { .. }
            ));

            let mut b2 = WsTurnBudget::new(2);
            let (t2, _) = collect_stream_text_and_error(
                &client,
                conv_request("gpt-5.4", vec![ConversationItem::user("next")]),
                &session,
                &mut b2,
            )
            .await
            .expect("turn 2 skips WS and goes straight to HTTP SSE");
            assert_eq!(t2, "http-1009-2");

            server.await.expect("server join");
            assert_eq!(ws_attempts.load(Ordering::SeqCst), 1);
            assert_eq!(http_attempts.load(Ordering::SeqCst), 2);
        }

        // Case B: `max_transport_failures` (default 2) disables WS on 2nd pre-output failure.
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let ws_attempts = Arc::new(AtomicUsize::new(0));
            let http_attempts = Arc::new(AtomicUsize::new(0));
            let ws_srv = Arc::clone(&ws_attempts);
            let http_srv = Arc::clone(&http_attempts);

            let server = tokio::spawn(async move {
                // 2 WS 500 failures + 3 HTTP SSE turns (Turn 1 fallback, Turn 2 fallback, Turn 3 direct).
                for _ in 0..5 {
                    let (mut stream, _) = listener.accept().await.expect("accept");
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(buf.get(..n).unwrap_or(&[]));
                    if req.to_ascii_lowercase().contains("upgrade: websocket") {
                        ws_srv.fetch_add(1, Ordering::SeqCst);
                        let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        stream.write_all(resp.as_bytes()).await.expect("write 503");
                    } else {
                        let count = http_srv.fetch_add(1, Ordering::SeqCst) + 1;
                        stream
                            .write_all(
                                sse_response_bytes(
                                    &format!("resp_tf_{count}"),
                                    &format!("http-tf-{count}"),
                                )
                                .as_bytes(),
                            )
                            .await
                            .expect("write sse");
                    }
                }
            });

            let client = make_loopback_client(
                &format!("http://{addr}/v1"),
                "sk-test",
                ResponsesWsConfig {
                    enabled: true,
                    max_transport_failures: 2,
                    ..Default::default()
                },
                Default::default(),
                "gpt-5.4",
            );
            let session = WsResponsesSession::for_loopback_test();

            for turn in 1..=3usize {
                let mut budget = WsTurnBudget::new(2);
                let (txt, _) = collect_stream_text_and_error(
                    &client,
                    conv_request("gpt-5.4", vec![ConversationItem::user(format!("t{turn}"))]),
                    &session,
                    &mut budget,
                )
                .await
                .expect("turn succeeds via HTTP SSE");
                assert_eq!(txt, format!("http-tf-{turn}"));
                if turn == 1 {
                    assert!(session.is_active().await, "1 failure < max(2) stays active");
                } else {
                    assert!(
                        !session.is_active().await,
                        "2nd failure engages DisabledForSession"
                    );
                }
            }

            server.await.expect("server join");
            assert_eq!(ws_attempts.load(Ordering::SeqCst), 2);
            assert_eq!(http_attempts.load(Ordering::SeqCst), 3);
        }
    }

    #[tokio::test]
    async fn turn_connect_wait_timeout_falls_back_cleanly_to_http_sse() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let http_attempts = Arc::new(AtomicUsize::new(0));
        let http_srv = Arc::clone(&http_attempts);

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(buf.get(..n).unwrap_or(&[]));
                if req.to_ascii_lowercase().contains("upgrade: websocket") {
                    // Stall WS handshake beyond `turn_connect_wait_ms` (60ms).
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        let _ = stream.shutdown().await;
                    });
                } else {
                    http_srv.fetch_add(1, Ordering::SeqCst);
                    stream
                        .write_all(sse_response_bytes("resp_timeout_http", "fast-http").as_bytes())
                        .await
                        .expect("write sse");
                }
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                turn_connect_wait_ms: 60,
                connect_timeout_ms: 5_000,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();
        let mut budget = WsTurnBudget::new(2);

        let (txt, _) = collect_stream_text_and_error(
            &client,
            conv_request("gpt-5.4", vec![ConversationItem::user("hi")]),
            &session,
            &mut budget,
        )
        .await
        .expect("turn 1 falls back cleanly to HTTP SSE on connect wait timeout");
        assert_eq!(txt, "fast-http");
        assert!(
            session.is_active().await,
            "single Turn 1 connect wait timeout falls back for that turn without disabling session"
        );

        server.await.expect("server join");
        assert_eq!(http_attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn websocket_connection_limit_reached_reconnects_fresh_socket_when_budget_allows() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let conns = Arc::new(AtomicUsize::new(0));
        let conns_srv = Arc::clone(&conns);

        let server = tokio::spawn(async move {
            // Socket 1 returns websocket_connection_limit_reached before output.
            let (s1, _) = listener.accept().await.expect("accept 1");
            conns_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws1 = tokio_tungstenite::accept_async(s1).await.expect("ws1");
            if let Some(Ok(Message::Text(_))) = ws1.next().await {
                ws1.send(Message::Text(Utf8Bytes::from(
                    serde_json::json!({
                        "type": "error",
                        "status": 429,
                        "error": {
                            "code": "websocket_connection_limit_reached",
                            "message": "connection limit reached"
                        }
                    })
                    .to_string(),
                )))
                .await
                .expect("send limit err");
            }

            // Socket 2 accepts fresh reconnect and completes cleanly.
            let (s2, _) = listener.accept().await.expect("accept 2");
            conns_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws2 = tokio_tungstenite::accept_async(s2).await.expect("ws2");
            if let Some(Ok(Message::Text(txt))) = ws2.next().await {
                let frame: Value = serde_json::from_str(txt.as_str()).expect("json");
                assert!(frame.get("previous_response_id").is_none());
                ws2.send(Message::Text(Utf8Bytes::from(completed_event_json(
                    "resp_reconnected",
                    "reconnected-ok",
                ))))
                .await
                .expect("send ok");
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                max_ws_creates_per_turn: 2,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();
        let mut budget = WsTurnBudget::new(2);

        let (txt, _) = collect_stream_text_and_error(
            &client,
            conv_request("gpt-5.4", vec![ConversationItem::user("hi")]),
            &session,
            &mut budget,
        )
        .await
        .expect("fresh reconnect succeeds");
        assert_eq!(txt, "reconnected-ok");
        assert_eq!(budget.ws_creates_used, 2);

        server.await.expect("server join");
        assert_eq!(conns.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn prewarm_http_426_engages_disabled_for_session_and_returns_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let resp =
                "HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(resp.as_bytes()).await.expect("write 426");
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                prewarm_enabled: true,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();
        let mut budget = WsTurnBudget::new(2);
        let mut d_anchor = None;
        let cancel = CancellationToken::new();

        let outcome = client
            .prewarm_conversation_responses_ws(
                conv_request("gpt-5.4", vec![ConversationItem::system("sys")]),
                &mut d_anchor,
                &session,
                &mut budget,
                &cancel,
            )
            .await
            .expect("prewarm returns FallbackToHttp");
        assert_eq!(
            outcome,
            PrewarmWsOutcome::FallbackToHttp {
                reason: "http_426_upgrade_required".to_owned(),
            }
        );
        assert!(matches!(
            session.fallback_state().await,
            WsFallbackState::DisabledForSession { .. }
        ));
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn pinned_input_file_http_400_reconnects_fresh_socket_and_resends_full() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let conns = Arc::new(AtomicUsize::new(0));
        let conns_srv = Arc::clone(&conns);

        let server = tokio::spawn(async move {
            let (s1, _) = listener.accept().await.expect("accept 1");
            conns_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws1 = tokio_tungstenite::accept_async(s1).await.expect("ws1");
            if let Some(Ok(Message::Text(_))) = ws1.next().await {
                ws1.send(Message::Text(Utf8Bytes::from(
                    serde_json::json!({
                        "type": "error",
                        "status": 400,
                        "error": {
                            "code": "invalid_input_file",
                            "message": "pinned input_file requires a fresh websocket connection"
                        }
                    })
                    .to_string(),
                )))
                .await
                .expect("send input_file 400");
            }

            let (s2, _) = listener.accept().await.expect("accept 2");
            conns_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws2 = tokio_tungstenite::accept_async(s2).await.expect("ws2");
            if let Some(Ok(Message::Text(txt))) = ws2.next().await {
                let frame: Value = serde_json::from_str(txt.as_str()).expect("json");
                assert!(frame.get("previous_response_id").is_none());
                ws2.send(Message::Text(Utf8Bytes::from(completed_event_json(
                    "resp_file_ok",
                    "file-reconnected-ok",
                ))))
                .await
                .expect("send ok");
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                max_ws_creates_per_turn: 2,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();
        let mut budget = WsTurnBudget::new(2);

        let (txt, _) = collect_stream_text_and_error(
            &client,
            conv_request("gpt-5.4", vec![ConversationItem::user("attach")]),
            &session,
            &mut budget,
        )
        .await
        .expect("fresh reconnect recovers from pinned input_file 400");
        assert_eq!(txt, "file-reconnected-ok");
        assert_eq!(budget.ws_creates_used, 2);

        server.await.expect("server join");
        assert_eq!(conns.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn preamble_idle_timeout_fires_even_when_keepalive_pings_tick_faster() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let pings_received = Arc::new(AtomicUsize::new(0));
        let pings_srv = Arc::clone(&pings_received);

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(socket).await.expect("ws");
            // Read the create frame, then stay silent (only replying Pong to Pings)
            // until the client closes on idle timeout.
            if let Some(Ok(Message::Text(_))) = ws.next().await {
                while let Some(msg) = ws.next().await {
                    match msg {
                        Ok(Message::Ping(p)) => {
                            pings_srv.fetch_add(1, Ordering::SeqCst);
                            let _ = ws.send(Message::Pong(p)).await;
                        }
                        Ok(Message::Close(_)) | Err(_) => break,
                        _ => {}
                    }
                }
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                ping_interval_ms: 25,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();
        let mut budget = WsTurnBudget::new(2);
        let mut d_anchor = None;
        let output_observed = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();

        let res = tokio::time::timeout(
            Duration::from_secs(2),
            client.conversation_stream_responses_with_ws(
                conv_request("gpt-5.4", vec![ConversationItem::user("hang")]),
                &mut d_anchor,
                Some(&session),
                Some(&mut budget),
                output_observed,
                cancel,
                Duration::from_millis(90),
            ),
        )
        .await
        .expect("idle timeout must not hang despite faster ping_interval_ms");

        let err = match res {
            Ok(_) => panic!("expected websocket idle timeout error"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("websocket idle timeout"),
            "unexpected error: {err}"
        );
        server.await.expect("server join");
        assert!(
            pings_received.load(Ordering::SeqCst) >= 1,
            "expected at least one keepalive ping before idle timeout fired"
        );
    }

    #[tokio::test]
    async fn cancelling_during_ws_connect_never_triggers_http_fallback_or_transport_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let connections = Arc::new(AtomicUsize::new(0));
        let conns_srv = Arc::clone(&connections);
        let accepted = Arc::new(tokio::sync::Notify::new());
        let accepted_srv = Arc::clone(&accepted);

        let server = tokio::spawn(async move {
            // Accept TCP connection and stall handshake so cancel_token fires mid-connect.
            let (_stream, _) = listener.accept().await.expect("accept");
            conns_srv.fetch_add(1, Ordering::SeqCst);
            accepted_srv.notify_one();
            tokio::time::sleep(Duration::from_millis(300)).await;
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                turn_connect_wait_ms: 5_000,
                connect_timeout_ms: 5_000,
                max_transport_failures: 1,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();
        let mut budget = WsTurnBudget::new(2);
        let mut d_anchor = None;
        let output_observed = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();

        tokio::spawn(async move {
            accepted.notified().await;
            cancel_trigger.cancel();
        });

        let res = client
            .conversation_stream_responses_with_ws(
                conv_request("gpt-5.4", vec![ConversationItem::user("cancel me")]),
                &mut d_anchor,
                Some(&session),
                Some(&mut budget),
                output_observed,
                cancel,
                Duration::from_secs(5),
            )
            .await;

        let err = match res {
            Ok(_) => panic!("cancelled connect must return error, not fall back to HTTP"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("cancelled"),
            "expected cancelled error, got: {err}"
        );
        assert!(
            session.is_active().await,
            "cancellation must NOT increment transport_failures or disable WS for session"
        );
        assert_eq!(
            connections.load(Ordering::SeqCst),
            1,
            "must NOT open a second connection for HTTP POST fallback after cancellation"
        );
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn idle_closed_socket_clears_continuation_so_next_turn_sends_full_on_fresh_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let frames_received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let frames_srv = Arc::clone(&frames_received);
        let pings_while_idle = Arc::new(AtomicUsize::new(0));
        let pings_srv = Arc::clone(&pings_while_idle);
        let closed_first = Arc::new(tokio::sync::Notify::new());
        let closed_first_srv = Arc::clone(&closed_first);

        let server = tokio::spawn(async move {
            // Connection 1: Turn 1 (ordinary assistant message, no tool calls).
            let (s1, _) = listener.accept().await.expect("accept 1");
            let mut ws1 = tokio_tungstenite::accept_async(s1).await.expect("ws1");
            if let Some(Ok(Message::Text(txt))) = ws1.next().await {
                let frame: Value = serde_json::from_str(txt.as_str()).expect("json 1");
                frames_srv.lock().await.push(frame);
                ws1.send(Message::Text(Utf8Bytes::from(completed_event_json(
                    "resp_idle_1",
                    "reply-1",
                ))))
                .await
                .expect("send 1");
            }
            // Wait for IdleSocketHolder to close after idle_close_ms without sending Pings.
            while let Some(msg) = ws1.next().await {
                match msg {
                    Ok(Message::Ping(_)) => {
                        pings_srv.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
            closed_first_srv.notify_one();

            // Connection 2: Turn 2 after idle close must open a fresh socket and send ws_full.
            let (s2, _) = listener.accept().await.expect("accept 2");
            let mut ws2 = tokio_tungstenite::accept_async(s2).await.expect("ws2");
            if let Some(Ok(Message::Text(txt))) = ws2.next().await {
                let frame: Value = serde_json::from_str(txt.as_str()).expect("json 2");
                frames_srv.lock().await.push(frame);
                ws2.send(Message::Text(Utf8Bytes::from(completed_event_json(
                    "resp_idle_2",
                    "reply-2",
                ))))
                .await
                .expect("send 2");
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                idle_close_ms: 50,
                ping_interval_ms: 15,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();

        let mut b1 = WsTurnBudget::new(2);
        let (t1, _) = collect_stream_text_and_error(
            &client,
            conv_request("gpt-5.4", vec![ConversationItem::user("turn 1")]),
            &session,
            &mut b1,
        )
        .await
        .expect("turn 1");
        assert_eq!(t1, "reply-1");

        // Wait until IdleSocketHolder closes connection 1 after idle_close_ms.
        tokio::time::timeout(Duration::from_secs(2), closed_first.notified())
            .await
            .expect("idle socket must close after idle_close_ms");
        assert_eq!(
            pings_while_idle.load(Ordering::SeqCst),
            0,
            "ordinary idle (not awaiting tool output) must send zero pings"
        );

        let mut b2 = WsTurnBudget::new(2);
        let (t2, _) = collect_stream_text_and_error(
            &client,
            conv_request(
                "gpt-5.4",
                vec![
                    ConversationItem::user("turn 1"),
                    ConversationItem::assistant("reply-1"),
                    ConversationItem::user("turn 2"),
                ],
            ),
            &session,
            &mut b2,
        )
        .await
        .expect("turn 2");
        assert_eq!(t2, "reply-2");

        server.await.expect("server join");
        let frames = frames_received.lock().await;
        assert_eq!(frames.len(), 2);
        assert!(
            frames[1].get("previous_response_id").is_none(),
            "Turn 2 over a fresh connection after idle close must send ws_full, got: {}",
            frames[1]
        );
        assert_eq!(
            frames[1]
                .get("input")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(3)
        );
    }

    #[tokio::test]
    async fn tool_wait_idle_socket_sends_pings_and_closes_at_tool_wait_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let pings_seen = Arc::new(AtomicUsize::new(0));
        let pings_srv = Arc::clone(&pings_seen);

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(socket).await.expect("ws");
            if let Some(Ok(Message::Text(_))) = ws.next().await {
                // Emit a response.completed carrying a `function_call` item so
                // `commit_completed_turn` parks with `awaiting_tool_output = true`.
                let completed = serde_json::json!({
                    "type": "response.completed",
                    "sequence_number": 1,
                    "response": {
                        "id": "resp_tool_1",
                        "object": "response",
                        "created_at": 1_700_000_000,
                        "status": "completed",
                        "model": "gpt-5.4",
                        "output": [{
                            "type": "function_call",
                            "id": "fc_1",
                            "call_id": "call_1",
                            "name": "read_file",
                            "arguments": "{\"path\":\"a.rs\"}",
                            "status": "completed"
                        }]
                    }
                })
                .to_string();
                ws.send(Message::Text(Utf8Bytes::from(completed)))
                    .await
                    .expect("send completed");
            }
            while let Some(msg) = ws.next().await {
                match msg {
                    Ok(Message::Ping(p)) => {
                        pings_srv.fetch_add(1, Ordering::SeqCst);
                        let _ = ws.send(Message::Pong(p)).await;
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                idle_close_ms: 20,
                tool_wait_idle_close_ms: 110,
                ping_interval_ms: 25,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();
        let mut budget = WsTurnBudget::new(2);
        let mut d_anchor = None;
        let output_observed = Arc::new(AtomicBool::new(false));
        let (mut raw, _meta, _doom) = client
            .conversation_stream_responses_with_ws(
                conv_request("gpt-5.4", vec![ConversationItem::user("run tool")]),
                &mut d_anchor,
                Some(&session),
                Some(&mut budget),
                output_observed,
                CancellationToken::new(),
                Duration::from_secs(5),
            )
            .await
            .expect("turn 1 stream");
        while raw.next().await.is_some() {}

        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("tool-wait socket must close at tool_wait_idle_close_ms")
            .expect("server join");
        assert!(
            pings_seen.load(Ordering::SeqCst) >= 2,
            "expected keepalive pings while awaiting tool output, got {}",
            pings_seen.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn multiturn_strict_reasoning_and_function_call_replay_sends_incremental_delta() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let frames_received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let frames_srv = Arc::clone(&frames_received);

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(socket).await.expect("ws");

            // Turn 1: emit reasoning (with non-empty content + summary + encrypted_content),
            // function_call (with explicit null namespace/caller), and assistant message
            // (with explicit null phase).
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                frames_srv
                    .lock()
                    .await
                    .push(serde_json::from_str(txt.as_str()).expect("json 1"));
                let completed = serde_json::json!({
                    "type": "response.completed",
                    "sequence_number": 1,
                    "response": {
                        "id": "resp_reason_1",
                        "object": "response",
                        "created_at": 1_700_000_000,
                        "status": "completed",
                        "model": "gpt-5.4",
                        "output": [
                            {
                                "type": "reasoning",
                                "id": "rs_srv_1",
                                "status": "completed",
                                "summary": [{"type": "summary_text", "text": "plan"}],
                                "content": [{"type": "reasoning_text", "text": "internal thought"}],
                                "encrypted_content": "gAAA_opaque_cipher"
                            },
                            {
                                "type": "message",
                                "id": "msg_srv_1",
                                "status": "completed",
                                "role": "assistant",
                                "phase": null,
                                "content": [{"type": "output_text", "text": "checking", "annotations": []}]
                            },
                            {
                                "type": "function_call",
                                "id": "fc_srv_1",
                                "status": "completed",
                                "call_id": "call_abc",
                                "name": "read_file",
                                "arguments": "{\"path\":\"src/lib.rs\"}",
                                "namespace": null,
                                "caller": null
                            }
                        ]
                    }
                })
                .to_string();
                ws.send(Message::Text(Utf8Bytes::from(completed)))
                    .await
                    .expect("send 1");
            }

            // Turn 2: must chain incrementally off resp_reason_1 with ONLY function_call_output.
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                frames_srv
                    .lock()
                    .await
                    .push(serde_json::from_str(txt.as_str()).expect("json 2"));
                ws.send(Message::Text(Utf8Bytes::from(completed_event_json(
                    "resp_reason_2",
                    "done",
                ))))
                .await
                .expect("send 2");
            }
        });

        let cfg = SamplerConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: Some("sk-test".to_owned()),
            model: "gpt-5.4".to_owned(),
            api_backend: ApiBackend::Responses,
            auth_scheme: AuthScheme::Bearer,
            strict_responses_input: true,
            ws_config: ResponsesWsConfig {
                enabled: true,
                ..Default::default()
            },
            context_window: 128_000,
            ..Default::default()
        };
        let client = SamplingClient::new(cfg).expect("client");
        let session = WsResponsesSession::for_loopback_test();

        let mut b1 = WsTurnBudget::new(2);
        let mut d_anchor = None;
        let turn1_req = conv_request("gpt-5.4", vec![ConversationItem::user("inspect lib")]);
        let affinity = client.replay_affinity(&turn1_req);
        let (raw1, meta1, doom1) = client
            .conversation_stream_responses_with_ws(
                turn1_req,
                &mut d_anchor,
                Some(&session),
                Some(&mut b1),
                Arc::new(AtomicBool::new(false)),
                CancellationToken::new(),
                Duration::from_secs(5),
            )
            .await
            .expect("turn 1");
        let l2 = stream_responses_tracked(
            raw1,
            meta1,
            RequestId::from("ws-strict-turn1"),
            Duration::from_secs(5),
            doom1,
            Arc::new(AtomicBool::new(false)),
            crate::doom_loop_recovery::FailedResponseCapture::default(),
        );
        tokio::pin!(l2);
        let mut turn1_items = Vec::new();
        while let Some(ev) = l2.next().await {
            if let crate::events::SamplingEvent::Completed { mut response, .. } = ev {
                xai_grok_sampling_types::HistoryProjector::stamp(
                    &mut response.items,
                    &affinity,
                    0,
                    &xai_grok_sampling_types::ReplayOverlay::default(),
                );
                turn1_items = response.items;
            }
        }
        assert!(
            !turn1_items.is_empty(),
            "Turn 1 must yield decoded reasoning + assistant + tool_call items"
        );

        let mut turn2_items = vec![ConversationItem::user("inspect lib")];
        turn2_items.extend(turn1_items);
        turn2_items.push(ConversationItem::tool_result("call_abc", "pub fn ok() {}"));
        let turn2_req = conv_request("gpt-5.4", turn2_items);

        let mut b2 = WsTurnBudget::new(2);
        let (t2, _) = collect_stream_text_and_error(&client, turn2_req, &session, &mut b2)
            .await
            .expect("turn 2");
        assert_eq!(t2, "done");

        server.await.expect("server join");
        let frames = frames_received.lock().await;
        assert_eq!(frames.len(), 2);
        assert_eq!(
            frames[1].get("previous_response_id").and_then(Value::as_str),
            Some("resp_reason_1"),
            "Turn 2 must send incremental delta after strict reasoning + function_call replay, got: {}",
            frames[1]
        );
        let suffix = frames[1]
            .get("input")
            .and_then(Value::as_array)
            .expect("suffix array");
        assert_eq!(suffix.len(), 1);
        assert_eq!(
            suffix[0].get("type").and_then(Value::as_str),
            Some("function_call_output")
        );
        assert_eq!(
            suffix[0].get("call_id").and_then(Value::as_str),
            Some("call_abc")
        );
    }

    #[tokio::test]
    async fn preamble_response_incomplete_and_errorless_response_failed_terminate_promptly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = tokio::spawn(async move {
            // Conn 1: response.incomplete as first event (no prior delta), keeping socket open.
            let (s1, _) = listener.accept().await.expect("accept 1");
            let mut ws1 = tokio_tungstenite::accept_async(s1).await.expect("ws1");
            if let Some(Ok(Message::Text(_))) = ws1.next().await {
                let incomplete = serde_json::json!({
                    "type": "response.incomplete",
                    "sequence_number": 1,
                    "response": {
                        "id": "resp_inc_1",
                        "object": "response",
                        "created_at": 1_700_000_000,
                        "status": "incomplete",
                        "model": "gpt-5.4",
                        "incomplete_details": {"reason": "max_output_tokens"},
                        "output": []
                    }
                })
                .to_string();
                ws1.send(Message::Text(Utf8Bytes::from(incomplete)))
                    .await
                    .expect("send incomplete");
                // Keep socket open briefly to verify client closes rather than hanging.
                let _ = tokio::time::timeout(Duration::from_millis(500), ws1.next()).await;
            }

            // Conn 2: response.failed with null error object.
            let (s2, _) = listener.accept().await.expect("accept 2");
            let mut ws2 = tokio_tungstenite::accept_async(s2).await.expect("ws2");
            if let Some(Ok(Message::Text(_))) = ws2.next().await {
                let failed = serde_json::json!({
                    "type": "response.failed",
                    "sequence_number": 1,
                    "response": {
                        "id": "resp_fail_1",
                        "status": "failed",
                        "error": null
                    }
                })
                .to_string();
                ws2.send(Message::Text(Utf8Bytes::from(failed)))
                    .await
                    .expect("send failed");
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();

        let mut b1 = WsTurnBudget::new(2);
        let mut d_anchor = None;
        let (raw1, _, _) = tokio::time::timeout(
            Duration::from_secs(2),
            client.conversation_stream_responses_with_ws(
                conv_request("gpt-5.4", vec![ConversationItem::user("incomplete")]),
                &mut d_anchor,
                Some(&session),
                Some(&mut b1),
                Arc::new(AtomicBool::new(false)),
                CancellationToken::new(),
                Duration::from_secs(5),
            ),
        )
        .await
        .expect("incomplete must not hang")
        .expect("incomplete stream");
        let items: Vec<_> = tokio::time::timeout(Duration::from_secs(2), raw1.collect())
            .await
            .expect("incomplete stream must terminate without hanging");
        assert_eq!(items.len(), 1);
        assert!(session.last_response_id().await.is_none());

        let mut b2 = WsTurnBudget::new(2);
        let res2 = tokio::time::timeout(
            Duration::from_secs(2),
            client.conversation_stream_responses_with_ws(
                conv_request("gpt-5.4", vec![ConversationItem::user("failed")]),
                &mut d_anchor,
                Some(&session),
                Some(&mut b2),
                Arc::new(AtomicBool::new(false)),
                CancellationToken::new(),
                Duration::from_secs(5),
            ),
        )
        .await
        .expect("errorless response.failed must not hang");
        assert!(res2.is_err(), "response.failed with null error must fail cleanly");

        server.await.expect("server join");
    }

    #[tokio::test]
    async fn openai_proxy_ws_headers_preserve_codex_child_and_direct_openai_strips_them() {
        let proxy_url = xai_grok_shell_base::env::PROD_CLI_CHAT_PROXY_BASE_URL;
        let child = crate::config::CodexChild {
            parent_thread_id: "parent-thread-1".to_owned(),
            window_id: "window-1".to_owned(),
        };
        let mut wire = WireCapabilities::default();
        wire.multi_agent.supports_subagent_headers = true;

        let proxy_route = ProviderConfig::resolve(
            &ProviderSelection::default(),
            proxy_url,
            Some(ModelFamily::Codex),
            AuthMethod::SessionToken,
            AuthScheme::Bearer,
        );
        let proxy_client = SamplingClient::new(SamplerConfig {
            base_url: proxy_url.to_owned(),
            api_key: Some("sess-tok".to_owned()),
            model: "gpt-5.4".to_owned(),
            api_backend: ApiBackend::Responses,
            auth_scheme: AuthScheme::Bearer,
            codex_child: Some(child.clone()),
            route: Some(Arc::new(ModelBinding {
                provider: proxy_route,
                helper_scope: None,
                wire_capabilities: wire.clone(),
                model_family: Some(ModelFamily::Codex),
                compression: None,
                strict_responses_input: false,
                normalize_content_types: false,
            })),
            ws_config: ResponsesWsConfig {
                enabled: true,
                ..Default::default()
            },
            context_window: 128_000,
            ..Default::default()
        })
        .expect("proxy client");

        let grok_headers = GrokRequestHeaders {
            conv_id: "conv-1",
            req_id: "req-1",
            model_id: "gpt-5.4",
            session_id: "sess-1",
            turn_idx: None,
            transient_retry: None,
            agent_id: "agent-1",
            deployment_id: None,
            user_id: None,
        };
        let (proxy_ws_headers, _) = proxy_client
            .prepare_ws_handshake_headers(
                &grok_headers,
                "wss://example.proxy/v1/responses",
                "gpt-5.4",
            )
            .await
            .expect("proxy ws headers");
        assert_eq!(
            proxy_ws_headers
                .get("x-openai-subagent")
                .and_then(|v| v.to_str().ok()),
            Some("collab_spawn"),
            "OpenAiProxy WS handshake must preserve x-openai-subagent: collab_spawn after filter_headers"
        );
        assert!(proxy_ws_headers.get("openai-beta").is_none());
        let mut proxy_frame = serde_json::json!({"type": "response.create", "input": []});
        proxy_client.attach_ws_subagent_client_metadata(&mut proxy_frame);
        assert_eq!(
            proxy_frame.pointer("/client_metadata/x-openai-subagent").and_then(Value::as_str),
            Some("collab_spawn")
        );
        assert_eq!(
            proxy_frame.pointer("/client_metadata/parent_thread_id").and_then(Value::as_str),
            Some("parent-thread-1")
        );
        assert_eq!(
            proxy_ws_headers
                .get("x-codex-parent-thread-id")
                .and_then(|v| v.to_str().ok()),
            Some("parent-thread-1")
        );
        assert_eq!(
            proxy_ws_headers
                .get("x-codex-window-id")
                .and_then(|v| v.to_str().ok()),
            Some("window-1")
        );
        assert!(proxy_ws_headers.get("x-codex-turn-metadata").is_some());

        let direct_route = ProviderConfig::resolve(
            &ProviderSelection::default(),
            "https://api.openai.com/v1",
            Some(ModelFamily::OpenAi),
            AuthMethod::ApiKey,
            AuthScheme::Bearer,
        );
        let direct_client = SamplingClient::new(SamplerConfig {
            base_url: "https://api.openai.com/v1".to_owned(),
            api_key: Some("sk-direct".to_owned()),
            model: "gpt-5.4".to_owned(),
            api_backend: ApiBackend::Responses,
            auth_scheme: AuthScheme::Bearer,
            codex_child: Some(child),
            route: Some(Arc::new(ModelBinding {
                provider: direct_route,
                helper_scope: None,
                wire_capabilities: wire,
                model_family: Some(ModelFamily::OpenAi),
                compression: None,
                strict_responses_input: false,
                normalize_content_types: false,
            })),
            ws_config: ResponsesWsConfig {
                enabled: true,
                ..Default::default()
            },
            context_window: 128_000,
            ..Default::default()
        })
        .expect("direct client");
        let (direct_ws_headers, _) = direct_client
            .prepare_ws_handshake_headers(
                &grok_headers,
                "wss://api.openai.com/v1/responses",
                "gpt-5.4",
            )
            .await
            .expect("direct ws headers");
        assert_eq!(
            direct_ws_headers
                .get("x-openai-subagent")
                .and_then(|v| v.to_str().ok()),
            Some("collab_spawn"),
            "OpenAiPublicApi WS handshake stamps x-openai-subagent: collab_spawn when supported"
        );
        assert!(direct_ws_headers.get("x-codex-parent-thread-id").is_none());
        assert!(direct_ws_headers.get("x-grok-session-id").is_none());
        assert!(direct_ws_headers.get("openai-beta").is_none());
        let mut direct_frame = serde_json::json!({"type": "response.create", "input": []});
        direct_client.attach_ws_subagent_client_metadata(&mut direct_frame);
        assert_eq!(
            direct_frame.pointer("/client_metadata/x-openai-subagent").and_then(Value::as_str),
            Some("collab_spawn")
        );
        assert!(direct_frame.pointer("/client_metadata/parent_thread_id").is_none());
    }

    #[tokio::test]
    async fn shared_actor_fallback_latch_propagates_disabled_for_session_across_concurrent_sessions() {
        let shared = WsResponsesSession::new_shared_fallback();
        let primary = WsResponsesSession::for_loopback_test_with_fallback(Arc::clone(&shared));
        let concurrent = WsResponsesSession::for_loopback_test_with_fallback(shared);

        assert!(primary.is_active().await);
        assert!(concurrent.is_active().await);

        // Concurrent request hits HTTP 426 and latches DisabledForSession.
        concurrent
            .disable_for_session("http_426_upgrade_required")
            .await;

        // Primary session (even if joined first) immediately sees DisabledForSession.
        assert!(!primary.is_active().await);
        assert_eq!(
            primary.fallback_state().await,
            WsFallbackState::DisabledForSession {
                reason: "http_426_upgrade_required".to_owned()
            }
        );
    }

    #[test]
    fn ws_error_classification_matches_http_sse_for_context_overflow_invalid_image_replay_and_transient_retries()
    {
        use crate::retry::{RetryDecision, classify_error};

        let parse_and_convert = |payload: Value, body: Option<&Value>| -> SamplingError {
            let text = payload.to_string();
            let parsed = parse_ws_error_payload(&payload).expect("ws error payload");
            ws_error_to_sampling_error(&parsed, &text, body)
        };

        // Token-tier context overflows: classified as ContextOverflow + fast-fail for caller compaction.
        for code in ["context_length_exceeded", "exceed_context_size_error"] {
            let token_overflow = parse_and_convert(
                serde_json::json!({
                    "type": "error",
                    "status": 400,
                    "error": {
                        "code": code,
                        "message": "Your input exceeds the context window of this model."
                    }
                }),
                None,
            );
            assert!(
                token_overflow.is_context_length_error(),
                "{code} must classify as context length error"
            );
            assert_eq!(token_overflow.should_retry_header(), None);
            assert!(matches!(
                classify_error(&token_overflow, 0, 3, 2),
                RetryDecision::Fatal(_)
            ));
        }

        // Byte-size overflows: classified as ContextOverflow + RetryWithImageStrip.
        for code in ["request_too_large", "payload_too_large"] {
            let byte_overflow = parse_and_convert(
                serde_json::json!({
                    "type": "error",
                    "status": 400,
                    "error": {
                        "code": code,
                        "message": "Request body exceeds byte limit."
                    }
                }),
                None,
            );
            assert!(
                byte_overflow.is_context_length_error(),
                "{code} must classify as context length error"
            );
            assert!(
                byte_overflow.is_byte_size_overflow_coded(),
                "{code} must classify as byte-size overflow"
            );
            assert!(
                matches!(
                    classify_error(&byte_overflow, 0, 3, 2),
                    RetryDecision::RetryWithImageStrip
                ),
                "{code} must trigger image-strip retry"
            );
        }

        // Invalid image: ApiErrorCode::InvalidImage + RetryWithImageStrip.
        let invalid_image = parse_and_convert(
            serde_json::json!({
                "type": "error",
                "status": 400,
                "error": {
                    "code": xai_grok_sampling_types::INVALID_IMAGE_ERROR_CODE,
                    "message": "Could not download image."
                }
            }),
            None,
        );
        assert!(invalid_image.is_image_processing_error());
        assert!(matches!(
            classify_error(&invalid_image, 0, 3, 2),
            RetryDecision::RetryWithImageStrip
        ));

        // Policy refusal: classified as policy refusal + Fatal.
        let refusal_err = parse_and_convert(
            serde_json::json!({
                "type": "error",
                "status": 400,
                "error": {
                    "code": "content_policy_violation",
                    "message": "Request violated safety policy."
                }
            }),
            None,
        );
        assert!(refusal_err.is_policy_refusal());
        assert!(matches!(
            classify_error(&refusal_err, 0, 3, 2),
            RetryDecision::Fatal(_)
        ));

        // Surgical replay rejection: preserves ReplayRejected with block hash and no should_retry=false veto.
        let sent_body = serde_json::json!({
            "type": "response.create",
            "input": [{
                "type": "reasoning",
                "encrypted_content": "opaque-cipher-block-1"
            }]
        });
        let replay_err = parse_and_convert(
            serde_json::json!({
                "type": "error",
                "status": 400,
                "error": {
                    "code": "invalid_encrypted_content",
                    "param": "input[0].encrypted_content",
                    "message": "Invalid encrypted content."
                }
            }),
            Some(&sent_body),
        );
        assert_eq!(replay_err.should_retry_header(), None);
        assert!(matches!(
            replay_err,
            SamplingError::Api {
                error_code: Some(ApiErrorCode::ReplayRejected {
                    block_hash: Some(_),
                    ..
                }),
                ..
            }
        ));

        // Transient 429 (explicit status and status-omitted wire code): RetryWithBackoff(is_rate_limited: true).
        for rate_limit_payload in [
            serde_json::json!({
                "type": "error",
                "status": 429,
                "error": {
                    "code": "rate_limit_exceeded",
                    "message": "Rate limit exceeded."
                }
            }),
            serde_json::json!({
                "type": "error",
                "error": {
                    "code": "rate_limit_exceeded",
                    "message": "Rate limit exceeded."
                }
            }),
        ] {
            let err = parse_and_convert(rate_limit_payload, None);
            assert!(err.is_rate_limited());
            assert!(matches!(
                classify_error(&err, 0, 3, 2),
                RetryDecision::RetryWithBackoff {
                    is_rate_limited: true,
                    ..
                }
            ));
        }

        // Transient 5xx (explicit status and status-omitted wire code): RetryWithClientRebuild.
        for server_payload in [
            serde_json::json!({
                "type": "error",
                "status": 500,
                "error": {
                    "code": "server_error",
                    "message": "Internal upstream failure."
                }
            }),
            serde_json::json!({
                "type": "error",
                "status": 503,
                "error": {
                    "code": "service_unavailable_error",
                    "message": "Temporarily unavailable."
                }
            }),
            serde_json::json!({
                "type": "error",
                "error": {
                    "code": "server_error",
                    "message": "Internal upstream failure."
                }
            }),
            serde_json::json!({
                "type": "error",
                "status": "failed",
                "error": {
                    "status": 503,
                    "message": "Nested numeric status survives non-numeric outer status."
                }
            }),
            serde_json::json!({
                "type": "error",
                "error": {
                    "code": "transient",
                    "message": "Transient upstream error."
                }
            }),
        ] {
            let err = parse_and_convert(server_payload, None);
            assert!(err.is_retryable());
            assert!(matches!(
                classify_error(&err, 0, 3, 2),
                RetryDecision::RetryWithClientRebuild { .. }
            ));
        }

        // gRPC string status ("RESOURCE_EXHAUSTED") without numeric status infers 429 rate limit.
        let grpc_rate_limit = parse_and_convert(
            serde_json::json!({
                "type": "error",
                "error": {
                    "status": "RESOURCE_EXHAUSTED",
                    "message": "Quota exceeded."
                }
            }),
            None,
        );
        assert!(grpc_rate_limit.is_rate_limited());
        assert!(matches!(
            classify_error(&grpc_rate_limit, 0, 3, 2),
            RetryDecision::RetryWithBackoff {
                is_rate_limited: true,
                ..
            }
        ));

        // Invalid wire numeric status (0) must not degrade into retryable 502 Bad Gateway.
        let invalid_status_err = parse_and_convert(
            serde_json::json!({
                "type": "error",
                "status": 0,
                "error": {
                    "code": "invalid_request",
                    "message": "Malformed request."
                }
            }),
            None,
        );
        assert!(!invalid_status_err.is_retryable());
        assert!(matches!(
            classify_error(&invalid_status_err, 0, 3, 2),
            RetryDecision::Fatal(_)
        ));

        // Policy refusal in error.type takes precedence over a generic non-policy error.code
        // (matching xai_grok_sampling_types::parse_error_code).
        let policy_type_over_code = parse_and_convert(
            serde_json::json!({
                "type": "error",
                "status": 400,
                "error": {
                    "type": "content_filter",
                    "code": "bad_request",
                    "message": "Blocked by safety filter."
                }
            }),
            None,
        );
        assert!(policy_type_over_code.is_policy_refusal());
        assert!(matches!(
            classify_error(&policy_type_over_code, 0, 3, 2),
            RetryDecision::Fatal(_)
        ));

        // Surgical replay rejection nested under response.failed -> response.error must still
        // classify as ApiErrorCode::ReplayRejected with block_hash from last_sent_frame.
        let sent_body_failed = serde_json::json!({
            "type": "response.create",
            "input": [{
                "type": "reasoning",
                "id": "rs_nested_1",
                "encrypted_content": "opaque-nested-ciphertext"
            }]
        });
        let failed_replay = parse_and_convert(
            serde_json::json!({
                "type": "response.failed",
                "response": {
                    "id": "resp_nested_replay",
                    "status": "failed",
                    "error": {
                        "code": "invalid_encrypted_content",
                        "param": "input[0].encrypted_content",
                        "item_id": "rs_nested_1",
                        "message": "Invalid encrypted content."
                    }
                }
            }),
            Some(&sent_body_failed),
        );
        assert!(
            matches!(
                failed_replay,
                SamplingError::Api {
                    error_code: Some(ApiErrorCode::ReplayRejected {
                        block_hash: Some(_),
                        ref code,
                        ref item_id,
                        ref param,
                    }),
                    should_retry: None,
                    ..
                } if code == "invalid_encrypted_content"
                    && item_id.as_deref() == Some("rs_nested_1")
                    && param.as_deref() == Some("input[0].encrypted_content")
            ),
            "response.failed nested response.error must preserve ReplayRejected + block_hash, got: {failed_replay:?}"
        );
    }

    #[tokio::test]
    async fn ws_wire_error_frames_preserve_context_overflow_invalid_image_and_transient_retry_classification()
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let payloads = vec![
            serde_json::json!({
                "type": "error",
                "status": 400,
                "error": { "code": "request_too_large", "message": "Body exceeds limit" }
            }),
            serde_json::json!({
                "type": "error",
                "status": 400,
                "error": { "code": xai_grok_sampling_types::INVALID_IMAGE_ERROR_CODE, "message": "Bad image" }
            }),
            serde_json::json!({
                "type": "error",
                "status": 429,
                "error": { "code": "rate_limit_exceeded", "message": "Too many requests" }
            }),
            serde_json::json!({
                "type": "error",
                "status": 500,
                "error": { "code": "server_error", "message": "Upstream error" }
            }),
        ];

        let server = tokio::spawn(async move {
            for payload in payloads {
                let (stream, _) = listener.accept().await.expect("accept");
                let mut ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
                if let Some(Ok(Message::Text(_))) = ws.next().await {
                    ws.send(Message::Text(Utf8Bytes::from(payload.to_string())))
                        .await
                        .expect("send error frame");
                }
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();

        let mut errs = Vec::new();
        for idx in 0..4 {
            let mut d_anchor = None;
            let mut budget = WsTurnBudget::new(2);
            let res = client
                .conversation_stream_responses_with_ws(
                    conv_request("gpt-5.4", vec![ConversationItem::user(format!("case-{idx}"))]),
                    &mut d_anchor,
                    Some(&session),
                    Some(&mut budget),
                    Arc::new(AtomicBool::new(false)),
                    CancellationToken::new(),
                    Duration::from_secs(5),
                )
                .await;
            let err = match res {
                Err(e) => e,
                Ok(_) => panic!("case {idx} must return SamplingError"),
            };
            assert_eq!(err.should_retry_header(), None);
            errs.push(err);
        }

        assert!(errs[0].is_context_length_error() && errs[0].is_byte_size_overflow_coded());
        assert!(errs[1].is_image_processing_error());
        assert!(errs[2].is_rate_limited());
        assert!(errs[3].is_retryable());

        server.await.expect("server join");
    }

    #[tokio::test]
    async fn ws_response_failed_policy_refusal_produces_content_filter_stop_reason_in_preamble_and_post_output()
    {
        use crate::doom_loop_recovery::FailedResponseCapture;
        use crate::events::SamplingEvent;
        use xai_grok_sampling_types::StopReason;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let refusal_failed_json = |id: &str| {
            serde_json::json!({
                "type": "response.failed",
                "sequence_number": 2,
                "response": {
                    "id": id,
                    "object": "response",
                    "created_at": 1_700_000_000,
                    "status": "failed",
                    "model": "gpt-5.4",
                    "error": {
                        "code": "server_error",
                        "message": "Refused by safety policy"
                    },
                    "output": [{
                        "type": "message",
                        "id": "msg_refusal_1",
                        "status": "completed",
                        "role": "assistant",
                        "content": [{
                            "type": "refusal",
                            "refusal": "I cannot assist with that request."
                        }]
                    }]
                }
            })
            .to_string()
        };

        let server = tokio::spawn(async move {
            // Conn 1: Preamble refusal response.failed (before any text delta).
            let (s1, _) = listener.accept().await.expect("accept 1");
            let mut ws1 = tokio_tungstenite::accept_async(s1).await.expect("ws1");
            if let Some(Ok(Message::Text(_))) = ws1.next().await {
                ws1.send(Message::Text(Utf8Bytes::from(refusal_failed_json(
                    "resp_refusal_pre",
                ))))
                .await
                .expect("send preamble refusal");
            }

            // Conn 2: Post-output refusal response.failed (after partial text delta).
            let (s2, _) = listener.accept().await.expect("accept 2");
            let mut ws2 = tokio_tungstenite::accept_async(s2).await.expect("ws2");
            if let Some(Ok(Message::Text(_))) = ws2.next().await {
                ws2.send(Message::Text(Utf8Bytes::from(text_delta_event_json(
                    "msg_partial",
                    "partial ",
                ))))
                    .await
                    .expect("send delta");
                ws2.send(Message::Text(Utf8Bytes::from(refusal_failed_json(
                    "resp_refusal_post",
                ))))
                .await
                .expect("send post-output refusal");
            }

            // Conn 3: Non-refusal transient server_error response.failed.
            let (s3, _) = listener.accept().await.expect("accept 3");
            let mut ws3 = tokio_tungstenite::accept_async(s3).await.expect("ws3");
            if let Some(Ok(Message::Text(_))) = ws3.next().await {
                let server_failed = serde_json::json!({
                    "type": "response.failed",
                    "sequence_number": 1,
                    "response": {
                        "id": "resp_err_1",
                        "object": "response",
                        "created_at": 1_700_000_000,
                        "status": "failed",
                        "model": "gpt-5.4",
                        "error": {
                            "code": "server_error",
                            "message": "transient upstream crash"
                        },
                        "output": []
                    }
                })
                .to_string();
                ws3.send(Message::Text(Utf8Bytes::from(server_failed)))
                    .await
                    .expect("send server failed");
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();

        for prompt in ["refuse-pre", "refuse-post"] {
            let mut d_anchor = None;
            let mut budget = WsTurnBudget::new(2);
            let obs = Arc::new(AtomicBool::new(false));
            let (raw, meta, dl) = client
                .conversation_stream_responses_with_ws(
                    conv_request("gpt-5.4", vec![ConversationItem::user(prompt)]),
                    &mut d_anchor,
                    Some(&session),
                    Some(&mut budget),
                    Arc::clone(&obs),
                    CancellationToken::new(),
                    Duration::from_secs(5),
                )
                .await
                .expect("refusal response.failed must stream through decoder");
            let events: Vec<SamplingEvent> = stream_responses_tracked(
                raw,
                meta,
                RequestId::random(),
                Duration::from_secs(5),
                dl,
                obs,
                FailedResponseCapture::armed(),
            )
            .collect()
            .await;
            assert!(
                matches!(
                    events.last(),
                    Some(SamplingEvent::Completed { response, .. })
                        if response.stop_reason == Some(StopReason::ContentFilter)
                ),
                "WS response.failed refusal ({prompt}) must yield StopReason::ContentFilter, got: {events:?}"
            );
        }

        // Conn 3: non-refusal response.failed yields retryable Failed event matching HTTP SSE.
        let mut d_anchor = None;
        let mut budget = WsTurnBudget::new(2);
        let obs = Arc::new(AtomicBool::new(false));
        let (raw3, meta3, dl3) = client
            .conversation_stream_responses_with_ws(
                conv_request("gpt-5.4", vec![ConversationItem::user("server-fail")]),
                &mut d_anchor,
                Some(&session),
                Some(&mut budget),
                Arc::clone(&obs),
                CancellationToken::new(),
                Duration::from_secs(5),
            )
            .await
            .expect("server_error response.failed streams through decoder");
        let events3: Vec<SamplingEvent> = stream_responses_tracked(
            raw3,
            meta3,
            RequestId::random(),
            Duration::from_secs(5),
            dl3,
            obs,
            FailedResponseCapture::armed(),
        )
        .collect()
        .await;
        match events3.last() {
            Some(SamplingEvent::Failed { error, .. }) => {
                assert!(error.is_retryable);
                assert_eq!(
                    error.error_code,
                    Some(ApiErrorCode::Other("server_error".to_owned()))
                );
            }
            other => panic!("expected retryable Failed event, got: {other:?}"),
        }

        server.await.expect("server join");
    }

    #[test]
    fn derive_responses_ws_url_rejects_userinfo_query_and_fragment_on_proxy_route() {
        let clean = derive_responses_ws_url(
            "https://proxy.example.test/v1",
            "https://proxy.example.test/v1/responses",
            RouteProfile::OpenAiProxy,
            false,
        )
        .expect("clean proxy https URL derives wss");
        assert_eq!(clean, "wss://proxy.example.test/v1/responses");

        for tainted in [
            "https://user:pass@proxy.example.test/v1/responses",
            "https://user@proxy.example.test/v1/responses",
            "https://proxy.example.test:8443/v1/responses",
            "https://proxy.example.test/v1/responses?override=1",
            "https://proxy.example.test/v1/responses#frag",
        ] {
            let err = derive_responses_ws_url(
                "https://proxy.example.test/v1",
                tainted,
                RouteProfile::OpenAiProxy,
                false,
            )
            .expect_err("tainted proxy URL must be rejected");
            assert!(
                matches!(err, SamplingError::InvalidConfiguration(_)),
                "expected InvalidConfiguration for {tainted}, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn exhausted_ws_budget_after_pre_output_fallback_routes_retry_to_http_sse() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let http_attempts = Arc::new(AtomicUsize::new(0));
        let http_attempts_srv = Arc::clone(&http_attempts);

        let server = tokio::spawn(async move {
            // Conn 1: WS connection accepts warmup (1/2) and Turn 1 live create (2/2), then drops before output.
            let (s1, _) = listener.accept().await.expect("accept ws");
            let mut ws = tokio_tungstenite::accept_async(s1).await.expect("ws");
            if let Some(Ok(Message::Text(_))) = ws.next().await {
                ws.send(Message::Text(Utf8Bytes::from(completed_empty_warmup_json(
                    "resp_warm_retry",
                ))))
                .await
                .expect("send warmup");
            }
            if let Some(Ok(Message::Text(_))) = ws.next().await {
                // Drop cleanly before emitting any model output.
                let _ = ws.close(None).await;
            }
            drop(ws);

            // Conn 2: First HTTP SSE fallback returns 503.
            // Conn 3: Retried HTTP SSE attempt (with exhausted WS budget 2/2) returns 200 SSE.
            for attempt in 1..=2usize {
                let (mut stream, _) = listener.accept().await.expect("accept http");
                let mut buf = vec![0u8; 8192];
                let _ = stream.read(&mut buf).await;
                http_attempts_srv.fetch_add(1, Ordering::SeqCst);
                if attempt == 1 {
                    let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 48\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"upstream 503\",\"type\":\"err\"}}";
                    stream.write_all(resp.as_bytes()).await.expect("write 503");
                } else {
                    let resp = sse_response_bytes("resp_http_retry_ok", "recovered over http");
                    stream.write_all(resp.as_bytes()).await.expect("write 200");
                }
            }
        });

        let client = make_loopback_client(
            &format!("http://{addr}/v1"),
            "sk-test",
            ResponsesWsConfig {
                enabled: true,
                prewarm_enabled: true,
                max_ws_creates_per_turn: 2,
                max_transport_failures: 3,
                ..Default::default()
            },
            Default::default(),
            "gpt-5.4",
        );
        let session = WsResponsesSession::for_loopback_test();
        let mut budget = WsTurnBudget::new(2);
        let mut d_anchor = None;
        let cancel = CancellationToken::new();

        let warm = client
            .prewarm_conversation_responses_ws(
                conv_request("gpt-5.4", vec![ConversationItem::system("sys")]),
                &mut d_anchor,
                &session,
                &mut budget,
                &cancel,
            )
            .await
            .expect("prewarm");
        assert!(matches!(warm, PrewarmWsOutcome::Warmed { .. }));
        assert_eq!(budget.ws_creates_used, 1);

        // Attempt 1: WS consumes create 2/2, drops before output (session still Active: 1 < 3),
        // falls back to HTTP SSE which returns retryable 503.
        let req = conv_request(
            "gpt-5.4",
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
            ],
        );
        let attempt1 = collect_stream_text_and_error(&client, req.clone(), &session, &mut budget)
            .await
            .expect_err("attempt 1 HTTP 503 should return retryable Api error");
        assert!(
            attempt1.1.is_retryable(),
            "expected retryable 503, got: {}",
            attempt1.1
        );
        assert!(session.is_active().await, "WS session should remain active");
        assert_eq!(budget.remaining(), 0, "WS budget is now exhausted (2/2)");

        // Attempt 2: Retrying the same turn with exhausted ws_budget (2/2) and !output_observed
        // must fall back cleanly to HTTP SSE instead of failing with EventStreamError.
        let (text, _obs) = collect_stream_text_and_error(&client, req, &session, &mut budget)
            .await
            .expect("retry with exhausted WS budget must succeed over HTTP SSE");
        assert_eq!(text, "recovered over http");
        assert_eq!(http_attempts.load(Ordering::SeqCst), 2);

        server.await.expect("server join");
    }

    #[tokio::test]
    async fn prepare_ws_handshake_headers_enforces_outbound_header_lint_on_empty_litellm_tags() {
        let proxy_url = xai_grok_shell_base::env::PROD_CLI_CHAT_PROXY_BASE_URL;
        let proxy_route = ProviderConfig::resolve(
            &ProviderSelection::default(),
            proxy_url,
            Some(ModelFamily::Codex),
            AuthMethod::SessionToken,
            AuthScheme::Bearer,
        );
        let mut extra_headers = indexmap::IndexMap::new();
        extra_headers.insert("x-litellm-tags".to_owned(), String::new());
        let proxy_client = SamplingClient::new(SamplerConfig {
            base_url: proxy_url.to_owned(),
            api_key: Some("session-token".to_owned()),
            model: "gpt-5.4".to_owned(),
            api_backend: ApiBackend::Responses,
            auth_scheme: AuthScheme::Bearer,
            extra_headers: extra_headers.clone(),
            route: Some(Arc::new(ModelBinding {
                provider: proxy_route,
                helper_scope: None,
                wire_capabilities: Default::default(),
                model_family: Some(ModelFamily::Codex),
                compression: None,
                strict_responses_input: false,
                normalize_content_types: false,
            })),
            ws_config: ResponsesWsConfig {
                enabled: true,
                ..Default::default()
            },
            context_window: 128_000,
            ..Default::default()
        })
        .expect("proxy client");

        let grok_headers = GrokRequestHeaders {
            conv_id: "conv-1",
            req_id: "req-1",
            model_id: "gpt-5.4",
            session_id: "sess-1",
            turn_idx: None,
            transient_retry: None,
            agent_id: "agent-1",
            deployment_id: None,
            user_id: None,
        };
        let err = proxy_client
            .prepare_ws_handshake_headers(
                &grok_headers,
                "wss://proxy.example.test/v1/responses",
                "gpt-5.4",
            )
            .await
            .expect_err("empty x-litellm-tags on OpenAiProxy WS handshake must fail H-6 lint");
        assert!(
            matches!(
                err,
                SamplingError::RequestValidation(
                    xai_grok_sampling_types::request_validation::RequestValidationError::WirePolicyMismatch {
                        field: "H-6"
                    }
                )
            ),
            "expected H-6 WirePolicyMismatch, got: {err:?}"
        );

        // On direct OpenAiPublicApi, sanitize_ws_handshake_headers strips x-litellm-* before lint.
        let direct_route = ProviderConfig::resolve(
            &ProviderSelection::default(),
            "https://api.openai.com/v1",
            Some(ModelFamily::OpenAi),
            AuthMethod::ApiKey,
            AuthScheme::Bearer,
        );
        let direct_client = SamplingClient::new(SamplerConfig {
            base_url: "https://api.openai.com/v1".to_owned(),
            api_key: Some("sk-direct".to_owned()),
            model: "gpt-5.4".to_owned(),
            api_backend: ApiBackend::Responses,
            auth_scheme: AuthScheme::Bearer,
            extra_headers,
            route: Some(Arc::new(ModelBinding {
                provider: direct_route,
                helper_scope: None,
                wire_capabilities: Default::default(),
                model_family: Some(ModelFamily::OpenAi),
                compression: None,
                strict_responses_input: false,
                normalize_content_types: false,
            })),
            ws_config: ResponsesWsConfig {
                enabled: true,
                ..Default::default()
            },
            context_window: 128_000,
            ..Default::default()
        })
        .expect("direct client");
        let (direct_headers, _) = direct_client
            .prepare_ws_handshake_headers(
                &grok_headers,
                "wss://api.openai.com/v1/responses",
                "gpt-5.4",
            )
            .await
            .expect("direct OpenAI strips x-litellm-tags before lint");
        assert!(direct_headers.get("x-litellm-tags").is_none());
    }

    #[tokio::test]
    async fn run_request_task_ws_refusal_replay_and_exhausted_budget_http_retry() {
        use crate::actor::request_task::run_request_task;
        use crate::config::RetryPolicy;
        use xai_grok_sampling_types::{
            HistoryProjector, ReasoningItemStore, ReplayPlan, StopReason, rs,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen_replay_frames = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let seen_replay_frames_srv = Arc::clone(&seen_replay_frames);

        let server = tokio::spawn(async move {
            // Case 1: Preamble response.failed with incomplete_details.reason = "content_filter".
            {
                let (s, _) = listener.accept().await.expect("accept case 1");
                let mut ws = tokio_tungstenite::accept_async(s).await.expect("ws 1");
                let _ = ws.next().await;
                let frame = serde_json::json!({
                    "type": "response.failed",
                    "sequence_number": 1,
                    "response": {
                        "id": "resp_refusal_incomplete",
                        "object": "response",
                        "created_at": 1_700_000_000,
                        "status": "failed",
                        "model": "gpt-5.4",
                        "incomplete_details": { "reason": "content_filter" },
                        "output": []
                    }
                });
                ws.send(Message::Text(Utf8Bytes::from(frame.to_string())))
                    .await
                    .expect("send case 1");
            }

            // Case 2: Preamble response.failed with unrecognized error.code = "content_policy_violation".
            {
                let (s, _) = listener.accept().await.expect("accept case 2");
                let mut ws = tokio_tungstenite::accept_async(s).await.expect("ws 2");
                let _ = ws.next().await;
                let frame = serde_json::json!({
                    "type": "response.failed",
                    "sequence_number": 1,
                    "response": {
                        "id": "resp_refusal_preamble_code",
                        "object": "response",
                        "created_at": 1_700_000_000,
                        "status": "failed",
                        "model": "gpt-5.4",
                        "output": [],
                        "error": {
                            "code": "content_policy_violation",
                            "message": "Blocked in preamble."
                        }
                    }
                });
                ws.send(Message::Text(Utf8Bytes::from(frame.to_string())))
                    .await
                    .expect("send case 2");
            }

            // Case 3: Post-output response.failed with unrecognized error.code = "content_policy_violation".
            {
                let (s, _) = listener.accept().await.expect("accept case 3");
                let mut ws = tokio_tungstenite::accept_async(s).await.expect("ws 3");
                let _ = ws.next().await;
                ws.send(Message::Text(Utf8Bytes::from(created_event_json("resp_refusal_post"))))
                    .await
                    .expect("send created 3");
                ws.send(Message::Text(Utf8Bytes::from(text_delta_event_json("msg_3", "partial"))))
                    .await
                    .expect("send delta 3");
                let frame = serde_json::json!({
                    "type": "response.failed",
                    "sequence_number": 2,
                    "response": {
                        "id": "resp_refusal_post",
                        "object": "response",
                        "created_at": 1_700_000_000,
                        "status": "failed",
                        "model": "gpt-5.4",
                        "output": [],
                        "error": {
                            "code": "content_policy_violation",
                            "message": "Blocked mid-stream."
                        }
                    }
                });
                ws.send(Message::Text(Utf8Bytes::from(frame.to_string())))
                    .await
                    .expect("send failed 3");
            }

            // Case 4: Preamble response.failed carrying surgical replay rejection -> retry strips ciphertext.
            for attempt in 0..2 {
                let (s, _) = listener.accept().await.expect("accept case 4");
                let mut ws = tokio_tungstenite::accept_async(s).await.expect("ws 4");
                if let Some(Ok(Message::Text(text))) = ws.next().await {
                    seen_replay_frames_srv.lock().await.push(text.to_string());
                }
                if attempt == 0 {
                    let frame = serde_json::json!({
                        "type": "response.failed",
                        "sequence_number": 1,
                        "response": {
                            "id": "resp_replay_fail",
                            "object": "response",
                            "created_at": 1_700_000_000,
                            "status": "failed",
                            "model": "gpt-5.4",
                            "output": [],
                            "error": {
                                "code": "invalid_encrypted_content",
                                "param": "input[1].encrypted_content",
                                "message": "Encrypted reasoning rejected."
                            }
                        }
                    });
                    ws.send(Message::Text(Utf8Bytes::from(frame.to_string())))
                        .await
                        .expect("send replay fail");
                } else {
                    ws.send(Message::Text(Utf8Bytes::from(created_event_json("resp_replay_ok"))))
                        .await
                        .expect("send created 4");
                    ws.send(Message::Text(Utf8Bytes::from(text_delta_event_json("msg_4", "replayed ok"))))
                        .await
                        .expect("send delta 4");
                    ws.send(Message::Text(Utf8Bytes::from(completed_event_json(
                        "resp_replay_ok",
                        "replayed ok",
                    ))))
                    .await
                    .expect("send completed 4");
                }
            }

            // Case 5: max_ws_creates_per_turn = 1 -> WS drops before output -> HTTP 503 ->
            // run_request_task retries with exhausted ws_budget (1/1) and succeeds over HTTP SSE.
            {
                let (s_ws, _) = listener.accept().await.expect("accept case 5 ws");
                let mut ws = tokio_tungstenite::accept_async(s_ws).await.expect("ws 5");
                let _ = ws.next().await;
                let _ = ws.close(None).await;
                drop(ws);

                for http_idx in 1..=2 {
                    let (mut stream, _) = listener.accept().await.expect("accept case 5 http");
                    let mut buf = vec![0u8; 8192];
                    let _ = stream.read(&mut buf).await;
                    if http_idx == 1 {
                        let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 48\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"upstream 503\",\"type\":\"err\"}}";
                        stream.write_all(resp.as_bytes()).await.expect("write 503");
                    } else {
                        let resp = sse_response_bytes("resp_actor_http_ok", "actor recovered via http");
                        stream.write_all(resp.as_bytes()).await.expect("write 200");
                    }
                }
            }
        });

        let make_cfg = |max_creates: u32| SamplerConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: Some("sk-test".to_owned()),
            model: "gpt-5.4".to_owned(),
            api_backend: ApiBackend::Responses,
            auth_scheme: AuthScheme::Bearer,
            max_retries: Some(2),
            strict_responses_input: true,
            ws_config: ResponsesWsConfig {
                enabled: true,
                max_ws_creates_per_turn: max_creates,
                max_transport_failures: 3,
                ..Default::default()
            },
            context_window: 128_000,
            ..Default::default()
        };

        // Cases 1-3: all three refusal shapes must complete with StopReason::ContentFilter.
        for label in ["incomplete-filter", "preamble-policy-code", "post-policy-code"] {
            let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            run_request_task(
                RequestId::random(),
                conv_request("gpt-5.4", vec![ConversationItem::user(label)]),
                make_cfg(2),
                RetryPolicy::default(),
                event_tx,
                CancellationToken::new(),
                Some(done_tx),
                None,
                Some(WsResponsesSession::for_loopback_test()),
            )
            .await;
            let collected = done_rx.await.expect("completion channel");
            let (response, _) = collected
                .result
                .unwrap_or_else(|e| panic!("case {label} must complete as ContentFilter, got err: {e}"));
            assert_eq!(
                response.stop_reason,
                Some(StopReason::ContentFilter),
                "case {label} must produce StopReason::ContentFilter"
            );
        }

        // Case 4: surgical replay recovery on response.failed -> response.error.
        {
            let cfg = make_cfg(2);
            let mut req = conv_request(
                "gpt-5.4",
                vec![
                    ConversationItem::user("first"),
                    ConversationItem::Reasoning(ReasoningItemStore {
                        item: rs::ReasoningItem {
                            id: None,
                            summary: vec![rs::SummaryPart::SummaryText(rs::SummaryTextContent {
                                text: "thought".to_owned(),
                            })],
                            content: None,
                            encrypted_content: Some("ws-opaque-ciphertext-bad".to_owned()),
                            status: None,
                        },
                        mint_tag: None,
                        source_backend: None,
                    }),
                    ConversationItem::assistant("prior"),
                    ConversationItem::user("follow-up"),
                ],
            );
            let route = cfg.replay_affinity(&req);
            HistoryProjector::stamp(&mut req.items, &route, 0, &Default::default());
            let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            run_request_task(
                RequestId::random(),
                req,
                cfg,
                RetryPolicy::default(),
                event_tx,
                CancellationToken::new(),
                Some(done_tx),
                None,
                Some(WsResponsesSession::for_loopback_test()),
            )
            .await;
            let collected = done_rx.await.expect("replay completion");
            let (response, _) = collected.result.expect("surgical replay must recover");
            assert_eq!(response.stop_reason, Some(StopReason::Stop));
            let frames = seen_replay_frames.lock().await;
            assert_eq!(frames.len(), 2);
            assert!(frames[0].contains("ws-opaque-ciphertext-bad"));
            assert!(!frames[1].contains("ws-opaque-ciphertext-bad"));
            assert_eq!(ReplayPlan::capture(&response.items).overlay.committed().len(), 1);
        }

        // Case 5: exhausted ws_budget (1/1) after pre-output WS drop + HTTP 503 retries cleanly over HTTP SSE.
        {
            let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            run_request_task(
                RequestId::random(),
                conv_request("gpt-5.4", vec![ConversationItem::user("retry-http-after-ws-budget")]),
                make_cfg(1),
                RetryPolicy::default(),
                event_tx,
                CancellationToken::new(),
                Some(done_tx),
                None,
                Some(WsResponsesSession::for_loopback_test()),
            )
            .await;
            let collected = done_rx.await.expect("budget fallback completion");
            let (response, _) = collected
                .result
                .expect("exhausted ws_budget retry must recover over HTTP SSE");
            assert_eq!(response.stop_reason, Some(StopReason::Stop));
            let assistant_text: String = response
                .items
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::Assistant(a) => Some(a.content.as_ref()),
                    _ => None,
                })
                .collect();
            assert_eq!(assistant_text, "actor recovered via http");
        }

        server.await.expect("server join");
    }
}
