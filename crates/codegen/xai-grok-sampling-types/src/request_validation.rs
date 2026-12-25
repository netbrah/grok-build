//! Hard local caps + typed non-retryable validation for the Anthropic Messages
//! wire request (REQVALID-1 stage 47a, bead apex-ayl.47).
//!
//! Normative quotes (frozen spec r23, `codex/docs/superpowers/specs/
//! 2026-08-21-anthropic-spawn-runtime-design.md`):
//! - N1 message count (L1863-1865): at most 100,000 entries; rejected with a
//!   field-specific non-retryable error BEFORE counting serialization or body
//!   allocation; the encoded-body cap still applies afterward.
//! - N2 encoded-body cap (L1872-1881): `MAX_ENCODED_MESSAGES_REQUEST_BYTES =
//!   32_000_000`; two-pass encode — counting pass (`checked_add`, no body
//!   buffer), then `try_reserve_exact(count)` + capped second pass whose
//!   length must equal the count; typed failures distinguish counter
//!   overflow, cap exceeded, allocation failure, and pass-length mismatch.
//! - N4 max_tokens range (L1860-1862): standalone encoding accepts the full
//!   `u32` range. [`validate_wire_request`] applies the route bounds at send time.
//!
//! `validate_and_encode_messages_request` runs the gate-ordered checks
//! (N1 count → N2 two-pass body) and returns the encoded
//! carrier whose bytes ARE the wire body (byte-identity pinned by T13).

use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::messages::{MessageRole, MessagesRequest};

#[path = "conversation/validate.rs"]
mod validate;
pub use validate::{MessagesWirePolicy, thinking_active, validate_wire_request};

/// N1 (spec L1863): "The request `messages` array contains at most 100,000
/// entries."
pub const MAX_MESSAGES_REQUEST_ITEMS: usize = 100_000;

/// N2 (spec L1874): "Codex conservatively defines
/// `MAX_ENCODED_MESSAGES_REQUEST_BYTES = 32_000_000`. This is a local
/// request-safety bound, not model capability metadata."
pub const MAX_ENCODED_MESSAGES_REQUEST_BYTES: u64 = 32_000_000;

/// Inclusive replay budget for older signed thinking. This is not a request limit.
pub const MAX_OLDER_THINKING_REPLAY_TOKENS: u64 = 100_000;

/// One request item for serialization diagnostics (0-based index).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemRef {
    MessageItem(usize),
    SystemBlock(usize),
    Tool(usize),
}

impl fmt::Display for ItemRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ItemRef::MessageItem(i) => write!(f, "message[{i}]"),
            ItemRef::SystemBlock(i) => write!(f, "system-block[{i}]"),
            ItemRef::Tool(i) => write!(f, "tool[{i}]"),
        }
    }
}

/// A local, non-retryable Messages validation failure before HTTP dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestValidationError {
    /// N1: the `messages` array exceeds MAX_MESSAGES_REQUEST_ITEMS.
    TooManyMessages { count: usize },
    /// N2: the compact JSON request exceeds MAX_ENCODED_MESSAGES_REQUEST_BYTES.
    EncodedBodyTooLarge { bytes: u64 },
    /// N2: the counting pass's byte counter overflowed (checked_add).
    CounterOverflow,
    /// N2: `try_reserve_exact(count)` failed to allocate the body buffer.
    AllocationFailed { bytes: u64 },
    /// N2: the second-pass serialization length differs from the count.
    PassLengthMismatch { counted: u64, actual: u64 },
    /// Local 5th (impossible in practice — every DTO field has an infallible
    /// Serialize impl, except f32 NaN/inf, which JSON cannot express; typed
    /// and non-retryable regardless): an item, or the
    /// whole body, could not be serialized to compact JSON. Body-level
    /// failures map here with `ItemRef::MessageItem(0)` as the request-level
    /// marker.
    ItemEncodingFailed { item: ItemRef },
    // ----------------------------------------------------------------
    // V1 invariant variants (REQVALID-1 47b, spec B4 closed set — D-7).
    // Every variant is non-retryable by construction (client-side,
    // deterministic — re-encoding the same request cannot change the
    // outcome) and NONE is size-family: shrinking other items cannot
    // shrink the offending item (R-2 boundary — the compact classifier
    // stays Deterministic for all of them, pinned by T24b). Display
    // phrasings are verified (T14a sweep + T24/T24b through the real
    // classifiers) to match no retryable classifier family.
    // ----------------------------------------------------------------
    /// V1: a required request field is unset or empty (model non-empty).
    MissingRequiredField { field: &'static str },
    /// V1: role-order invariant — the first message must be user.
    /// Empty-messages case (m-11, named): `index == 0` with the sentinel
    /// `role == User` means the array is empty — no message exists at all
    /// (a leading-assistant violation always carries `role == Assistant`,
    /// so the two conditions are unambiguous from the fields alone).
    InvalidRoleOrder { index: usize, role: MessageRole },
    /// V1: a tool_result block whose `tool_use_id` has no preceding
    /// matching tool_use block.
    UnpairedToolResult { id: String },
    /// V1: a final assistant tool_use block with no following tool_result.
    UnansweredToolUse { id: String },
    /// Active thinking conflicts with top_k and top_p at encode time, and
    /// temperature and forced tool_choice at send time.
    MutuallyExclusiveFields { a: &'static str, b: &'static str },
    /// V1: STRICT `budget < max_tokens` (thinking Enabled only — the
    /// budget field exists only there; pin messages.ts:1830). Rejects
    /// `budget >= max_tokens`, including every budget at `max_tokens == 0`.
    ThinkingBudgetExceedsMaxTokens { budget: u32, max_tokens: u32 },
    /// V1: more than 4 cache_control markers across system + message blocks.
    CacheMarkerCountExceeded { count: usize },
    /// V1: a cache_control marker on a non-last markable block of its
    /// block list (markable = Text/Image/ToolUse/ToolResult; Thinking /
    /// RedactedThinking / Unknown blocks never carry markers). Mirrors the
    /// pipeline's `mark_message_cache_breakpoint_with` semantics, so every
    /// live `apply_cache_breakpoints` placement passes (47b pins — §6.4).
    CacheMarkerMisplaced { at: usize },
    /// V1: `stream` must be omitted or `true` (PIPE L3937-3938: transport
    /// always requests streaming output; OQ-2 default ruling).
    StreamFieldInvalid { value: bool },
    NativeHistory {
        reason: crate::conversation::native_search_history::NativePlanRefusal,
    },
    /// The final output budget falls outside the route's inclusive bounds.
    MaxTokensOutOfRange {
        max_tokens: u32,
        max_output_tokens: u32,
    },
    /// The outgoing request violates a field or rule of the bound route.
    WirePolicyMismatch { field: &'static str },
    /// The body uses a feature the session has disabled on this route.
    DemotedBetaRequired { beta: crate::AnthropicBeta },
}

impl fmt::Display for RequestValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestValidationError::TooManyMessages { count } => write!(
                f,
                "messages array has {count} entries; limit {MAX_MESSAGES_REQUEST_ITEMS} (non-retryable, local)"
            ),
            RequestValidationError::EncodedBodyTooLarge { bytes } => write!(
                f,
                "encoded request body is {bytes} bytes; limit {MAX_ENCODED_MESSAGES_REQUEST_BYTES} bytes (non-retryable, local)"
            ),
            RequestValidationError::CounterOverflow => write!(
                f,
                "encoded-body byte counter overflowed during the counting pass (non-retryable, local)"
            ),
            RequestValidationError::AllocationFailed { bytes } => write!(
                f,
                "failed to allocate {bytes} bytes for the encoded request body (non-retryable, local)"
            ),
            RequestValidationError::PassLengthMismatch { counted, actual } => write!(
                f,
                "two-pass encode mismatch: counted {counted} bytes, serialized {actual} bytes (non-retryable, local)"
            ),
            RequestValidationError::ItemEncodingFailed { item } => write!(
                f,
                "context item {item} could not be serialized (non-retryable, local)"
            ),
            RequestValidationError::MissingRequiredField { field } => write!(
                f,
                "messages request is missing required field '{field}' (non-retryable, local)"
            ),
            RequestValidationError::InvalidRoleOrder { index, role } => {
                if *role == MessageRole::User {
                    // Empty-messages case (m-11): the sentinel role cannot
                    // arise from the leading-assistant check, so the
                    // phrasing is unambiguous.
                    write!(
                        f,
                        "messages array is empty; the first message must be user (non-retryable, local)"
                    )
                } else {
                    write!(
                        f,
                        "message[{index}] is {role:?}; the first message must be user (non-retryable, local)"
                    )
                }
            }
            RequestValidationError::UnpairedToolResult { id } => write!(
                f,
                "tool_result for tool_use '{id}' has no preceding matching tool_use (non-retryable, local)"
            ),
            RequestValidationError::UnansweredToolUse { id } => write!(
                f,
                "tool_use '{id}' has no following tool_result (non-retryable, local)"
            ),
            RequestValidationError::MutuallyExclusiveFields { a, b } => write!(
                f,
                "fields '{a}' and '{b}' are mutually exclusive (non-retryable, local)"
            ),
            RequestValidationError::ThinkingBudgetExceedsMaxTokens {
                budget,
                max_tokens,
            } => write!(
                f,
                "thinking budget {budget} must be strictly less than max_tokens {max_tokens} (non-retryable, local)"
            ),
            RequestValidationError::CacheMarkerCountExceeded { count } => write!(
                f,
                "request carries {count} cache_control markers; limit is 4 (non-retryable, local)"
            ),
            RequestValidationError::CacheMarkerMisplaced { at } => write!(
                f,
                "cache_control marker at block index {at} must sit on the last markable block of its block list (non-retryable, local)"
            ),
            RequestValidationError::NativeHistory { reason } => write!(
                f, "native history refused: {reason:?} (non-retryable, local)"
            ),
            RequestValidationError::StreamFieldInvalid { value } => write!(
                f,
                "stream must be omitted or true; got {value} (non-retryable, local)"
            ),
            RequestValidationError::MaxTokensOutOfRange {
                max_tokens,
                max_output_tokens,
            } => write!(
                f,
                "max_tokens {max_tokens} must be at least 1 and at most the route limit {max_output_tokens} (non-retryable, local)"
            ),
            RequestValidationError::WirePolicyMismatch { field } => write!(
                f,
                "encoded '{field}' does not match the selected route (non-retryable, local)"
            ),
            RequestValidationError::DemotedBetaRequired { beta } => write!(
                f,
                "encoded request requires the disabled beta '{}' (non-retryable, local)",
                beta.as_str()
            ),
        }
    }
}

impl std::error::Error for RequestValidationError {}

/// Independent request authority survives loss of its optional proof.
#[derive(Clone)]
pub struct NativeHistoryRequest {
    context: crate::conversation::native_search_history::NativeHistoryRequestContext,
    plan: Option<crate::conversation::native_search_history::NativeHistoryPlan>,
}

impl NativeHistoryRequest {
    pub fn new(
        context: crate::conversation::native_search_history::NativeHistoryRequestContext,
        plan: Option<crate::conversation::native_search_history::NativeHistoryPlan>,
    ) -> Self {
        Self { context, plan }
    }

    pub fn context(
        &self,
    ) -> &crate::conversation::native_search_history::NativeHistoryRequestContext {
        &self.context
    }

    pub fn plan(&self) -> Option<&crate::conversation::native_search_history::NativeHistoryPlan> {
        self.plan.as_ref()
    }

    pub fn invalidate_plan(&mut self) {
        self.plan = None;
    }
}

impl fmt::Debug for NativeHistoryRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeHistoryRequest")
            .field("requirement", &self.context.requirement())
            .field("has_plan", &self.plan.is_some())
            .finish()
    }
}

/// Check the outgoing request without deriving authority from its optional proof.
pub fn check_native_history_request(
    request: &crate::ConversationRequest,
    context: &crate::conversation::native_search_history::NativeHistoryRequestContext,
    plan: Option<&crate::conversation::native_search_history::NativeHistoryPlan>,
) -> Result<(), crate::conversation::native_search_history::NativePlanRefusal> {
    use crate::conversation::native_search_history::{NativeHistoryRequirement, NativePlanRefusal};
    if request
        .native_bound_preparation
        .as_ref()
        .is_some_and(|preparation| preparation.requirement() == NativeHistoryRequirement::Selected)
        && context.requirement() != NativeHistoryRequirement::Selected
    {
        return Err(NativePlanRefusal::MissingPlan);
    }
    let plan = match (context.requirement(), plan) {
        (NativeHistoryRequirement::Inactive, None) => return Ok(()),
        (NativeHistoryRequirement::Inactive, Some(_)) => {
            return Err(NativePlanRefusal::InactivePlan);
        }
        (NativeHistoryRequirement::Selected, None) => return Err(NativePlanRefusal::MissingPlan),
        (NativeHistoryRequirement::Selected, Some(plan)) => plan,
    };
    if context != plan.context()
        || request.model.as_deref() != Some(context.capture().target.model.as_str())
        || request.search_admission != Some(context.capture().original_admission)
    {
        return Err(NativePlanRefusal::StaleContext);
    }
    crate::conversation::native_search_history::native_encoded_len(
        &request.items,
        crate::conversation::native_search_history::NATIVE_SNAPSHOT_PAYLOAD_BYTES,
    )
    .map_err(|_| NativePlanRefusal::InvalidHistory)?;
    let actual =
        serde_json::to_value(&request.items).map_err(|_| NativePlanRefusal::InvalidHistory)?;
    let expected: serde_json::Value = serde_json::from_slice(plan.post_history_bytes())
        .map_err(|_| NativePlanRefusal::InvalidHistory)?;
    if actual != expected {
        return Err(NativePlanRefusal::InvalidHistory);
    }
    Ok(())
}

/// The final carrier is the built HTTP body; the candidate only detects stale cached pairs.
pub fn validate_native_messages_send(
    context: &crate::conversation::native_search_history::NativeHistoryRequestContext,
    plan: Option<&crate::conversation::native_search_history::NativeHistoryPlan>,
    actual: &crate::conversation::native_search_history::NativeFinalCarrier,
    expected: Option<&crate::conversation::native_search_history::NativeFinalCarrier>,
) -> Result<
    crate::conversation::native_search_history::NativeHistoryReady,
    crate::conversation::native_search_history::NativePlanRefusal,
> {
    use crate::conversation::native_search_history::{
        NativeHistoryRequirement, NativePlanRefusal, validate_native_history_plan,
    };
    if context.requirement() == NativeHistoryRequirement::Selected
        && plan.is_some()
        && expected != Some(actual)
    {
        return Err(NativePlanRefusal::FinalCarrierChanged);
    }
    validate_native_history_plan(context, plan, actual)
}

/// The N2 encoded carrier: exactly the bytes that reach transport. Debug is
/// manual (byte count only) so the body never leaks into logs. REQVALID-1
/// 47b (D-5): `Clone` so the retry-loop carrier can ride a `Clone`d
/// `ConversationRequest` (the T25 Debug pin is unchanged — the clone is a
/// byte copy, the Debug render stays length-only).
#[derive(Clone)]
pub struct EncodedMessagesRequest {
    bytes: Vec<u8>,
    facts: validate::WireFacts,
}

impl EncodedMessagesRequest {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl fmt::Debug for EncodedMessagesRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EncodedMessagesRequest {{ bytes: {} }}", self.len())
    }
}

/// N2 counting writer: `checked_add` per write, no body buffer. On overflow
/// it sets `overflowed` and keeps returning Ok (the pass ends with
/// CounterOverflow at [`finish_counting`]).
#[derive(Debug, Default)]
struct CountingWriter {
    count: u64,
    overflowed: bool,
}

impl CountingWriter {
    fn add_bytes(&mut self, len: u64) {
        match self.count.checked_add(len) {
            Some(total) => self.count = total,
            None => self.overflowed = true,
        }
    }
}

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.add_bytes(buf.len() as u64);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Pass-1 completion: an overflowed counter ends the pass with
/// CounterOverflow (T5 seam — the i64-scale writes drive `add_bytes`
/// directly; a real slice cannot reach u64::MAX length).
fn finish_counting(counting: &CountingWriter) -> Result<u64, RequestValidationError> {
    if counting.overflowed {
        Err(RequestValidationError::CounterOverflow)
    } else {
        Ok(counting.count)
    }
}

/// N2 `try_reserve_exact(count)` step: allocation failure is a distinct
/// typed error (T6 seam).
fn reserve_body(count: u64) -> Result<Vec<u8>, RequestValidationError> {
    let mut buf: Vec<u8> = Vec::new();
    buf.try_reserve_exact(count as usize)
        .map_err(|_| RequestValidationError::AllocationFailed { bytes: count })?;
    Ok(buf)
}

/// REQVALID-1 47b (D-5): encode-call counter — every two-pass encode
/// (the only encode path in the crate) increments this, so the cached-
/// carrier tests can observe re-encode vs reuse through the REAL actor
/// (T20/T22/T23). Test seam: `reset_encode_call_count` before a scenario,
/// `encode_call_count` after.
static ENCODE_CALLS: AtomicU64 = AtomicU64::new(0);

/// The encode-call counter value (D-5 observability).
pub fn encode_call_count() -> u64 {
    ENCODE_CALLS.load(Ordering::SeqCst)
}

/// Reset the encode-call counter to zero (test seam).
pub fn reset_encode_call_count() {
    ENCODE_CALLS.store(0, Ordering::SeqCst);
}

/// N2 two-pass encode: count (checked_add, no buffer) → cap check →
/// try_reserve_exact → second-pass serialize → pass-length equality. The
/// serializer is parameterized: the spec path passes the compact-JSON
/// writer for the request; T7 injects a corrupting second pass.
fn encode_two_pass<S: FnMut(&mut dyn Write) -> std::io::Result<()>>(
    mut serialize: S,
    cap: u64,
) -> Result<Vec<u8>, RequestValidationError> {
    ENCODE_CALLS.fetch_add(1, Ordering::SeqCst);
    let mut counting = CountingWriter::default();
    serialize(&mut counting).map_err(|_| {
        RequestValidationError::ItemEncodingFailed {
            item: ItemRef::MessageItem(0),
        }
    })?;
    let counted = finish_counting(&counting)?;
    if counted > cap {
        return Err(RequestValidationError::EncodedBodyTooLarge { bytes: counted });
    }
    let mut buf = reserve_body(counted)?;
    serialize(&mut buf).map_err(|_| {
        RequestValidationError::ItemEncodingFailed {
            item: ItemRef::MessageItem(0),
        }
    })?;
    if buf.len() as u64 != counted {
        return Err(RequestValidationError::PassLengthMismatch {
            counted,
            actual: buf.len() as u64,
        });
    }
    Ok(buf)
}

/// REQVALID-1 47a entry point. Gate order (cheap → expensive; N1's "before
/// counting serialization or body allocation" is structural):
/// 1. N1 message count — ZERO serialization.
/// 2. N2 two-pass encoded-body cap.
///
/// N4: NO max_tokens range check (full `u32` incl. 0 accepted); the
/// signature takes NO profile/policy parameter.
pub fn validate_and_encode_messages_request(
    request: &MessagesRequest,
) -> Result<EncodedMessagesRequest, RequestValidationError> {
    // 47b D-1 split, GREEN: the combined 47a entry point runs the V1
    // invariant gate (closed obligations set) FIRST with zero
    // serialization, then the 47a caps engine (N1 → N2) — the
    // same gate order as the 47b `validate`→`encode` split, so every
    // byte-identity pin (T8/T9/T13/T19) stays load-bearing on both paths.
    crate::request_builder::validate_messages_request_invariants(
        request,
        &crate::request_builder::RequestObligations::closed_set(),
    )?;
    let mut native_calls = std::collections::BTreeSet::new();
    let mut native_answers = std::collections::BTreeSet::new();
    for message in request.messages() {
        let crate::messages::MessageContent::Blocks(blocks) = &message.content else {
            continue;
        };
        for block in blocks {
            let invalid = match block {
                crate::messages::ContentBlock::ServerToolUse { id, .. } => {
                    !matches!(message.role, crate::messages::MessageRole::Assistant)
                        || id.is_empty()
                        || !native_calls.insert(id.as_str())
                }
                crate::messages::ContentBlock::ToolSearchToolResult { tool_use_id, .. } => {
                    !matches!(message.role, crate::messages::MessageRole::Assistant)
                        || !native_answers.insert(tool_use_id.as_str())
                }
                crate::messages::ContentBlock::ToolResult { tool_use_id, .. } => {
                    native_calls.contains(tool_use_id.as_str())
                }
                _ => false,
            };
            if invalid {
                return Err(RequestValidationError::NativeHistory {
                    reason: crate::conversation::native_search_history::NativePlanRefusal::InvalidHistory,
                });
            }
        }
    }
    encode_caps(request)
}

/// Shared message-count and two-pass body limits for both encoding paths.
pub(crate) fn encode_caps(request: &MessagesRequest) -> Result<EncodedMessagesRequest, RequestValidationError> {
    // Gate 1 (N1, spec L1863): message count — zero serialization.
    if request.messages().len() > MAX_MESSAGES_REQUEST_ITEMS {
        return Err(RequestValidationError::TooManyMessages {
            count: request.messages().len(),
        });
    }
    // Gate 2 (N2, spec L1873): two-pass encoded-body cap — counting pass
    // (checked_add, no body buffer) → cap → try_reserve_exact → second
    // pass → pass-length equality. Only the carrier bytes reach transport.
    let bytes = encode_two_pass(
        |w: &mut dyn Write| {
            serde_json::to_writer(w, request)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
        },
        MAX_ENCODED_MESSAGES_REQUEST_BYTES,
    )?;
    Ok(EncodedMessagesRequest {
        bytes,
        facts: request.into(),
    })
}

/// Message-count and encoded-body limits for the validate-before-install guard.
pub fn check_messages_request_caps(
    request: &MessagesRequest,
) -> Result<(), RequestValidationError> {
    encode_caps(request).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{
        build_messages_request, AssistantItem, ConversationItem, ConversationRequest, ToolCall,
    };
    use crate::error::{SamplingError, is_context_length_error, is_deterministic_in_stream_message};
    use crate::messages::{
        CacheControl, ContentBlock, ImageSource, Message, MessageContent, MessageRole,
        MessagesRequest, MessagesRequestParts, Metadata, OutputConfig, SystemParam, TextBlock,
        ThinkingConfig, ToolChoiceParam, ToolParam, ToolResultContent,
    };
    use crate::presence::RequestPresence;
    use xai_token_estimation::estimate_tokens;

    fn k1_context(
        requirement: crate::conversation::native_search_history::NativeHistoryRequirement,
    ) -> crate::conversation::native_search_history::NativeHistoryRequestContext {
        use crate::conversation::native_search_history::*;
        NativeHistoryRequestContext::captured(
            requirement,
            NativeHistoryCapture {
                history: NativeHistoryBoundary {
                    items: 0,
                    digest: "private-history".into(),
                },
                history_revision: 1,
                lineage: NativeLineage {
                    id: "private-lineage".into(),
                    source_revision: 1,
                    source_digest: "private-source".into(),
                },
                native_generation: 1,
                high_water: 1,
                projection_revision: 1,
                strict_append_sequence: 1,
                binding_generation: 1,
                install_generation: 1,
                issued_request: "private-request".into(),
                target: NativeReplayDomain {
                    backend: crate::ApiBackend::Messages,
                    dialect: NativeReplayDialect::Messages,
                    model: "m".into(),
                    row: "private-row".into(),
                    provider: "offline".into(),
                    deployment: "private-deployment".into(),
                    deployment_revision: "1".into(),
                    endpoint: "http://127.0.0.1/messages".into(),
                    principal: "private-principal".into(),
                },
                execution: NativeHistoryExecution::Server,
                original_admission: crate::SearchAdmission {
                    supports_search_tool: false,
                    has_searchable_tools: false,
                },
                versions: NativeHistoryVersions {
                    schema: 2,
                    policy: 1,
                    projection: 1,
                    reader: 2,
                    limits: 1,
                },
            },
            NativeHistoryWriteAuthority::SendOnly,
        )
    }

    #[test]
    fn native_history_holder_keeps_selected_context_and_bounds_debug() {
        use crate::conversation::native_search_history::NativeHistoryRequirement;
        let context = k1_context(NativeHistoryRequirement::Selected);
        let native = NativeHistoryRequest::new(context.clone(), None);
        assert_eq!(
            format!("{native:?}"),
            "NativeHistoryRequest { requirement: Selected, has_plan: false }"
        );
        let mut request = ConversationRequest::from_items(vec![ConversationItem::user("hello")]);
        assert!(request.native_history.is_none());
        request.native_history = Some(native);
        request.encoded = Some(
            validate_and_encode_messages_request(&minimal_request(vec![text_message(
                MessageRole::User,
                "hello",
            )]))
            .unwrap(),
        );
        request.invalidate_encoded();
        assert!(request.encoded.is_none());
        assert_eq!(request.native_history.as_ref().unwrap().context(), &context);
        assert!(request.native_history.as_ref().unwrap().plan().is_none());
    }

    #[test]
    fn native_messages_guard_keeps_missing_plan_distinct_from_inactive() {
        use crate::conversation::native_search_history::*;
        let encoded = validate_and_encode_messages_request(&minimal_request(vec![text_message(
            MessageRole::User,
            "hello",
        )]))
        .unwrap();
        let actual = NativeFinalCarrier::capture(encoded.as_bytes().to_vec().into()).unwrap();
        let selected = k1_context(NativeHistoryRequirement::Selected);
        assert_eq!(
            validate_native_messages_send(&selected, None, &actual, None),
            Err(NativePlanRefusal::MissingPlan)
        );
        let inactive = k1_context(NativeHistoryRequirement::Inactive);
        assert_eq!(
            validate_native_messages_send(&inactive, None, &actual, None),
            Ok(NativeHistoryReady::Inactive)
        );
        let error = SamplingError::from(RequestValidationError::NativeHistory {
            reason: NativePlanRefusal::MissingPlan,
        });
        assert!(!error.is_retryable());
        assert!(!error.is_payload_too_large());
        assert!(!error.is_auth_error());
    }

    // ------------------------------------------------------------------
    // Fixture helpers
    // ------------------------------------------------------------------

    /// Token estimate of an item's compact JSON under the in-tree estimator.
    /// Formula pinned first-hand: `estimate_tokens(s) = s.len() / 4` (floor) —
    /// its in-tree tests pin 3B→0, 4B→1, 4000B→1000.
    fn est(item_json: &[u8]) -> u64 {
        let s = String::from_utf8_lossy(item_json);
        estimate_tokens(&s)
    }

    fn text_message(role: MessageRole, text: &str) -> Message {
        Message {
            role,
            content: MessageContent::Text(text.to_string()),
        }
    }

    fn minimal_request(messages: Vec<Message>) -> MessagesRequest {
        MessagesRequest::from_parts(MessagesRequestParts {
            model: "m".to_string(),
            messages,
            max_tokens: 1,
            ..Default::default()
        })
    }

    fn request_with_system(
        messages: Vec<Message>,
        system: Option<SystemParam>,
    ) -> MessagesRequest {
        MessagesRequest::from_parts(MessagesRequestParts {
            model: "m".to_string(),
            messages,
            max_tokens: 1,
            system,
            ..Default::default()
        })
    }

    fn request_with_tools(messages: Vec<Message>, tools: Vec<ToolParam>) -> MessagesRequest {
        MessagesRequest::from_parts(MessagesRequestParts {
            model: "m".to_string(),
            messages,
            max_tokens: 1,
            tools: Some(tools),
            ..Default::default()
        })
    }

    /// T3/T4 fixture: a request whose compact JSON body is exactly
    /// MAX_ENCODED_MESSAGES_REQUEST_BYTES (+ `over_by`) spread across
    /// 1024 messages.
    const T3_MESSAGE_COUNT: usize = 1024;
    /// Uniform item byte length for the first N-1 messages (28 B overhead + pad).
    const T3_UNIFORM_ITEM_BYTES: u64 = 31_242; // est 7_810 ≤ 100_000

    fn t3_request(over_by: u64) -> MessagesRequest {
        let probe_item = serde_json::to_vec(&text_message(MessageRole::User, "")).unwrap();
        let item_overhead = probe_item.len() as u64; // `{"role":"user","content":""}` = 28 B
        let probe_body = serde_json::to_vec(&minimal_request(vec![text_message(
            MessageRole::User,
            "",
        )]))
        .unwrap();
        // prefix `{"model":"m","messages":[` + suffix `],"max_tokens":1}` = 42 B
        let overhead = probe_body.len() as u64 - item_overhead;
        let fixed = overhead
            + (T3_MESSAGE_COUNT as u64 - 1) // inter-item commas
            + (T3_MESSAGE_COUNT as u64 - 1) * T3_UNIFORM_ITEM_BYTES;
        let last_item = MAX_ENCODED_MESSAGES_REQUEST_BYTES + over_by - fixed;
        assert!(
            last_item >= item_overhead,
            "last item must include its JSON overhead"
        );
        let uniform_pad = (T3_UNIFORM_ITEM_BYTES - item_overhead) as usize;
        let last_pad = (last_item - item_overhead) as usize;
        let mut messages = Vec::with_capacity(T3_MESSAGE_COUNT);
        for _ in 0..T3_MESSAGE_COUNT - 1 {
            messages.push(text_message(MessageRole::User, &"a".repeat(uniform_pad)));
        }
        messages.push(text_message(MessageRole::User, &"a".repeat(last_pad)));
        minimal_request(messages)
    }

    fn rich_control_request() -> MessagesRequest {
        let messages = vec![
            text_message(MessageRole::User, "use the tool"),
            Message {
                role: MessageRole::Assistant,
                content: MessageContent::Blocks(vec![
                    ContentBlock::Text {
                        text: "calling the tool".to_string(),
                        citations: crate::presence::WirePresence::missing(),
                        cache_control: None,
                    },
                    ContentBlock::ToolUse {
                        id: "call_1".to_string(),
                        name: "lookup".to_string(),
                        input: serde_json::json!({ "key": 1 }),
                        caller: None,
                        cache_control: None,
                    },
                ]),
            },
            Message {
                role: MessageRole::User,
                content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".to_string(),
                    content: ToolResultContent::Text("ok".to_string()),
                    is_error: false,
                    cache_control: None,
                }]),
            },
        ];
        // M-2R amendment (47b): the old fixture was D-7-non-compliant in
        // three classes (thinking Enabled × top_p × top_k; budget 1024 vs
        // max_tokens 1; cache_control on the FIRST of two system blocks).
        // Amended minimally per the coordinator ruling: max_tokens → 8192,
        // top_p → None, top_k → None, cache_control → last system block.
        // The excluded combinations get dedicated negative tests (the real
        // coverage); the old 47a goldens (1509 B) are archived by reference
        // in the 47b report.
        MessagesRequest::from_parts(MessagesRequestParts {
            model: "m".to_string(),
            messages,
            max_tokens: 8192,
            system: Some(SystemParam::Blocks(vec![
                TextBlock {
                    r#type: "text".to_string(),
                    text: "base instructions".to_string(),
                    cache_control: None,
                },
                TextBlock {
                    r#type: "text".to_string(),
                    text: "more instructions".to_string(),
                    cache_control: Some(CacheControl::ephemeral_with_ttl("1h")),
                },
            ])),
            tools: Some(vec![
                ToolParam::Custom(crate::messages::ToolCustom {
                    name: "lookup".to_string(),
                    description: Some("look things up".to_string()),
                    input_schema: serde_json::json!({
                        "type": "object",
                        "properties": { "key": { "type": "integer" } }
                    }),
                    cache_control: None,
                    defer_loading: None,
                }),
                ToolParam::Custom(crate::messages::ToolCustom {
                    name: "plain".to_string(),
                    description: None,
                    input_schema: serde_json::json!({ "type": "object" }),
                    cache_control: None,
                    defer_loading: None,
                }),
            ]),
            tool_choice: Some(ToolChoiceParam::Tool {
                name: "lookup".to_string(),
                disable_parallel_tool_use: None,
            }),
            temperature: Some(0.7),
            top_p: None,
            top_k: None,
            stream: Some(true),
            stop_sequences: Some(vec!["\n".to_string()]),
            thinking: Some(ThinkingConfig::Enabled { budget_tokens: 1024 }),
            output_config: Some(OutputConfig {
                effort: RequestPresence::value("high".to_string()),
                format: RequestPresence::omitted(),
            }),
            metadata: Some(Metadata {
                user_id: RequestPresence::value("user-1".to_string()),
            }),
            mcp_servers: None,
            context_management: None,
        })
    }

    /// fixture_f-style conversation from the existing sampling-types test
    /// fixtures (tool round-trip + model row + budget) — the largest
    /// realistic builder output used by the T13 golden.
    fn realistic_conversation_fixture() -> ConversationRequest {
        ConversationRequest {
            items: vec![
                ConversationItem::user("user turn one"),
                ConversationItem::Assistant(AssistantItem {
                    replay: None,
                    content: "assistant reply one".into(),
                    tool_calls: vec![ToolCall {
                        namespace: None,
                        id: "call_f1".into(),
                        name: "read_file".into(),
                        arguments: r#"{"path":"x"}"#.into(),
                    }],
                    model_id: None,
                    model_fingerprint: None,
                    reasoning_effort: None,
                }),
                ConversationItem::tool_result("call_f1", "result one"),
                ConversationItem::user("user turn two"),
            ],
            model: Some("claude-sonnet-5".to_string()),
            reasoning_effort: None,
            max_output_tokens: Some(4096),
            ..Default::default()
        }
    }

    fn all_variants() -> Vec<RequestValidationError> {
        vec![
            RequestValidationError::TooManyMessages { count: 100_001 },
            RequestValidationError::EncodedBodyTooLarge { bytes: 32_000_001 },
            RequestValidationError::CounterOverflow,
            RequestValidationError::AllocationFailed { bytes: 4 },
            RequestValidationError::PassLengthMismatch { counted: 5, actual: 6 },
            RequestValidationError::ItemEncodingFailed { item: ItemRef::Tool(1) },
            // 47b V1 invariant variants — the T14a sweep (Display phrasing
            // vs every retryable classifier family + non-retryable
            // predicates) covers them too (STOP §6.2 audit).
            RequestValidationError::MissingRequiredField { field: "model" },
            RequestValidationError::InvalidRoleOrder {
                index: 0,
                role: MessageRole::Assistant,
            },
            RequestValidationError::InvalidRoleOrder {
                index: 0,
                role: MessageRole::User,
            },
            RequestValidationError::UnpairedToolResult {
                id: "call_1".into(),
            },
            RequestValidationError::UnansweredToolUse {
                id: "call_2".into(),
            },
            RequestValidationError::MutuallyExclusiveFields {
                a: "thinking",
                b: "top_p",
            },
            RequestValidationError::ThinkingBudgetExceedsMaxTokens {
                budget: 1024,
                max_tokens: 1024,
            },
            RequestValidationError::CacheMarkerCountExceeded { count: 5 },
            RequestValidationError::CacheMarkerMisplaced { at: 0 },
            RequestValidationError::StreamFieldInvalid { value: false },
            RequestValidationError::MaxTokensOutOfRange {
                max_tokens: 4097,
                max_output_tokens: 4096,
            },
            RequestValidationError::WirePolicyMismatch { field: "model" },
            RequestValidationError::DemotedBetaRequired {
                beta: crate::AnthropicBeta::MidConversationToolChanges,
            },
        ]
    }

    /// T14a Display sweep: mirrors the classifier's text families first-hand:
    /// `is_model_bound_history_error` families 1-5 (error.rs, 400-gated),
    /// `is_deterministic_in_stream_message` (error.rs), `is_context_length_error`
    /// (re-exported from xai-grok-compaction).
    fn display_hits_retryable_family(display: &str) -> Option<&'static str> {
        let m = display.to_ascii_lowercase();
        if m.contains("encrypted_content") || m.contains("encrypted content") {
            return Some("model-bound family 1");
        }
        if m.contains("thinking") && m.contains("signature") {
            return Some("model-bound family 2");
        }
        if m.contains("input[") && m.contains(".id") && m.contains("invalid") {
            return Some("model-bound family 3");
        }
        if m.contains("item")
            && m.contains("id")
            && (m.contains("not found") || m.contains("does not exist"))
        {
            return Some("model-bound family 4");
        }
        if m.contains("input[")
            && (m.contains("array too long") || m.contains("array_above_max_length"))
        {
            return Some("model-bound family 5");
        }
        if is_deterministic_in_stream_message(&m) {
            return Some("deterministic in-stream");
        }
        if is_context_length_error(&m) {
            return Some("context length");
        }
        None
    }

    // ------------------------------------------------------------------
    // T1-T15 (stage SDD §3.3)
    // ------------------------------------------------------------------

    /// T1: exactly 100,000 otherwise-valid messages are accepted (N1).
    #[test]
    fn messages_100_000_accept() {
        let mut messages = Vec::with_capacity(MAX_MESSAGES_REQUEST_ITEMS);
        for i in 0..MAX_MESSAGES_REQUEST_ITEMS {
            let role = if i % 2 == 0 {
                MessageRole::User
            } else {
                MessageRole::Assistant
            };
            messages.push(text_message(role, "a"));
        }
        let request = minimal_request(messages);
        let encoded = validate_and_encode_messages_request(&request)
            .expect("exactly 100_000 otherwise-valid messages must be accepted (N1)");
        assert_eq!(
            encoded.as_bytes(),
            serde_json::to_vec(&request).unwrap().as_slice()
        );
    }

    /// T2: 100,001 messages are rejected with the typed count variant,
    /// before any serialization (N1), and the wire error is terminal.
    #[test]
    fn messages_100_001_reject() {
        let mut messages = Vec::with_capacity(MAX_MESSAGES_REQUEST_ITEMS + 1);
        for _ in 0..=MAX_MESSAGES_REQUEST_ITEMS {
            messages.push(text_message(MessageRole::User, "a"));
        }
        let request = minimal_request(messages);
        let err = validate_and_encode_messages_request(&request)
            .expect_err("100_001 messages must be rejected before any serialization (N1)");
        assert_eq!(
            err,
            RequestValidationError::TooManyMessages {
                count: MAX_MESSAGES_REQUEST_ITEMS + 1
            }
        );
        let sampling = SamplingError::from(err.clone());
        assert!(
            matches!(sampling, SamplingError::RequestValidation(_)),
            "the wire error must carry the typed variant"
        );
        assert!(!sampling.is_retryable(), "a local cap violation is terminal (T14)");
    }

    /// T3: a body exactly at the encoded cap is accepted (N2). See the
    /// `t3_request` mapping decision for why the body is many items.
    #[test]
    fn body_at_cap_accept() {
        let request = t3_request(0);
        assert_eq!(
            serde_json::to_vec(&request).unwrap().len() as u64,
            MAX_ENCODED_MESSAGES_REQUEST_BYTES,
            "fixture body must land exactly at the cap"
        );
        let encoded = validate_and_encode_messages_request(&request)
            .expect("a body exactly at the cap must be accepted (N2)");
        assert_eq!(encoded.len() as u64, MAX_ENCODED_MESSAGES_REQUEST_BYTES);
    }

    /// T4: one byte over the encoded cap is rejected with the typed bytes
    /// variant (N2).
    #[test]
    fn body_over_cap_reject() {
        let request = t3_request(1);
        assert_eq!(
            serde_json::to_vec(&request).unwrap().len() as u64,
            MAX_ENCODED_MESSAGES_REQUEST_BYTES + 1,
            "fixture body must land exactly one byte over the cap"
        );
        let err = validate_and_encode_messages_request(&request)
            .expect_err("a body one byte over the cap must be rejected (N2)");
        assert_eq!(
            err,
            RequestValidationError::EncodedBodyTooLarge {
                bytes: MAX_ENCODED_MESSAGES_REQUEST_BYTES + 1
            }
        );
    }

    /// T5: i64-scale writes drive the checked_add counter into overflow
    /// (direct unit) and the counting pass ends with CounterOverflow.
    #[test]
    fn counter_overflow_variant() {
        let mut writer = CountingWriter::default();
        writer.add_bytes(i64::MAX as u64);
        assert!(!writer.overflowed, "2^63-1 fits");
        writer.add_bytes(i64::MAX as u64);
        assert!(!writer.overflowed, "2^64-2 still fits");
        writer.add_bytes(2);
        assert!(writer.overflowed, "2^64 must set the overflow flag");
        assert_eq!(
            finish_counting(&writer),
            Err(RequestValidationError::CounterOverflow)
        );
    }

    /// T6: the reserve step maps an allocation failure to AllocationFailed.
    /// Reachability note (reported): the cap is checked BEFORE the reserve,
    /// so the spec path cannot reach this branch — this pins the branch's
    /// existence and its error mapping.
    #[test]
    fn allocation_failed_variant() {
        let err = reserve_body(usize::MAX as u64)
            .expect_err("a usize::MAX reservation must fail to allocate");
        assert_eq!(
            err,
            RequestValidationError::AllocationFailed {
                bytes: usize::MAX as u64
            }
        );
        let buf = reserve_body(16).expect("a small reservation allocates");
        assert_eq!(buf.len(), 0);
    }

    /// T7: a corrupting second pass (injected via the serializer parameter:
    /// 5 bytes counted, 6 serialized) ends with PassLengthMismatch. Same
    /// reachability note as T6.
    #[test]
    fn pass_length_mismatch_variant() {
        use std::cell::Cell;
        let calls = Cell::new(0u32);
        let err = encode_two_pass(
            |w: &mut dyn std::io::Write| {
                calls.set(calls.get() + 1);
                let payload: &[u8] = if calls.get() == 1 { b"hello" } else { b"hello!" };
                w.write_all(payload)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
            },
            MAX_ENCODED_MESSAGES_REQUEST_BYTES,
        );
        assert_eq!(
            err,
            Err(RequestValidationError::PassLengthMismatch {
                counted: 5,
                actual: 6
            })
        );
    }

    #[test]
    fn large_assistant_150k_estimate_encodes_under_body_limit() {
        let mut assistant = Message {
            role: MessageRole::Assistant,
            content: MessageContent::Blocks(vec![
                ContentBlock::Thinking {
                    thinking: String::new(),
                    signature: String::new(),
                },
                ContentBlock::Text {
                    text: "done".into(),
                    citations: crate::presence::WirePresence::missing(),
                    cache_control: None,
                },
            ]),
        };
        let overhead = serde_json::to_vec(&assistant).unwrap().len();
        let MessageContent::Blocks(blocks) = &mut assistant.content else {
            unreachable!()
        };
        let ContentBlock::Thinking {
            thinking,
            signature,
        } = &mut blocks[0]
        else {
            unreachable!()
        };
        *thinking = "t".repeat(128_000 * 4);
        *signature = "s".repeat(150_000 * 4 - overhead - thinking.len());
        assert_eq!(est(&serde_json::to_vec(&assistant).unwrap()), 150_000);
        let request = minimal_request(vec![text_message(MessageRole::User, "hi"), assistant]);
        let encoded = validate_and_encode_messages_request(&request)
            .expect("a 150k-estimate item below the body cap must encode");
        assert!(encoded.as_bytes().len() < MAX_ENCODED_MESSAGES_REQUEST_BYTES as usize);
        check_messages_request_caps(&request)
            .expect("the shared install guard accepts the same large item");
    }

    /// The historical 100k-estimate item remains accepted.
    #[test]
    fn item_at_cap_accept() {
        let overhead = serde_json::to_vec(&text_message(MessageRole::User, "")).unwrap().len()
            as u64;
        let pad = (MAX_OLDER_THINKING_REPLAY_TOKENS * 4 - overhead) as usize;
        let message = text_message(MessageRole::User, &"a".repeat(pad));
        assert_eq!(
            est(&serde_json::to_vec(&message).unwrap()),
            MAX_OLDER_THINKING_REPLAY_TOKENS
        );
        let request = minimal_request(vec![message]);
        let encoded = validate_and_encode_messages_request(&request)
            .expect("an item estimating 100k below the body cap must encode");
        assert!(!encoded.is_empty());
    }

    #[test]
    fn large_system_items_encode_under_body_cap() {
        // SystemParam::Text projects as a bare JSON string (2 quote bytes).
        let over_pad = ((MAX_OLDER_THINKING_REPLAY_TOKENS + 1) * 4 - 2) as usize; // (len + 2) / 4 = MAX+1
        let over = SystemParam::Text("a".repeat(over_pad));
        assert_eq!(
            est(&serde_json::to_vec(&over).unwrap()),
            MAX_OLDER_THINKING_REPLAY_TOKENS + 1
        );
        let request = request_with_system(vec![text_message(MessageRole::User, "hi")], Some(over));
        validate_and_encode_messages_request(&request)
            .expect("a large system Text below the body cap must encode");

        // The TextBlock JSON overhead is 25 bytes.
        let block_over = TextBlock {
            r#type: "text".to_string(),
            text: "a".repeat(((MAX_OLDER_THINKING_REPLAY_TOKENS + 1) * 4 - 25) as usize),
            cache_control: None,
        };
        let request = request_with_system(
            vec![text_message(MessageRole::User, "hi")],
            Some(SystemParam::Blocks(vec![block_over])),
        );
        validate_and_encode_messages_request(&request)
            .expect("a large system TextBlock below the body cap must encode");

        // Under-cap Blocks each pass.
        let under = |text: &str| TextBlock {
            r#type: "text".to_string(),
            text: text.to_string(),
            cache_control: None,
        };
        let request = request_with_system(
            vec![text_message(MessageRole::User, "hi")],
            Some(SystemParam::Blocks(vec![
                under(&"a".repeat(10_000)),
                under(&"b".repeat(10_000)),
            ])),
        );
        validate_and_encode_messages_request(&request)
            .expect("system Blocks below the body cap must encode");

        // Text exactly at the cap is accepted (inclusive).
        let at_cap =
            SystemParam::Text("a".repeat((MAX_OLDER_THINKING_REPLAY_TOKENS * 4 - 2) as usize));
        assert_eq!(
            est(&serde_json::to_vec(&at_cap).unwrap()),
            MAX_OLDER_THINKING_REPLAY_TOKENS
        );
        let request =
            request_with_system(vec![text_message(MessageRole::User, "hi")], Some(at_cap));
        validate_and_encode_messages_request(&request)
            .expect("a 100k-estimate system Text below the body cap must encode");
    }

    #[test]
    fn large_tool_definitions_encode_under_body_cap() {
        let schema = serde_json::json!({ "type": "object", "properties": {} });
        let base = ToolParam::Custom(crate::messages::ToolCustom {
            name: "t".to_string(),
            description: Some(String::new()),
            input_schema: schema.clone(),
            cache_control: None,
            defer_loading: None,
        });
        let base_len = serde_json::to_vec(&base).unwrap().len() as u64;
        let over = ToolParam::Custom(crate::messages::ToolCustom {
            name: "t".to_string(),
            description: Some(
                "a".repeat(((MAX_OLDER_THINKING_REPLAY_TOKENS + 1) * 4 - base_len) as usize),
            ),
            input_schema: schema.clone(),
            cache_control: None,
            defer_loading: None,
        });
        let estimated = est(&serde_json::to_vec(&over).unwrap());
        assert_eq!(estimated, MAX_OLDER_THINKING_REPLAY_TOKENS + 1);
        let request = request_with_tools(vec![text_message(MessageRole::User, "hi")], vec![over]);
        validate_and_encode_messages_request(&request)
            .expect("a large tool definition below the body cap must encode");

        // Under-cap ToolParam passes.
        let under = ToolParam::Custom(crate::messages::ToolCustom {
            name: "t".to_string(),
            description: Some("a small tool".to_string()),
            input_schema: schema,
            cache_control: None,
            defer_loading: None,
        });
        let request =
            request_with_tools(vec![text_message(MessageRole::User, "hi")], vec![under]);
        validate_and_encode_messages_request(&request)
            .expect("a small tool definition below the body cap must encode");
    }

    /// T12: max_tokens 0 and u32::MAX are both accepted (N4) — the validator
    /// carries no profile/policy parameter (compile-level guarantee).
    #[test]
    fn max_tokens_zero_and_max_accept() {
        for max_tokens in [0u32, u32::MAX] {
            let request = MessagesRequest::from_parts(MessagesRequestParts {
                model: "m".to_string(),
                messages: vec![text_message(MessageRole::User, "hi")],
                max_tokens,
                ..Default::default()
            });
            let encoded = validate_and_encode_messages_request(&request)
                .expect(&format!("max_tokens {max_tokens} must be accepted (N4)"));
            assert!(!encoded.is_empty());
        }
    }

    /// T13 GOLDEN: the carrier is byte-for-byte identical to the old
    /// `.json()` path (`serde_json::to_vec(&request.inner)`) for every
    /// previously-valid request. Two-run stability is proven by the driver
    /// (REQVALID_GOLDEN_OUT set to a distinct path per run, outputs diffed).
    #[test]
    fn encoded_bytes_wire_identity() {
        let fixtures = vec![
            // 1: simple user/assistant.
            minimal_request(vec![
                text_message(MessageRole::User, "hello there"),
                text_message(MessageRole::Assistant, "hi, how can I help?"),
            ]),
            // 2: system Blocks + tools + every control field.
            rich_control_request(),
            // 3: largest realistic shape: builder output over a
            // fixture_f-style conversation (existing sampling-types fixture).
            build_messages_request(&realistic_conversation_fixture()),
        ];
        let mut golden = Vec::new();
        for (index, request) in fixtures.iter().enumerate() {
            let encoded = validate_and_encode_messages_request(request)
                .expect(&format!("fixture {index} must validate"));
            let legacy = serde_json::to_vec(request).expect("legacy serialization");
            assert_eq!(
                encoded.as_bytes(),
                legacy.as_slice(),
                "fixture {index} wire bytes must be identical to the legacy .json() path"
            );
            golden.extend_from_slice(&legacy);
            golden.push(b'\n');
        }
        if let Some(out) = std::env::var("REQVALID_GOLDEN_OUT").ok() {
            std::fs::write(&out, &golden).expect("golden write");
        }
    }

    /// T14a: every variant is non-retryable at the predicate layer, matches
    /// no 400-gated/status family, and its Display phrasing matches no
    /// retryable classifier text family. T14b (the retry actor's actual
    /// `classify_error`) lives in the sampler's retry.rs test module.
    #[test]
    fn error_is_non_retryable() {
        for err in all_variants() {
            let sampling = SamplingError::RequestValidation(err.clone());
            assert!(!sampling.is_retryable(), "{err:?} must be non-retryable");
            // The 400-gated and status-carrying families are unreachable for
            // a local pre-HTTP error (it carries no status at all).
            assert!(!sampling.is_model_bound_history_error());
            assert!(!sampling.is_payload_too_large());
            assert!(!sampling.is_byte_size_overflow_coded());
            assert!(!sampling.is_deterministic_in_stream_error());
            let display = sampling.to_string();
            assert!(
                display_hits_retryable_family(&display).is_none(),
                "Display matched a retryable family: {display}"
            );
        }
    }

    /// Same-role fragments coalesce without imposing a token-per-item rejection.
    #[test]
    fn coalesced_items_validated_as_final_form() {
        // (MAX*2) B per fragment: under-cap solo, over-cap coalesced —
        // derived from the constant so it tracks any .47 cap change.
        let fragment = (MAX_OLDER_THINKING_REPLAY_TOKENS * 2) as usize;
        let conv = ConversationRequest {
            items: vec![
                ConversationItem::user(&"a".repeat(fragment)),
                ConversationItem::user(&"b".repeat(fragment)),
            ],
            model: Some("claude-sonnet-5".to_string()),
            max_output_tokens: Some(1),
            ..Default::default()
        };
        let request = build_messages_request(&conv);
        assert_eq!(
            request.messages().len(),
            1,
            "adjacent same-role fragments must coalesce into one item"
        );
        // Each PRE-coalesce fragment is under-cap on its own.
        for text in ["a".repeat(fragment), "b".repeat(fragment)] {
            let solo_item = serde_json::to_vec(&Message {
                role: MessageRole::User,
                content: MessageContent::Blocks(vec![ContentBlock::Text {
                    text,
                    citations: crate::presence::WirePresence::missing(),
                    cache_control: None,
                }]),
            })
            .unwrap();
            assert!(
                est(&solo_item) < MAX_OLDER_THINKING_REPLAY_TOKENS,
                "pre-coalesce fragment must be under-cap"
            );
        }
        let coalesced_est = est(&serde_json::to_vec(&request.messages()[0]).unwrap());
        assert!(
            coalesced_est > MAX_OLDER_THINKING_REPLAY_TOKENS,
            "coalesced item must be over-cap: {coalesced_est}"
        );
        validate_and_encode_messages_request(&request)
            .expect("a large coalesced item below the body cap must encode");
    }

    // Image-containing requests remain bounded by encoded bytes.

    /// R-1 fixture: the fixed JSON frame (bytes) of a user message whose
    /// content is [Text(empty), Image(base64 with empty data)] — everything
    /// the text pad and the base64 payload are added on top of.
    fn image_message_overhead() -> u64 {
        let msg = Message {
            role: MessageRole::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::Text {
                    text: String::new(),
                    citations: crate::presence::WirePresence::missing(),
                    cache_control: None,
                },
                ContentBlock::Image {
                    source: ImageSource::Base64 {
                        media_type: "image/png".to_string(),
                        data: String::new(),
                    },
                    cache_control: None,
                },
            ]),
        };
        serde_json::to_vec(&msg).unwrap().len() as u64
    }

    #[test]
    fn base64_image_encodes_under_body_cap() {
        let message = Message {
            role: MessageRole::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::Text {
                    text: "hi".to_string(),
                    citations: crate::presence::WirePresence::missing(),
                    cache_control: None,
                },
                ContentBlock::Image {
                    source: ImageSource::Base64 {
                        media_type: "image/png".to_string(),
                        data: "A".repeat(40_960),
                    },
                    cache_control: None,
                },
            ]),
        };
        let encoded = validate_and_encode_messages_request(&minimal_request(vec![message]))
            .expect("a Base64 image below the body cap must encode");
        assert!(!encoded.is_empty());
    }

    /// Mixed text and Base64 image bytes below the body cap remain accepted.
    #[test]
    fn t_img_mixed_large_image_under_cap_total() {
        let overhead = image_message_overhead();
        let pad = (36_000 - overhead) as usize;
        let message = Message {
            role: MessageRole::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::Text {
                    text: "a".repeat(pad),
                    citations: crate::presence::WirePresence::missing(),
                    cache_control: None,
                },
                ContentBlock::Image {
                    source: ImageSource::Base64 {
                        media_type: "image/png".to_string(),
                        data: "A".repeat(40_960),
                    },
                    cache_control: None,
                },
            ]),
        };
        // The non-image portion of the compact JSON is exactly 36_000 B.
        let item_json = serde_json::to_vec(&message).unwrap();
        assert_eq!(item_json.len() as u64 - 40_960, 36_000);
        let encoded = validate_and_encode_messages_request(&minimal_request(vec![message]))
            .expect("mixed text and image bytes below the body cap must encode");
        assert!(!encoded.is_empty());
    }

    /// Large URL-image items below the encoded-body limit remain accepted.
    #[test]
    fn t_img_url_image_estimated_at_plain_json_quarter() {
        fn url_message(url: String) -> Message {
            Message {
                role: MessageRole::User,
                content: MessageContent::Blocks(vec![ContentBlock::Image {
                    source: ImageSource::Url { url },
                    cache_control: None,
                }]),
            }
        }
        let overhead = serde_json::to_vec(&url_message(String::new())).unwrap().len() as u64;
        for (target, expect_ok) in [
            (MAX_OLDER_THINKING_REPLAY_TOKENS * 4, true),
            ((MAX_OLDER_THINKING_REPLAY_TOKENS + 1) * 4, true),
        ] {
            let message = url_message("u".repeat((target - overhead) as usize));
            assert_eq!(
                est(&serde_json::to_vec(&message).unwrap()),
                target / 4,
                "a Url image must be estimated at plain JSON/4 (R-1 Url clause)"
            );
            let result =
                validate_and_encode_messages_request(&minimal_request(vec![message]));
            assert_eq!(result.is_ok(), expect_ok, "target {target} B");
        }
    }

    #[test]
    fn shared_caps_guard_retains_message_count_and_body_limits() {
        let request = minimal_request(vec![text_message(MessageRole::User, "hello")]);
        check_messages_request_caps(&request).unwrap();
        let large = minimal_request(vec![text_message(
            MessageRole::User,
            &"x".repeat(150_000 * 4),
        )]);
        check_messages_request_caps(&large).unwrap();
        let body = minimal_request(vec![text_message(
            MessageRole::User,
            &"x".repeat(MAX_ENCODED_MESSAGES_REQUEST_BYTES as usize + 1),
        )]);
        assert!(matches!(
            check_messages_request_caps(&body),
            Err(RequestValidationError::EncodedBodyTooLarge { .. })
        ));
        let count = minimal_request(vec![
            text_message(MessageRole::User, "x");
            MAX_MESSAGES_REQUEST_ITEMS + 1
        ]);
        assert_eq!(
            check_messages_request_caps(&count),
            Err(RequestValidationError::TooManyMessages {
                count: MAX_MESSAGES_REQUEST_ITEMS + 1
            })
        );
    }
}
